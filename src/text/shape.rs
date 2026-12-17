//! Font shaping and glyph rasterization via `cosmic-text` + `swash`.
//! This layer is pure CPU work, free of GPU/windowing dependencies. The
//! renderer calls in on a cache miss; all repeated cells are cheap lookups
//! higher up.

use anyhow::Result;
use cosmic_text::{
    Attrs, Buffer, Family, FeatureTag, FontFeatures, FontSystem, Metrics, Shaping, Stretch, Style,
    SwashCache, SwashContent, Weight, fontdb,
};

use super::discover::{FamilyOwned, StyleOverrides, build_font_system, discover_font_producers};
use super::presentation::glyph_acceptable;
use crate::config::parse::SymbolMapEntry;

/// Per-cell layout metrics, all in physical pixels.
#[derive(Clone, Copy, Debug)]
pub struct CellMetrics {
    pub width: f32,
    pub height: f32,
    pub ascent: f32,
    /// Y of the underline stroke's top edge, measured DOWN from the cell top
    /// (so the renderer can draw it directly at `origin_y + underline_y`).
    pub underline_y: f32,
    /// Y of the strikethrough stroke's top edge, measured down from the cell top.
    pub strikeout_y: f32,
    /// Thickness of decoration strokes (underline / strikeout), in pixels.
    pub decoration_thickness: f32,
}

/// A single rasterized glyph bitmap plus its placement relative to the pen.
pub struct RasterizedGlyph {
    /// Bitmap size in pixels (both 0 for blank cells with nothing to draw).
    pub width: u32,
    pub height: u32,
    /// Horizontal offset from the pen origin to the bitmap's left edge.
    pub left: i32,
    /// Vertical offset from the baseline UP to the bitmap's top edge
    /// (positive = above the baseline), per swash's placement convention.
    pub top: i32,
    /// `true` when `data` is the glyph's own color (e.g. emoji); `false` when it
    /// is a single-channel coverage mask.
    pub is_color: bool,
    /// Glyph pixels. For a coverage mask (`is_color == false`) this is one byte
    /// per pixel (R8 coverage), length == `width * height`. For a color glyph
    /// (`is_color == true`) it is RGBA8, length == `width * height * 4`. Empty
    /// when either dimension is 0.
    pub data: Vec<u8>,
    /// Pen advance (horizontal) for this glyph in physical pixels, as reported by
    /// the shaper. Used for Nerd-font wide-icon detection: if `advance` is more
    /// than 1.1× the cell width, the glyph should be promoted to a WIDE (2-cell)
    /// slot to avoid clipping. 0.0 for glyphs from the color path where the
    /// advance is irrelevant (color emoji are always drawn by size, not advance).
    pub advance: f32,
}

/// Per-input-cell slot produced by [`Text::rasterize_run`]. The `glyphs` vec is
/// non-empty for the *first* cell of each shaped glyph (even a ligature that
/// visually spans multiple cells is anchored to its first cell); subsequent cells
/// that belong to the same ligature carry an empty `glyphs` vec (they must be
/// rendered as blank/background-only). `advance_cells` is how many input cells
/// this shaped output consumes (always 1 for ordinary glyphs; >1 for a ligature
/// or a wide glyph that spans more than one cell).
pub struct RunGlyph {
    /// The rasterized bitmaps for this cell slot. Empty on continuation cells.
    pub glyphs: Vec<RasterizedGlyph>,
    /// How many grid cells this output occupies (1 = normal, 2+ = ligature/wide).
    pub advance_cells: usize,
}

/// The outcome of resolving one shaped [`cosmic_text::LayoutGlyph`] to a
/// drawable bitmap — the SINGLE per-glyph decision every rasterization path
/// now funnels through (see [`Text::finalize_shaped_glyph`]). Collapses what
/// used to be three copy-pasted "notdef check, presentation gate, color-emoji
/// upscale" bodies (in `build_glyphs`, `collect_glyphs`, and `rasterize_run`)
/// into one.
enum GlyphResolution {
    /// A real, presentation-legitimate bitmap ready to draw.
    Draw(RasterizedGlyph),
    /// The shaper found real coverage but there's nothing to draw (a swash
    /// cache miss, or a zero-size bbox — e.g. a combining mark with no ink of
    /// its own). Not a fallback case: there is no "something's missing" story
    /// here, just an empty cell.
    Blank,
    /// Either the shaper found no glyph at all (`.notdef`) or it found one but
    /// [`glyph_acceptable`] rejected it as unsanctioned color art. Both cases
    /// need the SAME recovery chain — see [`Text::recover_glyph`].
    NeedsFallback,
}

/// Owns the shaping/rasterization state. Rasterized glyphs are *not* cached here;
/// the renderer caches the packed atlas glyphs and only calls in on a miss.
pub struct Text {
    pub(super) font_system: FontSystem,
    swash_cache: SwashCache,
    /// Reused for every shaping call to avoid reallocating line buffers.
    buffer: Buffer,
    /// The resolved font family. We store the name as an owned `String` because
    /// `Family::Name` borrows; `attrs()` rebuilds the borrowing `Family` per call.
    pub(super) family: FamilyOwned,
    /// Pre-parsed OpenType font features applied to every shaping call.  Empty
    /// when the user did not request any features. Built once at load time from
    /// the config's `font_features` list; re-applied on every `build_attrs` call.
    font_features: FontFeatures,
    /// Family name of the emoji font in the database. On non-macOS hosts, ZWJ
    /// clusters are forced into this single font run so the GSUB ZWJ ligature
    /// resolves — shaping 🏳️‍⚧️ across two fonts (JetBrains for ⚧, Color Emoji
    /// for 🏳) silently drops the join. macOS shapes ZWJ via CoreText instead.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    emoji_family: Option<String>,
    /// Physical pixel size of the loaded font. Read only by the macOS CoreText
    /// ZWJ path, to render at the right size without threading it through callers.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    font_px: f32,
    /// Pixel size to rasterize color emoji at — the smallest font strike ≥ the
    /// cell height. Color emoji are bitmaps; rasterizing at ≥ cell size means the
    /// renderer only ever downscales them (crisp) instead of upscaling (blurry).
    emoji_px: f32,
    // --- FONTS stream additions ---
    /// Explicit family names for bold / italic / bold-italic text, or `None` to
    /// synthesise from the primary family. Set from `font_bold` / `font_italic` /
    /// `font_bold_italic` config keys.
    bold_family: Option<String>,
    italic_family: Option<String>,
    bold_italic_family: Option<String>,
    /// Resolved codepoint-range → family routing table (`font_symbol_map`).
    /// Sorted by `start` for binary search. An empty vec means no routing.
    symbol_map: Vec<SymbolMapEntry>,
    /// Weight override derived from `font_variations: wght=N`. `None` means use
    /// the default (bold = `Weight::BOLD`, regular = `Weight::NORMAL`).
    variation_weight: Option<Weight>,
    /// Stretch override derived from `font_variations: wdth=N`. `None` means
    /// use `Stretch::Normal`.
    variation_stretch: Option<Stretch>,
}

/// Pick the color-emoji raster size for a given cell height. Snaps up to the
/// nearest Apple Color Emoji `sbix` strike (20/32/40/48/64/96/160) ≥ `cell_h`
/// so swash uses a native strike with no internal scaling, and the renderer
/// downscales it to the cell. Falls back to the largest strike for huge fonts.
fn emoji_raster_px(cell_h: f32) -> f32 {
    const STRIKES: [f32; 7] = [20.0, 32.0, 40.0, 48.0, 64.0, 96.0, 160.0];
    STRIKES
        .iter()
        .copied()
        .find(|&s| s >= cell_h)
        .unwrap_or(160.0)
}

/// Build shaping attributes for the given style against the resolved family,
/// applying any caller-supplied font features (OpenType feature overrides).
///
/// `variation_weight` and `variation_stretch` come from the `font_variations`
/// config key: when set they override the default regular/bold weight and the
/// normal stretch on all glyphs. Bold text uses the variation weight + the
/// BOLD offset (capped at `Weight(900)`) so the contrast between regular and
/// bold is preserved even when the user dials up a heavier base weight.
fn build_attrs<'a>(
    family: Family<'a>,
    bold: bool,
    italic: bool,
    features: &FontFeatures,
    variation_weight: Option<Weight>,
    variation_stretch: Option<Stretch>,
) -> Attrs<'a> {
    let mut attrs = Attrs::new();
    attrs.family = family;
    // Weight: apply variation weight as the base; bold adds a fixed offset.
    attrs.weight = if bold {
        if let Some(base) = variation_weight {
            // Clamp to max CSS weight (900 = Black).
            Weight(base.0.saturating_add(300).min(900))
        } else {
            Weight::BOLD
        }
    } else {
        variation_weight.unwrap_or(Weight::NORMAL)
    };
    attrs.style = if italic { Style::Italic } else { Style::Normal };
    if let Some(stretch) = variation_stretch {
        attrs.stretch = stretch;
    }
    if !features.features.is_empty() {
        attrs = attrs.font_features(features.clone());
    }
    attrs
}

/// Parse a list of raw feature-tag strings (from the config) into a
/// `FontFeatures` struct. Each entry is either:
///   - a bare 4-char tag, e.g. `"ss01"` (enabled, value = 1), or
///   - `"tag=N"` where N is a `u32`, e.g. `"calt=0"` (disabled).
///
/// Entries that cannot be parsed are logged and skipped.
fn parse_font_features(raw: &[String]) -> FontFeatures {
    let mut ff = FontFeatures::new();
    for entry in raw {
        let (tag_str, val) = if let Some((t, v)) = entry.split_once('=') {
            let v: u32 = match v.trim().parse() {
                Ok(n) => n,
                Err(_) => {
                    log::warn!(
                        "glassy: font_features: invalid value in '{}' (expected u32 after '='); skipping",
                        entry
                    );
                    continue;
                }
            };
            (t.trim(), v)
        } else {
            (entry.trim(), 1u32)
        };
        let bytes = tag_str.as_bytes();
        if bytes.len() != 4 || !tag_str.is_ascii() {
            log::warn!(
                "glassy: font_features: tag '{}' must be exactly 4 ASCII characters; skipping",
                tag_str
            );
            continue;
        }
        let tag = FeatureTag::new(bytes.try_into().unwrap());
        ff.set(tag, val);
        log::debug!("glassy: font_feature '{}' = {}", tag_str, val);
    }
    ff
}

/// Best-effort fallback advance when shaping yields no measurable glyph.
fn font_fallback_width(line_height: f32) -> f32 {
    (line_height * 0.5).round().max(1.0)
}

/// Parse the `font_variations` list into a `Weight` and/or `Stretch` override.
///
/// Only `wght` and `wdth` axes are mapped to cosmic-text `Attrs` fields.
/// Other axes are logged at debug level and discarded (cosmic-text 0.19 does
/// not expose arbitrary axis APIs at the `Attrs` level).
///
/// Returns `(weight_override, stretch_override)`.
fn parse_variation_axes(variations: &[String]) -> (Option<Weight>, Option<Stretch>) {
    let mut weight: Option<Weight> = None;
    let mut stretch: Option<Stretch> = None;
    for entry in variations {
        let Some((tag, val_str)) = entry.split_once('=') else {
            log::debug!("glassy: font_variations: skipping bare tag '{entry}' (no value)");
            continue;
        };
        let tag = tag.trim().to_ascii_lowercase();
        let val_str = val_str.trim();
        match tag.as_str() {
            "wght" => {
                match val_str.parse::<f32>() {
                    Ok(v) => {
                        // CSS weight range is 1–1000; clamp to u16.
                        weight = Some(Weight((v.round() as u16).clamp(1, 1000)));
                        log::debug!("glassy: font_variations: wght={}", v);
                    }
                    Err(_) => {
                        log::warn!("glassy: font_variations: invalid wght value '{val_str}'");
                    }
                }
            }
            "wdth" => {
                // CSS font-stretch percentages: 50, 62.5, 75, 87.5, 100, 112.5, 125, 150, 200.
                match val_str.parse::<f32>() {
                    Ok(v) => {
                        stretch = Some(pct_to_stretch(v));
                        log::debug!("glassy: font_variations: wdth={}", v);
                    }
                    Err(_) => {
                        log::warn!("glassy: font_variations: invalid wdth value '{val_str}'");
                    }
                }
            }
            other => {
                log::debug!(
                    "glassy: font_variations: axis '{other}' is not mapped by cosmic-text 0.19; \
                     stored for documentation only"
                );
            }
        }
    }
    (weight, stretch)
}

/// Map a CSS `font-stretch` percentage to the closest `Stretch` variant.
fn pct_to_stretch(pct: f32) -> Stretch {
    // Ordered list of (percentage, Stretch variant).
    const MAP: &[(f32, Stretch)] = &[
        (50.0, Stretch::UltraCondensed),
        (62.5, Stretch::ExtraCondensed),
        (75.0, Stretch::Condensed),
        (87.5, Stretch::SemiCondensed),
        (100.0, Stretch::Normal),
        (112.5, Stretch::SemiExpanded),
        (125.0, Stretch::Expanded),
        (150.0, Stretch::ExtraExpanded),
        (200.0, Stretch::UltraExpanded),
    ];
    // Pick the entry whose percentage is closest to `pct`.
    MAP.iter()
        .min_by(|(a, _), (b, _)| (*a - pct).abs().partial_cmp(&(*b - pct).abs()).unwrap())
        .map(|(_, s)| *s)
        .unwrap_or(Stretch::Normal)
}

/// Binary-search `symbol_map` (sorted by `start`) for the codepoint, returning
/// the family name of the first range that covers it, or `None`.
pub(crate) fn lookup_symbol_family(symbol_map: &[SymbolMapEntry], cp: char) -> Option<&str> {
    let code = cp as u32;
    // Binary-search by start; we then verify the hit covers `code`.
    let idx = symbol_map.partition_point(|e| e.start <= code);
    // `idx` is the first entry whose start > code. Check the entry before it.
    if idx == 0 {
        return None;
    }
    let entry = &symbol_map[idx - 1];
    if code >= entry.start && code <= entry.end {
        Some(&entry.family)
    } else {
        None
    }
}

/// Parameters for loading the font subsystem.
///
/// Passed to [`Text::load_with_config`]. Keeping them in a struct avoids a
/// long positional argument list and makes adding future parameters additive.
pub struct FontConfig<'a> {
    /// Primary font family name (from `font_family`). `None` uses discovery default.
    pub family: Option<&'a str>,
    /// Logical font size in points.
    pub font_px: f32,
    /// OpenType feature overrides (`font_features`).
    pub font_features: &'a [String],
    /// Per-style family overrides (`font_bold`, `font_italic`, `font_bold_italic`).
    pub bold_family: Option<&'a str>,
    pub italic_family: Option<&'a str>,
    pub bold_italic_family: Option<&'a str>,
    /// Symbol/codepoint routing map (`font_symbol_map`), already sorted by start.
    pub symbol_map: Vec<SymbolMapEntry>,
    /// Variable-font axis overrides (`font_variations`).
    pub font_variations: &'a [String],
}

impl Text {
    /// Whether the discovered font stack includes an emoji font (so emoji
    /// assertions can adapt on hosts, like bare CI images, without one).
    pub fn has_emoji_font(&self) -> bool {
        self.emoji_family.is_some()
    }

    /// Discover a monospace font, load it, and measure the cell box for `font_px`.
    ///
    /// `family` is an optional preferred family name (from config/CLI). When set
    /// it is tried first (resolved via fontconfig, verified to actually be that
    /// family); discovery then falls back to the curated list and the rest of the
    /// chain so a typo'd or absent family still yields a usable monospace font.
    ///
    /// `font_features` is an optional list of raw OpenType feature-tag strings
    /// from the `font_features` config key (e.g. `["ss01", "calt=0"]`). When
    /// non-empty, each feature is parsed and applied to every shaping call so
    /// callers do not need to post-process `Attrs` themselves. `None` / empty
    /// slice means "use the font's defaults" (nothing forced on or off).
    #[allow(dead_code)]
    pub fn load(
        family: Option<&str>,
        font_px: f32,
        font_features: &[String],
    ) -> Result<(Text, CellMetrics)> {
        Self::load_with_config(FontConfig {
            family,
            font_px,
            font_features,
            bold_family: None,
            italic_family: None,
            bold_italic_family: None,
            symbol_map: Vec::new(),
            font_variations: &[],
        })
    }

    /// Full font-load entry point with all FONTS-stream configuration.
    pub fn load_with_config(cfg: FontConfig<'_>) -> Result<(Text, CellMetrics)> {
        let family = cfg.family;
        let font_px = cfg.font_px;
        let font_features = cfg.font_features;

        // Build the style-override descriptor from config.
        let style_overrides = StyleOverrides {
            bold: cfg.bold_family.map(str::to_string),
            italic: cfg.italic_family.map(str::to_string),
            bold_italic: cfg.bold_italic_family.map(str::to_string),
        };

        // Parse variable-font axis overrides.
        let (variation_weight, variation_stretch) = parse_variation_axes(cfg.font_variations);

        // Sort the symbol map by `start` for binary-search during shaping.
        let mut symbol_map = cfg.symbol_map;
        symbol_map.sort_unstable_by_key(|e| e.start);

        // Gather candidate *producers* in priority order (explicit override,
        // requested family, curated families verified via fontconfig, generic
        // monospace, known paths). Each producer is a closure that only runs its
        // (potentially expensive: an `fc-match` subprocess + a font read) work
        // when actually polled — so once an early candidate loads as a usable
        // monospace face we stop and never pay for the rest of the chain. This is
        // a large startup win: the common case (FiraCode present) used to run an
        // `fc-match` for every curated family before picking the first one.
        let producers = discover_font_producers(family);

        // Build a `FontSystem` from the first producer that yields a usable
        // monospaced face. A non-monospaced face is accepted only as a last
        // resort (no producer after it yields a usable face).
        let mut loaded = None;
        let mut fallback = None;
        for producer in producers {
            let Some(candidate) = producer() else {
                continue;
            };
            match build_font_system(candidate.bytes, candidate.path, &style_overrides) {
                Some(found) => {
                    if found.is_monospaced {
                        loaded = Some(found);
                        break;
                    }
                    log::debug!(
                        "glassy: candidate '{}' is not monospaced; keeping as fallback",
                        candidate.source_label
                    );
                    fallback.get_or_insert(found);
                }
                None => {
                    log::debug!(
                        "glassy: candidate '{}' had no usable face, trying next",
                        candidate.source_label
                    );
                }
            }
        }
        let loaded = loaded.or(fallback);

        // If nothing loaded, fall back to a full system font scan.
        // This is intentionally a last resort — it walks every font on the
        // system and is O(hundreds of files) on a typical Linux install, so
        // it adds hundreds of milliseconds to startup. Warn so the user (or
        // packager) knows the curated discovery chain failed entirely.
        let (font_system, primary_family, emoji_family, style_families) = match loaded {
            Some(found) => (
                found.font_system,
                found.family,
                found.emoji_family,
                found.style_families,
            ),
            None => {
                log::warn!(
                    "glassy: no usable monospace font found via fc-match or probe paths; \
                     falling back to full system font scan (slow). \
                     Install a monospace font (e.g. JetBrains Mono, DejaVu Sans Mono) \
                     or set GLASSY_FONT=<path> to suppress this."
                );
                (
                    FontSystem::new(),
                    FamilyOwned::Monospace,
                    None,
                    super::discover::StyleFamilies {
                        bold: None,
                        italic: None,
                        bold_italic: None,
                    },
                )
            }
        };

        // Now load any fonts referenced by the symbol map that are not already
        // in the FontSystem database. We clone the font_system's db reference
        // via the font_system API. Since FontSystem doesn't expose a mutable db
        // after construction, we need to load symbol fonts during the db build
        // phase. The symbol map fonts were NOT loaded above (build_font_system
        // only knows about style overrides). We load them now by building a new
        // db that merges the already-loaded system with the symbol fonts.
        //
        // Implementation note: cosmic_text's FontSystem wraps an Arc<Mutex<...>>
        // database. We can add fonts to it after construction via
        // `font_system.db_mut().load_font_file(...)`.
        let mut font_system = font_system;
        Self::load_symbol_map_fonts(&mut font_system, &symbol_map);

        // Line height is the cell height; round so cells land on pixel
        // boundaries. 1.30x the em gives comfortable vertical spacing.
        let line_height = (font_px * 1.30).round();
        let metrics = Metrics::new(font_px, line_height);

        let mut text = Text {
            font_system,
            swash_cache: SwashCache::new(),
            buffer: Buffer::new_empty(metrics),
            family: primary_family,
            font_features: parse_font_features(font_features),
            emoji_family,
            font_px,
            emoji_px: emoji_raster_px(line_height),
            bold_family: style_families.bold,
            italic_family: style_families.italic,
            bold_italic_family: style_families.bold_italic,
            symbol_map,
            variation_weight,
            variation_stretch,
        };

        let cell = text.measure_cell(font_px, line_height);
        let family_name = match &text.family {
            FamilyOwned::Named(n) => n.as_str(),
            FamilyOwned::Monospace => "<system monospace>",
        };
        let bold_info = text.bold_family.as_deref().unwrap_or("<synthesised>");
        let italic_info = text.italic_family.as_deref().unwrap_or("<synthesised>");
        log::info!(
            "font='{}' bold='{}' italic='{}' font_px={:.1} cell={}x{} ascent={}",
            family_name,
            bold_info,
            italic_info,
            font_px,
            cell.width,
            cell.height,
            cell.ascent
        );
        Ok((text, cell))
    }

    /// Load all distinct font families referenced by `symbol_map` into the
    /// `FontSystem`'s database. Fonts already present (i.e. loaded by the
    /// discovery chain or as style overrides) are skipped by fontdb's de-dup.
    /// Best-effort: resolution failures are logged and skipped.
    fn load_symbol_map_fonts(font_system: &mut FontSystem, symbol_map: &[SymbolMapEntry]) {
        // Collect unique family names.
        let mut families: Vec<&str> = symbol_map.iter().map(|e| e.family.as_str()).collect();
        families.dedup();
        families.sort_unstable();
        families.dedup();

        for name in families {
            // Skip entries that already look like a loaded family (cheap heuristic:
            // if a face in the db already has this family name, skip). fontdb's
            // load_font_file is idempotent for the same path but not for names.
            let already_loaded = font_system
                .db()
                .faces()
                .any(|f| f.families.iter().any(|(n, _)| n.eq_ignore_ascii_case(name)));
            if already_loaded {
                log::debug!("glassy: symbol map font '{name}' already in db; skipping");
                continue;
            }

            // Try to load by file path, then by family via platform search.
            let path = std::path::Path::new(name);
            if path.is_file() {
                match font_system.db_mut().load_font_file(path) {
                    Ok(()) => {
                        log::debug!("glassy: loaded symbol map font (path): {name}");
                    }
                    Err(e) => {
                        log::warn!("glassy: symbol map font '{name}' file load failed: {e}");
                    }
                }
                continue;
            }

            // Platform font resolution for the symbol family name.
            #[cfg(target_os = "linux")]
            {
                use super::discover::{fc_cache_insert, fc_cache_load, fc_match_file_live};
                let cache = fc_cache_load();
                let key = format!("family:{name}");
                let path_opt = if let Some(p) = cache.get(&key)
                    && std::path::Path::new(p).exists()
                {
                    Some(p.clone())
                } else {
                    fc_match_file_live(name)
                };
                if let Some(p) = path_opt {
                    if !cache.contains_key(&key) {
                        fc_cache_insert(&key, &p);
                    }
                    match font_system
                        .db_mut()
                        .load_font_file(std::path::Path::new(&p))
                    {
                        Ok(()) => log::debug!("glassy: loaded symbol map font '{name}': {p}"),
                        Err(e) => {
                            log::warn!("glassy: symbol map font '{name}' load failed: {e}")
                        }
                    }
                } else {
                    log::warn!("glassy: symbol map font '{name}' not found via fontconfig");
                }
            }
            #[cfg(target_os = "macos")]
            {
                use super::discover::{find_macos_font_file, macos_font_cache_load};
                let cache = macos_font_cache_load();
                if let Some(path) = find_macos_font_file(name, &cache) {
                    match font_system.db_mut().load_font_file(&path) {
                        Ok(()) => {
                            log::debug!(
                                "glassy: loaded symbol map font '{}': {}",
                                name,
                                path.display()
                            )
                        }
                        Err(e) => {
                            log::warn!("glassy: symbol map font '{name}' load failed: {e}")
                        }
                    }
                } else {
                    log::warn!("glassy: symbol map font '{name}' not found (macOS)");
                }
            }
            #[cfg(not(any(target_os = "linux", target_os = "macos")))]
            {
                log::warn!(
                    "glassy: symbol map font '{name}' could not be resolved on this platform"
                );
            }
        }
    }

    /// The ACTUAL resolved primary font family name — read from the loaded
    /// face's own name table, not from the (possibly unset) `font_family`
    /// config key. This is genuinely different information: `font_family`
    /// empty just means "let discovery choose," and discovery's choice can be
    /// ambiguous when many similarly-purposed fonts are installed (e.g.
    /// several Nerd Font family variants) — see `find_macos_nerd_font`'s doc
    /// comment. `None` only in the rare case discovery fell through to the
    /// full-system-scan last resort without identifying a single face
    /// (`Family::Monospace`, a generic request rather than a named font).
    /// Surfaced in the Settings panel (General, next to the Font dropdown) so
    /// a user can see what's actually loaded instead of reading debug logs.
    pub fn resolved_family_name(&self) -> Option<&str> {
        match &self.family {
            FamilyOwned::Named(name) => Some(name),
            FamilyOwned::Monospace => None,
        }
    }

    /// Return the best `Family` to use for a given codepoint and bold/italic flags.
    ///
    /// Priority:
    /// 1. Symbol map override (if the codepoint falls in a configured range).
    /// 2. Per-style family override (bold_family / italic_family / bold_italic_family).
    /// 3. Primary family.
    fn pick_family_for(&self, ch: char, bold: bool, italic: bool) -> FamilyOwned {
        // 1. Symbol map.
        if let Some(name) = lookup_symbol_family(&self.symbol_map, ch) {
            return FamilyOwned::Named(name.to_string());
        }
        // 2. Per-style override.
        let override_name = match (bold, italic) {
            (true, true) => self.bold_italic_family.as_deref(),
            (true, false) => self.bold_family.as_deref(),
            (false, true) => self.italic_family.as_deref(),
            (false, false) => None,
        };
        if let Some(name) = override_name {
            return FamilyOwned::Named(name.to_string());
        }
        // 3. Primary.
        match &self.family {
            FamilyOwned::Named(n) => FamilyOwned::Named(n.clone()),
            FamilyOwned::Monospace => FamilyOwned::Monospace,
        }
    }

    /// Whether the PRIMARY font family has its own glyph for `ch` — a real
    /// font-coverage check via the resolved face's charmap, not merely
    /// "shaping didn't come back `.notdef`" (which can succeed via ANY font in
    /// cosmic-text's fallback cascade, including Apple Color Emoji). See the
    /// `presentation` module docs: this is the other half of that policy,
    /// applied to ligature-run eligibility rather than to a color decision. A
    /// legitimate ligature (`->` → `→`) is, by construction, characters the
    /// SAME font's GSUB table substitutes together — so every character in a
    /// real ligature run is already covered by the primary font. Requiring
    /// that here means an uncovered character never enters the run path at
    /// all, so cosmic-text's fallback cascade never gets a chance to reach for
    /// Apple Color Emoji on its behalf.
    ///
    /// Queries the exact face `build_attrs`/`rasterize_run` would request (same
    /// family + weight/style derived from `bold`/`italic`), so this reflects
    /// what run-shaping will actually resolve to, not an approximation.
    pub(crate) fn primary_font_covers(&mut self, ch: char, bold: bool, italic: bool) -> bool {
        let vw = self.variation_weight;
        let vs = self.variation_stretch;
        let attrs = build_attrs(
            self.family.as_family(),
            bold,
            italic,
            &self.font_features,
            vw,
            vs,
        );
        let query = fontdb::Query {
            families: &[attrs.family],
            weight: attrs.weight,
            stretch: attrs.stretch,
            style: attrs.style,
        };
        let Some(id) = self.font_system.db_mut().query(&query) else {
            return false;
        };
        let Some(font) = self.font_system.get_font(id, attrs.weight) else {
            return false;
        };
        font.as_swash().charmap().map(ch) != 0
    }

    /// Shape a representative string to derive the monospace advance width and
    /// the baseline (ascent) for one line, plus the decoration (underline /
    /// strikeout) stroke positions read from the primary font's metrics.
    fn measure_cell(&mut self, font_px: f32, line_height: f32) -> CellMetrics {
        let attrs = build_attrs(
            self.family.as_family(),
            false,
            false,
            &self.font_features,
            self.variation_weight,
            self.variation_stretch,
        );
        self.buffer.set_text("MM", &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);

        let mut cell_w = font_fallback_width(line_height);
        let mut ascent = line_height.round();
        // The font id of the shaped face, so we can read its decoration metrics.
        let mut font_id = None;

        if let Some(run) = self.buffer.layout_runs().next() {
            ascent = run.line_y.round();
            // Two identical glyphs let us read the pen advance directly as the
            // gap between their origins; for a single glyph fall back to its width.
            if run.glyphs.len() >= 2 {
                cell_w = (run.glyphs[1].x - run.glyphs[0].x).round().max(1.0);
            } else if let Some(g) = run.glyphs.first() {
                cell_w = g.w.ceil().max(1.0);
            }
            font_id = run.glyphs.first().map(|g| (g.font_id, g.font_weight));
        }

        let (underline_y, strikeout_y, decoration_thickness) =
            self.decoration_metrics(font_id, font_px, ascent, line_height);

        CellMetrics {
            width: cell_w,
            height: line_height,
            ascent,
            underline_y,
            strikeout_y,
            decoration_thickness,
        }
    }

    /// Read the underline/strikeout stroke positions and thickness from the
    /// shaped face's swash metrics, falling back to sensible em-relative values
    /// when the font reports nothing usable.
    ///
    /// swash reports `underline_offset` / `strikeout_offset` as the distance
    /// from the baseline UP to the top of the stroke (positive = above the
    /// baseline). Underlines sit below the baseline, so that offset is normally
    /// negative; we convert to a top-of-cell-relative Y with `ascent - offset`.
    /// Returned Ys are the stroke's top edge, measured down from the cell top.
    fn decoration_metrics(
        &mut self,
        font_id: Option<(fontdb::ID, Weight)>,
        font_px: f32,
        ascent: f32,
        line_height: f32,
    ) -> (f32, f32, f32) {
        // Em-relative fallbacks used when the font lacks usable metrics.
        let fallback_thickness = (line_height / 16.0).round().max(1.0);
        let fallback_underline = (ascent + fallback_thickness * 2.0).round();
        let fallback_strikeout = (ascent - (ascent * 0.30)).round();

        let Some((id, weight)) = font_id else {
            return (fallback_underline, fallback_strikeout, fallback_thickness);
        };
        let Some(font) = self.font_system.get_font(id, weight) else {
            return (fallback_underline, fallback_strikeout, fallback_thickness);
        };

        // `metrics(&[])` yields the unscaled (font-unit) metrics; `scale(px)`
        // converts to pixels for our em size (`font_px`).
        let m = font.as_swash().metrics(&[]).scale(font_px);

        let thickness = if m.stroke_size > 0.0 {
            m.stroke_size.round().max(1.0)
        } else {
            fallback_thickness
        };

        // Underline: top edge = ascent - underline_offset (offset is negative).
        let underline_y = if m.underline_offset != 0.0 {
            (ascent - m.underline_offset).round()
        } else {
            fallback_underline
        };
        // Strikeout: offset is positive (above baseline). Its value is the
        // CENTER/top per the OS/2 table; we treat it as the stroke top.
        let strikeout_y = if m.strikeout_offset != 0.0 {
            (ascent - m.strikeout_offset).round()
        } else {
            fallback_strikeout
        };

        // Clamp the underline so it stays inside the cell (some faces report an
        // offset that would push the stroke past the descender region).
        let max_y = (line_height - thickness).max(0.0);
        let underline_y = underline_y.min(max_y).max(0.0);
        let strikeout_y = strikeout_y.min(max_y).max(0.0);

        (underline_y, strikeout_y, thickness)
    }

    /// Return the glyph bitmap(s) needed to draw `ch` in the given style.
    ///
    /// Blank cells (spaces and anything with no drawable coverage) yield an empty
    /// Vec. Not cached here: the renderer caches the *packed atlas glyphs* and only
    /// calls this on a cache miss, so a second Text-level cache would just retain a
    /// duplicate bitmap that is never read.
    pub fn rasterize(&mut self, ch: char, bold: bool, italic: bool) -> Vec<RasterizedGlyph> {
        let mut tmp = [0u8; 4];
        let text = ch.encode_utf8(&mut tmp);
        // Pick the family for this codepoint (symbol map, then style override, then primary).
        let family_owned = self.pick_family_for(ch, bold, italic);
        let family_str: Option<String> = match &family_owned {
            FamilyOwned::Named(n) => Some(n.clone()),
            FamilyOwned::Monospace => None,
        };
        if let Some(ref name) = family_str {
            let is_primary = match &self.family {
                FamilyOwned::Named(n) => n == name,
                FamilyOwned::Monospace => false,
            };
            if !is_primary {
                let name_clone = name.clone();
                return self.build_glyphs_with_family(text, &name_clone, bold, italic);
            }
        }
        self.build_glyphs(text, bold, italic)
    }

    /// Rasterize a full grapheme cluster (a base character plus its combining
    /// marks / ZWJ-joined codepoints) as a single shaped unit, so compound
    /// emoji (flags, ZWJ sequences, skin-tone modifiers) and combining
    /// sequences resolve to their single combined glyph. Used only for cells that
    /// actually carry combiners; the common single-character path stays on
    /// `rasterize`. Uncached for the same reason as [`Text::rasterize`].
    pub fn rasterize_cluster(
        &mut self,
        cluster: &str,
        bold: bool,
        italic: bool,
    ) -> Vec<RasterizedGlyph> {
        // ZWJ compound emoji (🏳️‍⚧️, 👨‍👩‍👧 etc.): rustybuzz doesn't apply Apple
        // Color Emoji's GSUB ZWJ lookup chain, so the sequence shatters into its
        // components — cosmic-text returns real (non-.notdef) glyphs, so the
        // `.notdef` fallback in build_glyphs won't catch it. Route ZWJ explicitly
        // through the CoreText system cascade, which resolves the ligature.
        // ZWJ clusters are always color emoji — render at emoji_px (≥ cell height)
        // so the renderer downscales for crispness rather than upscaling.
        #[cfg(target_os = "macos")]
        if cluster.contains('\u{200D}')
            && let Some(g) = render_coretext(cluster, self.emoji_px)
        {
            return vec![g];
        }

        // Non-macOS: force the emoji family so a component glyph the primary Nerd
        // Font happens to cover (e.g. ⚧ U+26A7) can't split the ZWJ shaping run.
        #[cfg(not(target_os = "macos"))]
        if cluster.contains('\u{200D}')
            && let Some(ref ef) = self.emoji_family.clone()
        {
            return self.build_glyphs_with_family(cluster, ef, bold, italic);
        }

        // Everything else: shape with the primary family. build_glyphs handles the
        // `.notdef` → CoreText cascade fallback for code points no loaded font covers.
        self.build_glyphs(cluster, bold, italic)
    }

    /// Shape using an explicit family name rather than the primary font. Used for
    /// ZWJ emoji clusters and symbol-map / style-override routing.
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    fn build_glyphs_with_family(
        &mut self,
        text: &str,
        family: &str,
        bold: bool,
        italic: bool,
    ) -> Vec<RasterizedGlyph> {
        let attrs = build_attrs(
            Family::Name(family),
            bold,
            italic,
            &self.font_features,
            self.variation_weight,
            self.variation_stretch,
        );
        self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);
        self.collect_glyphs(text)
    }

    /// Shape and rasterize a single character (or family-routed cluster) into
    /// owned RGBA/mask bitmaps. `.notdef` misses and unsanctioned color art
    /// are both handled inside `collect_glyphs`'s fallback chain
    /// ([`Text::recover_glyph`]) — this is now a thin shell over shape +
    /// collect, identical in shape to `build_glyphs_with_family`. (The
    /// previous whole-buffer `.notdef` pre-scan that used to live here — and
    /// its own private re-render of `render_coretext_gated` — is gone: per-glyph
    /// resolution in `collect_glyphs` now catches the same cases without a
    /// separate whole-buffer pass, and without the risk of re-rendering twice.)
    fn build_glyphs(&mut self, text: &str, bold: bool, italic: bool) -> Vec<RasterizedGlyph> {
        // `family` borrows `self`, so capture the borrowed `Family` before the
        // `&mut self.font_system` borrows below; they touch disjoint fields.
        let vw = self.variation_weight;
        let vs = self.variation_stretch;
        let attrs = build_attrs(
            self.family.as_family(),
            bold,
            italic,
            &self.font_features,
            vw,
            vs,
        );
        self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);
        self.collect_glyphs(text)
    }

    /// The single per-glyph resolution used by every shaping path
    /// (`collect_glyphs`, for single chars/clusters/family-routed text, and
    /// `rasterize_run`, for ligature runs). Given one shaped `LayoutGlyph` and
    /// the exact source substring it was shaped from (`gate_text` — the
    /// presentation gate must see only this glyph's own text, never a whole
    /// multi-glyph buffer, or one glyph's accept/reject decision leaks onto
    /// its neighbors), decides whether to draw it, leave it blank, or hand it
    /// to [`Text::recover_glyph`].
    ///
    /// This is also where the color-emoji `emoji_px` upscale happens — exactly
    /// once, rather than the three copy-pasted call sites this replaces.
    fn finalize_shaped_glyph(
        &mut self,
        gate_text: &str,
        glyph: &cosmic_text::LayoutGlyph,
    ) -> GlyphResolution {
        // `.notdef`: no loaded font covers this code point at all. Only the
        // fallback chain (CoreText's system cascade on macOS, a tofu box
        // everywhere) can show something for it.
        if glyph.glyph_id == 0 {
            return GlyphResolution::NeedsFallback;
        }

        let advance = glyph.w;
        // Rasterize at the buffer em size first.
        let pg = glyph.physical((0.0, 0.0), 1.0);
        // Clone the Option so the FontSystem borrow ends before we read the
        // image and build the glyph below.
        let img_opt = self
            .swash_cache
            .get_image(&mut self.font_system, pg.cache_key)
            .clone();
        let Some(mut img) = img_opt else {
            return GlyphResolution::Blank;
        };

        // A font somewhere in cosmic-text's fallback cascade resolved this
        // codepoint to color art it wasn't sanctioned for (see the
        // `presentation` module docs) — most commonly Apple Color Emoji, which
        // on macOS sits in cosmic-text's built-in fallback list ahead of plain
        // symbol fonts and covers far more than actual `Emoji_Presentation=Yes`
        // codepoints. Reject it rather than accept a glyph that would flicker
        // between flat and color depending on which font in the cascade
        // happened to answer first — but we already know this codepoint
        // resolves to SOMETHING (it's not a `.notdef` miss), so the caller
        // must still try to show something rather than silently drawing
        // nothing (see `recover_glyph`).
        if !glyph_acceptable(gate_text, matches!(img.content, SwashContent::Color)) {
            return GlyphResolution::NeedsFallback;
        }

        // Color emoji are bitmaps. The em-size raster (~28px) is smaller than
        // the cell (~36px), so the renderer would upscale and blur it. Re-fetch
        // at `emoji_px` (a font strike ≥ cell height) so the renderer instead
        // downscales — crisp. Text/mask glyphs keep the em-size raster.
        if matches!(img.content, SwashContent::Color) {
            let scale = self.emoji_px / self.font_px;
            let pg_hi = glyph.physical((0.0, 0.0), scale);
            if let Some(hi) = self
                .swash_cache
                .get_image(&mut self.font_system, pg_hi.cache_key)
                .clone()
            {
                img = hi;
            }
        }

        let (w, h) = (img.placement.width, img.placement.height);
        if w == 0 || h == 0 {
            return GlyphResolution::Blank;
        }
        let pixels = (w * h) as usize;

        let (data, is_color) = match img.content {
            SwashContent::Mask => (img.data.clone(), false),
            SwashContent::SubpixelMask => {
                let mut d = Vec::with_capacity(pixels);
                for px in img.data.as_chunks::<3>().0 {
                    d.push(px[0].max(px[1]).max(px[2]));
                }
                (d, false)
            }
            SwashContent::Color => (img.data.clone(), true),
        };

        GlyphResolution::Draw(RasterizedGlyph {
            width: w,
            height: h,
            left: img.placement.left,
            top: img.placement.top,
            is_color,
            data,
            advance,
        })
    }

    /// The single home for glyph recovery: what to draw when
    /// [`Text::finalize_shaped_glyph`] returns `NeedsFallback` — either a
    /// genuine `.notdef` miss (no loaded font covers the code point) or a
    /// shaped result that [`glyph_acceptable`] rejected as unsanctioned color
    /// art. Both cases get the SAME chain because both mean "cosmic-text /
    /// fontdb couldn't legitimately show this"; only CoreText's full system
    /// cascade (macOS) or a synthesized placeholder can do better.
    ///
    /// Order, matching the CoreText system cascade Terminal.app itself uses:
    /// 1. Render `text` through CoreText ([`render_coretext`]). A flat
    ///    (non-color) result is always legitimate — return it directly.
    /// 2. A color result is legitimate only when [`glyph_acceptable`]
    ///    sanctions it (explicit VS16, or the code point defaults to emoji
    ///    presentation) — if so, re-render at `emoji_px` for a crisp
    ///    downscale, mirroring `finalize_shaped_glyph`'s color upscale.
    /// 3. Otherwise retry forcing TEXT presentation (`U+FE0E`) on the leading
    ///    scalar — the same signal Messages.app/Notes.app use to keep a
    ///    double-covered symbol flat.
    /// 4. If nothing above produced a usable result, synthesize a tofu-box
    ///    placeholder ([`synthesize_tofu_glyph`]) so a code point that
    ///    resolves to SOMETHING somewhere never just vanishes.
    ///
    /// Non-macOS has no system cascade to defer to, so it always synthesizes
    /// the tofu box.
    #[cfg(target_os = "macos")]
    fn recover_glyph(&mut self, text: &str, render_px: f32) -> Option<RasterizedGlyph> {
        if let Some(g) = render_coretext(text, render_px) {
            if !g.is_color {
                return Some(g);
            }
            if glyph_acceptable(text, true) {
                if self.emoji_px > render_px
                    && let Some(hi) = render_coretext(text, self.emoji_px)
                {
                    return Some(hi);
                }
                return Some(g);
            }
            // Rejected color: retry forcing text presentation (VS15) on the
            // base codepoint before giving up on a real glyph.
            if let Some(base) = text.chars().next() {
                let mut forced = String::with_capacity(text.len() + 3);
                forced.push(base);
                forced.push('\u{FE0E}');
                if let Some(flat) = render_coretext(&forced, render_px).filter(|g| !g.is_color) {
                    return Some(flat);
                }
            }
        }
        // CoreText found nothing usable at all (true universal `.notdef`), or
        // found only unsanctioned color art with no flat alternative — either
        // way, show a placeholder rather than silently dropping the cell.
        Some(synthesize_tofu_glyph(render_px))
    }

    #[cfg(not(target_os = "macos"))]
    fn recover_glyph(&mut self, _text: &str, render_px: f32) -> Option<RasterizedGlyph> {
        Some(synthesize_tofu_glyph(render_px))
    }

    /// Collect rasterized glyphs from the already-shaped buffer. Shared by
    /// every shaping path (`build_glyphs`, `build_glyphs_with_family`, and
    /// transitively `rasterize_cluster`). `text` is the exact string that was
    /// just shaped into `self.buffer`; each glyph is gated on its own
    /// substring of `text` via [`Text::finalize_shaped_glyph`] (not the whole
    /// buffer), matching `rasterize_run`'s per-glyph granularity.
    fn collect_glyphs(&mut self, text: &str) -> Vec<RasterizedGlyph> {
        // Clone the shaped glyphs out of `self.buffer` first: `finalize_shaped_glyph`
        // and `recover_glyph` need `&mut self` (for the swash cache / CoreText),
        // which would conflict with a live borrow from `self.buffer.layout_runs()`.
        let glyphs: Vec<cosmic_text::LayoutGlyph> = self
            .buffer
            .layout_runs()
            .flat_map(|run| run.glyphs.iter().cloned())
            .collect();

        let mut out = Vec::new();
        for glyph in &glyphs {
            let gate_text = &text[glyph.start..glyph.end];
            match self.finalize_shaped_glyph(gate_text, glyph) {
                GlyphResolution::Draw(g) => out.push(g),
                GlyphResolution::Blank => {}
                GlyphResolution::NeedsFallback => {
                    // CoreText (or the tofu box) resolves the WHOLE input text
                    // in one pass, so once we've deferred to it we stop —
                    // pushing cosmic-text's sibling glyphs alongside a
                    // CoreText replacement would duplicate ink for the same
                    // input text.
                    if let Some(g) = self.recover_glyph(text, self.font_px) {
                        out.push(g);
                    }
                    break;
                }
            }
        }
        out
    }

    /// Shape and rasterize a multi-cell run of characters as a single shaping
    /// unit so OpenType ligatures (GSUB liga) are resolved across cell boundaries.
    ///
    /// Returns one [`RunGlyph`] per input *character* (Unicode scalar, not byte).
    /// The first character of each shaped output glyph carries the rasterized
    /// bitmaps; subsequent cells consumed by the same output shape (ligature
    /// continuations) carry empty bitmaps and `advance_cells == 0`. The caller
    /// must blank-render those continuation cells.
    ///
    /// `cell_w` is the nominal single-cell advance in physical pixels, used to
    /// compute `advance_cells` for each output glyph.
    pub fn rasterize_run(
        &mut self,
        text: &str,
        bold: bool,
        italic: bool,
        cell_w: f32,
    ) -> Vec<RunGlyph> {
        let char_count = text.chars().count();
        if char_count == 0 {
            return Vec::new();
        }

        let vw = self.variation_weight;
        let vs = self.variation_stretch;
        let attrs = build_attrs(
            self.family.as_family(),
            bold,
            italic,
            &self.font_features,
            vw,
            vs,
        );
        self.buffer.set_text(text, &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);

        // We need to map shaped output glyphs back to input character positions.
        // Each LayoutGlyph carries `start`/`end` byte offsets into the input string.
        // Build a byte_offset → char_index lookup for all scalar boundaries.
        let char_starts: Vec<usize> = text.char_indices().map(|(byte_off, _)| byte_off).collect();
        // Map byte offset → char index. We'll do a linear search since runs are short.
        let byte_to_char = |byte_off: usize| -> usize {
            char_starts.iter().position(|&b| b == byte_off).unwrap_or(0)
        };

        // Allocate output slots — one per input character.
        let mut slots: Vec<RunGlyph> = (0..char_count)
            .map(|_| RunGlyph {
                glyphs: Vec::new(),
                advance_cells: 0,
            })
            .collect();

        // Clone the shaped glyphs out of `self.buffer` first: `finalize_shaped_glyph`
        // needs `&mut self` (for the swash cache), which would conflict with a
        // live borrow from `self.buffer.layout_runs()` — same reason
        // `collect_glyphs` does this.
        let glyphs: Vec<cosmic_text::LayoutGlyph> = self
            .buffer
            .layout_runs()
            .flat_map(|run| run.glyphs.iter().cloned())
            .collect();

        // For each shaped glyph, deposit its rasterized bitmap in the output slot
        // that corresponds to the first input character of the glyph's byte range.
        for glyph in &glyphs {
            let advance = glyph.w;
            let char_idx = byte_to_char(glyph.start);
            // How many input cells does this advance span?
            let span = if cell_w > 0.0 {
                ((advance / cell_w).round() as usize).max(1)
            } else {
                1
            };

            let gate_text = &text[glyph.start..glyph.end];
            match self.finalize_shaped_glyph(gate_text, glyph) {
                GlyphResolution::Draw(rg) => {
                    if char_idx < slots.len() {
                        slots[char_idx].glyphs.push(rg);
                        slots[char_idx].advance_cells = slots[char_idx].advance_cells.max(span);
                    }
                }
                GlyphResolution::Blank => {
                    // Advance-only glyph (space, control char, or a combining
                    // mark with no ink of its own): mark the slot so the
                    // caller knows this cell was shaped but blank.
                    if char_idx < slots.len() {
                        slots[char_idx].advance_cells = slots[char_idx].advance_cells.max(span);
                    }
                }
                GlyphResolution::NeedsFallback => {
                    // `App::liga_eligible` (src/app/render.rs) is supposed to
                    // keep any character the primary font doesn't cover out of
                    // a run entirely (`Text::primary_font_covers`), so a real
                    // ligature's constituent glyphs should never land here —
                    // every character in a legitimate ligature is by
                    // construction covered by the primary font's own GSUB
                    // table (see the `presentation` module docs). If this
                    // fires, that invariant has been violated upstream;
                    // surface it loudly in debug/test builds rather than
                    // silently dropping ink, while still failing safe in
                    // release by treating it like a `.notdef` miss
                    // (advance-only, no tofu box — this run path shapes
                    // ligature/ASCII text where a miss should just stay blank).
                    debug_assert!(
                        false,
                        "run glyph needs fallback despite liga_eligible coverage gate: {:?}",
                        gate_text
                    );
                    if char_idx < slots.len() {
                        slots[char_idx].advance_cells = slots[char_idx].advance_cells.max(span);
                    }
                }
            }
        }

        // Ensure every slot has advance_cells >= 1 so callers can advance.
        for slot in &mut slots {
            if slot.advance_cells == 0 {
                slot.advance_cells = 1;
            }
        }

        slots
    }

    /// Probe whether the primary font loaded by this `Text` instance carries an
    /// OpenType GSUB `liga` (standard ligatures) feature, which is a prerequisite
    /// for run-level shaping to produce any ligature output.
    ///
    /// This is a best-effort heuristic: if the font system has no shaped run from
    /// which we can read the underlying font's feature set we fall back to `false`.
    /// False negatives (returning `false` for a font that does have liga) are safe
    /// — they just disable the ligature path and fall back to per-char shaping.
    /// False positives (returning `true` for a font without liga) are also safe:
    /// run-level shaping simply returns the same per-char result.
    ///
    /// Detection strategy: shape "fi" and check whether the resulting shaped output
    /// contains *fewer* glyphs than the two input characters. A real `liga` font
    /// collapses "fi" into a single ligature glyph; a font without liga returns two
    /// separate glyph records.
    pub fn has_ligatures(&mut self) -> bool {
        let vw = self.variation_weight;
        let vs = self.variation_stretch;
        let attrs = build_attrs(
            self.family.as_family(),
            false,
            false,
            &self.font_features,
            vw,
            vs,
        );
        self.buffer.set_text("fi", &attrs, Shaping::Advanced, None);
        self.buffer.shape_until_scroll(&mut self.font_system, false);

        let glyph_count: usize = self.buffer.layout_runs().map(|r| r.glyphs.len()).sum();
        // "fi" has 2 input characters; a liga font collapses them into 1 glyph.
        glyph_count < 2
    }
}

/// Synthesize a simple monochrome tofu-box placeholder — an outlined
/// rectangle, proportioned like a typical font's own `.notdef` glyph — for a
/// codepoint that resolved to *something* in the font chain but not to a
/// legitimate flat glyph (`glyph_acceptable` rejected every color result on
/// offer, per the `presentation` module's policy, and no font in the chain
/// had a non-color alternative). Renders as a coverage mask (`is_color:
/// false`) so the renderer tints it with the cell's foreground color like any
/// other glyph — a visible "something is here but can't be shown correctly"
/// marker, matching how kitty/alacritty/ghostty already handle unrenderable
/// codepoints, rather than the silent blank glassy used to produce for this
/// specific case. Also the terminal fallback for a TRUE `.notdef` miss
/// (nothing anywhere covers the codepoint) on the single-character/cluster
/// path — see [`Text::recover_glyph`]. The ligature-run path
/// (`Text::rasterize_run`) is the one exception that still draws nothing for
/// a miss: a `.notdef` or presentation-rejected glyph there just advances the
/// cell, since that path shapes ligature/ASCII text where a tofu box mid-run
/// would be visually noisier than a gap.
fn synthesize_tofu_glyph(font_px: f32) -> RasterizedGlyph {
    let width = (font_px * 0.55).round().max(2.0) as u32;
    let height = (font_px * 0.72).round().max(2.0) as u32;
    let stroke = ((font_px * 0.06).round() as u32).max(1);
    let mut data = vec![0u8; (width * height) as usize];
    for y in 0..height {
        for x in 0..width {
            let on_border = x < stroke || x + stroke >= width || y < stroke || y + stroke >= height;
            if on_border {
                data[(y * width + x) as usize] = 255;
            }
        }
    }
    RasterizedGlyph {
        width,
        height,
        left: (font_px * 0.08).round() as i32,
        top: (font_px * 0.72).round() as i32,
        is_color: false,
        data,
        advance: 0.0,
    }
}

/// Render a cluster through CoreText's system font cascade — the universal macOS
/// fallback, used whenever cosmic-text/rustybuzz can't render a cluster correctly:
///
///   1. ZWJ compound emoji (🏳️‍⚧️): rustybuzz doesn't apply Apple Color Emoji's
///      GSUB ZWJ lookup chain, so the sequence shatters into components.
///   2. Code points absent from glassy's curated font chain (e.g. ⏵ U+23F5, which
///      lives in STIX Two Math): cosmic-text returns `.notdef` and would draw tofu.
///
/// CoreText shapes through the same per-codepoint cascade Terminal.app uses, so it
/// resolves both cases. We render with a monospace base font and let CoreText
/// cascade to whatever system font covers each character.
///
/// The rendered bitmap is inspected: a purely grayscale result is returned as a
/// single-channel coverage **mask** (`is_color = false`) so the renderer tints it
/// with the cell's foreground color (correct for text symbols like ⏵); a result
/// with any chroma is returned as straight **RGBA** (`is_color = true`) for color
/// emoji. Returns `None` if CoreText also produced nothing.
#[cfg(target_os = "macos")]
fn render_coretext(cluster: &str, render_px: f32) -> Option<RasterizedGlyph> {
    use core_foundation::attributed_string::CFMutableAttributedString;
    use core_foundation::base::{CFRange, TCFType};
    use core_foundation::string::CFString;
    use core_graphics::base::{kCGBitmapByteOrder32Host, kCGImageAlphaPremultipliedFirst};
    use core_graphics::color_space::CGColorSpace;
    use core_graphics::context::CGContext;
    use core_text::line::CTLine;
    use core_text::string_attributes::kCTFontAttributeName;

    // Menlo is the macOS terminal default monospace; CoreText cascades from it to
    // whatever system font covers each code point (Apple Color Emoji, STIX, …).
    let font = core_text::font::new_from_name("Menlo", render_px as f64).ok()?;

    let cf_str = CFString::new(cluster);
    let mut attr = CFMutableAttributedString::new();
    attr.replace_str(&cf_str, CFRange::init(0, 0));
    // char_len() is the UTF-16 length, which is what CFRange expects.
    let full = CFRange::init(0, cf_str.char_len());
    // SAFETY: kCTFontAttributeName is an extern "C" static from CoreText — the
    // documented way to name the font attribute on a CFAttributedString.
    unsafe {
        attr.set_attribute(full, kCTFontAttributeName, &font);
    }

    let line = CTLine::new_with_attributed_string(attr.as_concrete_TypeRef());

    // Measure inked bounds against a 1×1 probe context (bounds don't depend on size).
    let rgb = CGColorSpace::create_device_rgb();
    let bitmap_info = kCGBitmapByteOrder32Host | kCGImageAlphaPremultipliedFirst;
    let probe = CGContext::create_bitmap_context(None, 1, 1, 8, 4, &rgb, bitmap_info);
    let bounds = line.get_image_bounds(&probe);

    let w = bounds.size.width.ceil() as usize;
    let h = bounds.size.height.ceil() as usize;
    if w == 0 || h == 0 {
        return None;
    }

    let stride = w * 4;
    let mut ctx = CGContext::create_bitmap_context(None, w, h, 8, stride, &rgb, bitmap_info);

    // CGBitmapContext backing-store memory is already top-down (row 0 = top
    // scanline), and CTLine::draw renders glyphs upright into Quartz's native
    // Y-up user space (`set_text_position(-bounds.origin.x, -bounds.origin.y)`
    // + `top = (bounds.origin.y + h as f64).round()`), so no CTM flip is wanted.
    ctx.set_should_antialias(true);
    // Fill text white so a monochrome glyph's coverage lands in the alpha channel
    // (premultiplied white → R=G=B=A=coverage). Color glyphs ignore the fill.
    ctx.set_rgb_fill_color(1.0, 1.0, 1.0, 1.0);

    // Shift so the glyph's inked box starts at the buffer origin (bounds.origin can
    // be negative — ink left of the pen / below the baseline).
    ctx.set_text_position(-bounds.origin.x, -bounds.origin.y);
    line.draw(&ctx);

    // ctx.data() is premultiplied BGRA (kCGBitmapByteOrder32Host + AlphaPremultipliedFirst
    // on little-endian). Detect whether the glyph carries chroma: a text symbol comes
    // back grayscale (R==G==B per pixel), a color emoji does not.
    let src = ctx.data();
    let is_color = src
        .as_chunks::<4>()
        .0
        .iter()
        .any(|px| px[3] != 0 && (px[0] != px[1] || px[1] != px[2]));

    let left = bounds.origin.x.floor() as i32;
    // top = distance baseline → top of bitmap (positive above baseline). CoreText
    // origin.y = baseline → bottom of ink, so top = origin.y + h.
    let top = (bounds.origin.y + h as f64).round() as i32;

    if is_color {
        // Un-premultiply BGRA → straight RGBA for the color atlas (Rgba8Unorm).
        let mut data = vec![0u8; w * h * 4];
        for (dst, px) in data
            .as_chunks_mut::<4>()
            .0
            .iter_mut()
            .zip(src.as_chunks::<4>().0.iter())
        {
            let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
            if a == 0 {
                continue;
            }
            let unpre =
                |c: u8| -> u8 { ((c as u16 * 255 + a as u16 / 2) / a as u16).min(255) as u8 };
            dst[0] = unpre(r);
            dst[1] = unpre(g);
            dst[2] = unpre(b);
            dst[3] = a;
        }
        Some(RasterizedGlyph {
            width: w as u32,
            height: h as u32,
            left,
            top,
            is_color: true,
            data,
            advance: 0.0,
        })
    } else {
        // Monochrome: take the alpha channel as an R8 coverage mask so the renderer
        // tints it with the cell's foreground color.
        let data: Vec<u8> = src.as_chunks::<4>().0.iter().map(|px| px[3]).collect();
        Some(RasterizedGlyph {
            width: w as u32,
            height: h as u32,
            left,
            top,
            is_color: false,
            data,
            advance: 0.0,
        })
    }
}

#[cfg(test)]
mod tofu_tests {
    use super::*;

    /// Pure geometry check, independent of any installed font: the synthesized
    /// tofu box must be a non-color coverage mask with a visible border (not
    /// an all-transparent no-op) and a sane, non-degenerate size at a typical
    /// terminal font size.
    #[test]
    fn synthesize_tofu_glyph_has_a_visible_border() {
        let g = synthesize_tofu_glyph(14.0);
        assert!(!g.is_color, "tofu box must be a mask, not color art");
        assert!(
            g.width >= 2 && g.height >= 2,
            "tofu box must have real area"
        );
        assert_eq!(
            g.data.len(),
            (g.width * g.height) as usize,
            "mask data must be one byte per pixel"
        );
        // At least the four corner pixels (always on the border) must be painted.
        let at = |x: u32, y: u32| g.data[(y * g.width + x) as usize];
        assert_eq!(at(0, 0), 255, "top-left corner must be on the border");
        assert_eq!(
            at(g.width - 1, g.height - 1),
            255,
            "bottom-right corner must be on the border"
        );
        // The box must not be solid-filled — it's an outline, so the center
        // (for a box large enough to have one) must be unpainted.
        if g.width > 4 && g.height > 4 {
            assert_eq!(
                at(g.width / 2, g.height / 2),
                0,
                "tofu box must be a hollow outline, not a filled rectangle"
            );
        }
    }

    /// The box must scale up with font size rather than staying a fixed pixel
    /// size (which would look wrong at large font sizes).
    #[test]
    fn synthesize_tofu_glyph_scales_with_font_size() {
        let small = synthesize_tofu_glyph(10.0);
        let large = synthesize_tofu_glyph(40.0);
        assert!(large.width > small.width);
        assert!(large.height > small.height);
    }

    /// Degenerate (near-zero) font sizes must not panic or divide by zero —
    /// the `.max(2.0)` floor must hold.
    #[test]
    fn synthesize_tofu_glyph_handles_tiny_font_size_without_panic() {
        let g = synthesize_tofu_glyph(0.0);
        assert!(g.width >= 2 && g.height >= 2);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn glyph_alpha_at(g: &RasterizedGlyph, x: usize, y: usize) -> u8 {
        let idx = y * g.width as usize + x;
        if g.is_color {
            g.data[idx * 4 + 3]
        } else {
            g.data[idx]
        }
    }

    /// Normalized vertical alpha centroid in `[0.0, 1.0]` (`0.0` = top edge,
    /// `1.0` = bottom edge): `Σ((y + 0.5) * alpha) / (h * Σ(alpha))`.
    fn alpha_vertical_centroid(g: &RasterizedGlyph) -> f32 {
        let w = g.width as usize;
        let h = g.height as usize;
        assert!(w > 0 && h > 0, "glyph must have non-zero dimensions");
        let mut weighted = 0.0f64;
        let mut total = 0.0f64;
        for y in 0..h {
            let cy = y as f64 + 0.5;
            for x in 0..w {
                let a = glyph_alpha_at(g, x, y) as f64;
                weighted += cy * a;
                total += a;
            }
        }
        assert!(total > 0.0, "glyph must have non-zero ink");
        (weighted / (h as f64 * total)) as f32
    }

    /// Symmetric top-half vs bottom-half alpha sums (skipping the exact midline
    /// row when `height` is odd so neither half is biased by an extra row).
    fn alpha_half_sums(g: &RasterizedGlyph) -> (f64, f64) {
        let w = g.width as usize;
        let h = g.height as usize;
        let top_end = h / 2;
        let bot_start = h.div_ceil(2);
        let mut top = 0.0f64;
        let mut bot = 0.0f64;
        for y in 0..top_end {
            for x in 0..w {
                top += glyph_alpha_at(g, x, y) as f64;
            }
        }
        for y in bot_start..h {
            for x in 0..w {
                bot += glyph_alpha_at(g, x, y) as f64;
            }
        }
        (top, bot)
    }

    /// Symmetric four-quadrant alpha sums `(top-left, top-right, bottom-left,
    /// bottom-right)`, skipping exact midline rows/columns on odd dimensions.
    #[cfg(target_os = "macos")]
    fn alpha_quadrant_sums(g: &RasterizedGlyph) -> (f64, f64, f64, f64) {
        let w = g.width as usize;
        let h = g.height as usize;
        let x_left_end = w / 2;
        let x_right_start = w.div_ceil(2);
        let y_top_end = h / 2;
        let y_bot_start = h.div_ceil(2);
        let mut tl = 0.0f64;
        let mut tr = 0.0f64;
        let mut bl = 0.0f64;
        let mut br = 0.0f64;
        for y in 0..h {
            let is_top = y < y_top_end;
            let is_bot = y >= y_bot_start;
            if !is_top && !is_bot {
                continue;
            }
            for x in 0..w {
                let a = glyph_alpha_at(g, x, y) as f64;
                if x < x_left_end {
                    if is_top {
                        tl += a;
                    } else {
                        bl += a;
                    }
                } else if x >= x_right_start {
                    if is_top {
                        tr += a;
                    } else {
                        br += a;
                    }
                }
            }
        }
        (tl, tr, bl, br)
    }

    /// Hermetic system-font-only `Text` builder for orientation tests: loads
    /// directly from explicit OS system font paths without touching `$HOME`,
    /// `~/Library/Fonts`, font caches, `fc-match`, or environment variables.
    fn load_system_test_text(font_px: f32) -> Option<Text> {
        let mut db = fontdb::Database::new();

        #[cfg(target_os = "macos")]
        {
            db.load_font_file(std::path::Path::new("/System/Library/Fonts/Menlo.ttc"))
                .ok()?;
        }

        #[cfg(not(target_os = "macos"))]
        {
            const SYSTEM_MONO_PATHS: &[&str] = &[
                "/usr/share/fonts/truetype/dejavu/DejaVuSansMono.ttf",
                "/usr/share/fonts/dejavu-sans-mono-fonts/DejaVuSansMono.ttf",
                "/usr/share/fonts/TTF/DejaVuSansMono.ttf",
                "/usr/share/fonts/liberation/LiberationMono-Regular.ttf",
            ];
            let primary = SYSTEM_MONO_PATHS
                .iter()
                .copied()
                .map(std::path::Path::new)
                .find(|p| p.is_file())?;
            db.load_font_file(primary).ok()?;
        }

        let family_name = db
            .faces()
            .next()
            .and_then(|f| f.families.first().map(|(n, _)| n.clone()))?;
        db.set_monospace_family(family_name.clone());

        #[cfg(target_os = "macos")]
        {
            for path in [
                "/System/Library/Fonts/Apple Color Emoji.ttc",
                "/System/Library/Fonts/Apple Symbols.ttf",
                "/System/Library/Fonts/Symbol.ttf",
            ] {
                let _ = db.load_font_file(std::path::Path::new(path));
            }
        }

        let emoji_family = db
            .faces()
            .find(|f| {
                f.families
                    .iter()
                    .any(|(name, _)| name.to_lowercase().contains("emoji"))
            })
            .and_then(|f| f.families.first().map(|(n, _)| n.clone()));

        let font_system = FontSystem::new_with_locale_and_db("en-US".to_string(), db);
        let line_height = (font_px * 1.30).round();
        let metrics = Metrics::new(font_px, line_height);

        Some(Text {
            font_system,
            swash_cache: SwashCache::new(),
            buffer: Buffer::new_empty(metrics),
            family: FamilyOwned::Named(family_name),
            font_features: FontFeatures::new(),
            emoji_family,
            font_px,
            emoji_px: emoji_raster_px(line_height),
            bold_family: None,
            italic_family: None,
            bold_italic_family: None,
            symbol_map: Vec::new(),
            variation_weight: None,
            variation_stretch: None,
        })
    }

    #[test]
    fn swash_ascii_and_latin_glyphs_are_upright() {
        #[cfg(target_os = "macos")]
        let mut text = load_system_test_text(24.0)
            .expect("macOS system font /System/Library/Fonts/Menlo.ttc must load");
        #[cfg(not(target_os = "macos"))]
        let Some(mut text) = load_system_test_text(24.0) else {
            return;
        };

        let g_t = text.rasterize('T', false, false);
        assert_eq!(g_t.len(), 1);
        assert!(!g_t[0].is_color);
        let cy_t = alpha_vertical_centroid(&g_t[0]);
        let (top_t, bot_t) = alpha_half_sums(&g_t[0]);
        assert!(
            cy_t < 0.45 && top_t > bot_t,
            "'T' must be top-heavy (cy={cy_t:.3}, top={top_t:.1}, bot={bot_t:.1})"
        );

        let g_l = text.rasterize('L', false, false);
        assert_eq!(g_l.len(), 1);
        assert!(!g_l[0].is_color);
        let cy_l = alpha_vertical_centroid(&g_l[0]);
        let (top_l, bot_l) = alpha_half_sums(&g_l[0]);
        assert!(
            cy_l > 0.55 && bot_l > top_l,
            "'L' must be bottom-heavy (cy={cy_l:.3}, top={top_l:.1}, bot={bot_l:.1})"
        );

        let g_a = text.rasterize('A', false, false);
        assert_eq!(g_a.len(), 1);
        assert!(!g_a[0].is_color);
        let cy_a = alpha_vertical_centroid(&g_a[0]);
        assert!(cy_a > 0.51, "'A' must be bottom-heavy (cy={cy_a:.3})");

        let g_e_acute = text.rasterize('é', false, false);
        assert_eq!(g_e_acute.len(), 1);
        assert!(!g_e_acute[0].is_color);
        let cy_e = alpha_vertical_centroid(&g_e_acute[0]);
        assert!(cy_e > 0.53, "'é' must be bottom-heavy (cy={cy_e:.3})");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn coretext_matches_swash_vertical_orientation_for_ascii() {
        let mut text = load_system_test_text(24.0)
            .expect("macOS system font /System/Library/Fonts/Menlo.ttc must load");

        let swash_t = text.rasterize('T', false, false);
        assert_eq!(swash_t.len(), 1);
        assert!(!swash_t[0].is_color);
        let ct_t = render_coretext("T", 24.0).expect("CoreText must rasterize 'T'");
        assert!(!ct_t.is_color);
        let cy_swash_t = alpha_vertical_centroid(&swash_t[0]);
        let cy_ct_t = alpha_vertical_centroid(&ct_t);
        assert!(
            cy_swash_t < 0.45,
            "swash 'T' must be top-heavy (cy={cy_swash_t:.3})"
        );
        assert!(
            cy_ct_t < 0.45,
            "CoreText 'T' must be top-heavy (cy={cy_ct_t:.3})"
        );

        let swash_l = text.rasterize('L', false, false);
        assert_eq!(swash_l.len(), 1);
        assert!(!swash_l[0].is_color);
        let ct_l = render_coretext("L", 24.0).expect("CoreText must rasterize 'L'");
        assert!(!ct_l.is_color);
        let cy_swash_l = alpha_vertical_centroid(&swash_l[0]);
        let cy_ct_l = alpha_vertical_centroid(&ct_l);
        assert!(
            cy_swash_l > 0.55,
            "swash 'L' must be bottom-heavy (cy={cy_swash_l:.3})"
        );
        assert!(
            cy_ct_l > 0.55,
            "CoreText 'L' must be bottom-heavy (cy={cy_ct_l:.3})"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_cjk_fallback_glyphs_are_upright() {
        // Deliberately excludes CJK faces from fontdb (matching production
        // `load_fallback_fonts_macos`) so these route through `render_coretext`.
        let mut text = load_system_test_text(24.0)
            .expect("macOS system font /System/Library/Fonts/Menlo.ttc must load");

        let mut cy_down = None;
        for ch in ['\u{4E0B}', '\u{3012}', '\u{30C6}'] {
            // 下, 〒, テ — all strongly top-heavy
            let glyphs = text.rasterize(ch, false, false);
            assert!(
                !glyphs.is_empty(),
                "CJK fallback glyph {ch:?} must produce non-empty output"
            );
            let g = &glyphs[0];
            assert!(!g.is_color, "CJK fallback glyph {ch:?} must be a mask");
            let cy = alpha_vertical_centroid(g);
            let (top_alpha, bot_alpha) = alpha_half_sums(g);
            assert!(
                cy < 0.45 && top_alpha > bot_alpha,
                "{ch:?} must be upright and top-heavy (cy={cy:.3}, top={top_alpha:.1}, bot={bot_alpha:.1})"
            );
            if ch == '\u{4E0B}' {
                cy_down = Some(cy);
            }
        }

        // 上 — strongly bottom-heavy
        let up_glyphs = text.rasterize('\u{4E0A}', false, false);
        assert!(
            !up_glyphs.is_empty(),
            "CJK fallback glyph '上' must produce non-empty output"
        );
        let g_up = &up_glyphs[0];
        assert!(!g_up.is_color, "CJK fallback glyph '上' must be a mask");
        let cy_up = alpha_vertical_centroid(g_up);
        assert!(
            cy_up > 0.55,
            "'上' must be upright and bottom-heavy (cy={cy_up:.3})"
        );

        let cy_down = cy_down.expect("下 centroid recorded");
        assert!(
            cy_down + 0.15 < cy_up,
            "'下' (cy={cy_down:.3}) must be significantly higher than '上' (cy={cy_up:.3})"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_zwj_technologist_and_single_color_emoji_are_upright() {
        let mut text = load_system_test_text(32.0).expect("macOS system fonts must load");

        // 👨‍💻 ZWJ cluster via CoreText.
        let tech = text.rasterize_cluster("\u{1F468}\u{200D}\u{1F4BB}", false, false);
        assert_eq!(tech.len(), 1, "👨‍💻 ZWJ cluster must resolve to 1 glyph");
        let g = &tech[0];
        assert!(g.is_color, "👨‍💻 must rasterize as color emoji");
        let aspect = g.width as f32 / g.height as f32;
        assert!(
            aspect <= 1.35,
            "👨‍💻 must be a single combined glyph, not side-by-side components (aspect={aspect:.2})"
        );
        let cy = alpha_vertical_centroid(g);
        assert!(cy > 0.54, "👨‍💻 must be bottom-heavy (cy={cy:.3})");
        let (top_alpha, bot_alpha) = alpha_half_sums(g);
        assert!(
            bot_alpha > top_alpha * 1.25,
            "👨‍💻 bottom half must carry >1.25x top-half alpha (top={top_alpha:.1}, bot={bot_alpha:.1})"
        );

        // Warm head on top vs cool laptop/shirt on bottom: R/B ratio must be
        // substantially higher in the top half than the bottom half.
        let w = g.width as usize;
        let h = g.height as usize;
        let top_end = h / 2;
        let bot_start = h.div_ceil(2);
        let (mut top_r, mut top_b, mut bot_r, mut bot_b) = (0.0f64, 0.0f64, 0.0f64, 0.0f64);
        for y in 0..h {
            for x in 0..w {
                let i = (y * w + x) * 4;
                let r = g.data[i] as f64;
                let b = g.data[i + 2] as f64;
                let a = g.data[i + 3] as f64 / 255.0;
                if y < top_end {
                    top_r += r * a;
                    top_b += b * a;
                } else if y >= bot_start {
                    bot_r += r * a;
                    bot_b += b * a;
                }
            }
        }
        assert!(
            top_b > 0.0 && bot_b > 0.0,
            "expected non-zero blue channel in both halves of 👨‍💻"
        );
        let top_rb = top_r / top_b;
        let bot_rb = bot_r / bot_b;
        assert!(
            top_rb > bot_rb * 1.5,
            "👨‍💻 warm head must be on top and cool shirt/laptop on bottom (top R/B={top_rb:.2}, bot R/B={bot_rb:.2})"
        );

        // Single-codepoint color emoji via swash SBIX (Apple Color Emoji.ttc).
        let up_tri = text.rasterize('\u{1F53A}', false, false); // 🔺
        assert_eq!(up_tri.len(), 1);
        assert!(up_tri[0].is_color, "🔺 must render as color emoji");
        let cy_up_tri = alpha_vertical_centroid(&up_tri[0]);
        assert!(
            cy_up_tri > 0.54,
            "🔺 must be bottom-heavy (cy={cy_up_tri:.3})"
        );

        let dn_tri = text.rasterize('\u{1F53B}', false, false); // 🔻
        assert_eq!(dn_tri.len(), 1);
        assert!(dn_tri[0].is_color, "🔻 must render as color emoji");
        let cy_dn_tri = alpha_vertical_centroid(&dn_tri[0]);
        assert!(cy_dn_tri < 0.46, "🔻 must be top-heavy (cy={cy_dn_tri:.3})");

        // 🚀 and 🌈 both lie along the BL→TR anti-diagonal.
        for ch in ['\u{1F680}', '\u{1F308}'] {
            let glyphs = text.rasterize(ch, false, false);
            assert_eq!(glyphs.len(), 1, "{ch:?} must produce 1 glyph");
            assert!(glyphs[0].is_color, "{ch:?} must render as color emoji");
            let (tl, tr, bl, br) = alpha_quadrant_sums(&glyphs[0]);
            assert!(
                (tr + bl) > (tl + br) * 1.5,
                "{ch:?} must be anti-diagonal BL→TR (TR+BL={:.1}, TL+BR={:.1})",
                tr + bl,
                tl + br
            );
        }
    }
}
