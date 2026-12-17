#!/usr/bin/env bash
# Reproducible headless reliability & unsigned release-path verification demo.
#
# Runs completely headlessly in an isolated temporary HOME/XDG sandbox:
#   - No GUI windows launched
#   - No code signing
#   - Never accesses real shell history, keyboard, clipboard, profiles, or $HOME
#   - Bounded cargo build jobs (default: -j1; override via GLASSY_BUILD_JOBS or CARGO_JOBS)

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

VERSION="$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' Cargo.toml)"
[ -n "$VERSION" ] || { echo "error: could not parse version from Cargo.toml" >&2; exit 1; }
JOBS="${GLASSY_BUILD_JOBS:-${CARGO_JOBS:-1}}"

SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/glassy-demo.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT

ISO_HOME="$SANDBOX/home"
mkdir -p "$ISO_HOME" "$SANDBOX/cfg" "$SANDBOX/data" "$SANDBOX/state" "$SANDBOX/cache" "$SANDBOX/run"
chmod 700 "$SANDBOX/run"

# Preserve Cargo/Rustup toolchains while isolating all user-facing paths.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$ISO_HOME"
export ZDOTDIR="$ISO_HOME"
export XDG_CONFIG_HOME="$SANDBOX/cfg"
export XDG_DATA_HOME="$SANDBOX/data"
export XDG_STATE_HOME="$SANDBOX/state"
export XDG_CACHE_HOME="$SANDBOX/cache"
export XDG_RUNTIME_DIR="$SANDBOX/run"
export HISTFILE=/dev/null

echo "==> [1/6] Production-path synthetic PTY reliability harness (--locked -j${JOBS})"
cargo test --locked -j"$JOBS" --test pty_reliability

echo "==> [2/6] Terminfo compile & lookup verification (isolated dir)"
TI_DIR="$SANDBOX/terminfo"
mkdir -p "$TI_DIR"
tic -x -o "$TI_DIR" terminfo/glassy.terminfo
infocmp -A "$TI_DIR" glassy-256color >/dev/null
echo "    ok: glassy-256color compiled into $TI_DIR"

echo "==> [3/6] Shell scripts & actual install.sh end-to-end tests (isolated temp HOME)"
bash -n scripts/install.sh
if command -v zsh >/dev/null 2>&1; then
    zsh -n shell-integration/glassy.zsh
else
    echo "    note: zsh not installed; skipped glassy.zsh syntax check"
fi
bash -n shell-integration/glassy.bash
cargo test --locked -j1 --test installer_e2e
echo "    ok: actual scripts/install.sh verified (clean install, checksum refusal, custom paths, repeat upgrade)"

echo "==> [4/6] Homebrew formula & cask template rendering + ruby syntax check"
render_homebrew_template() {
    local tmpl_path="$1" out_path="$2"
    # Match .github/workflows/release.yml: substitute GLASSY_VERSION_PLAIN before
    # its prefix GLASSY_VERSION, and cover every GLASSY_SHA256* token.
    sed \
        -e "s|GLASSY_VERSION_PLAIN|${VERSION}|g" \
        -e "s|GLASSY_VERSION|v${VERSION}|g" \
        -e "s|GLASSY_SHA256_DMG_AARCH64|$(printf '%064x' 1)|g" \
        -e "s|GLASSY_SHA256_DMG_X86_64|$(printf '%064x' 2)|g" \
        -e "s|GLASSY_SHA256_LINUX_X86_64|$(printf '%064x' 3)|g" \
        -e "s|GLASSY_SHA256_AARCH64|$(printf '%064x' 4)|g" \
        -e "s|GLASSY_SHA256_X86_64|$(printf '%064x' 5)|g" \
        -e "s|GLASSY_SHA256|$(printf '%064x' 6)|g" \
        "$tmpl_path" > "$out_path"
}

assert_no_unresolved_tokens() {
    local file="$1"
    # Explicit failure branch: Bash `set -e` exempts `! grep ...` so a negated
    # grep would silently ignore leftover GLASSY_* placeholders.
    if grep -q 'GLASSY_' "$file"; then
        echo "error: unresolved GLASSY_ placeholder token(s) in $file" >&2
        grep -n 'GLASSY_' "$file" >&2 || true
        return 1
    fi
}

for tmpl in formula cask; do
    out="$SANDBOX/${tmpl}.rb"
    render_homebrew_template "packaging/homebrew/tap/${tmpl}.rb.tmpl" "$out"
    assert_no_unresolved_tokens "$out"
    ruby -c "$out" >/dev/null
done

# Negative fixture: prove the guard rejects a deliberately unresolved placeholder.
bad_tmpl="$SANDBOX/unresolved.rb.tmpl"
bad_out="$SANDBOX/unresolved.rb"
printf 'sha256 "GLASSY_UNRESOLVED_FIXTURE"\n' > "$bad_tmpl"
render_homebrew_template "$bad_tmpl" "$bad_out"
if assert_no_unresolved_tokens "$bad_out" 2>/dev/null; then
    echo "error: assert_no_unresolved_tokens failed to reject unresolved fixture" >&2
    exit 1
fi
echo "    ok: formula.rb and cask.rb render cleanly with valid Ruby syntax (unresolved fixture rejected)"

echo "==> [5/6] Release binary build (--locked -j${JOBS}) + headless CLI + staged Makefile install"
cargo build --release --locked -j"$JOBS"
./target/release/glassy --version
./target/release/glassy --help >/dev/null

STAGE="$SANDBOX/stage"
make install PREFIX=/usr/local DESTDIR="$STAGE" >/dev/null
"$STAGE/usr/local/bin/glassy" --version >/dev/null
test -f "$STAGE/usr/local/share/man/man1/glassy.1"
test -f "$STAGE/usr/local/share/applications/glassy.desktop"
make uninstall PREFIX=/usr/local DESTDIR="$STAGE" >/dev/null
test ! -e "$STAGE/usr/local/bin/glassy"
echo "    ok: staged install + uninstall clean"

echo "==> [6/6] Unsigned Glassy.app bundle assembly & Info.plist lint (no signing, no GUI)"
if [ "$(uname -s)" = "Darwin" ]; then
    APP="$SANDBOX/Glassy.app"
    mkdir -p "$APP/Contents/MacOS" "$APP/Contents/Resources"
    cp target/release/glassy "$APP/Contents/MacOS/glassy"
    chmod 755 "$APP/Contents/MacOS/glassy"
    cp assets/icons/glassy-pink.icns "$APP/Contents/Resources/glassy.icns"
    printf 'APPL????' > "$APP/Contents/PkgInfo"
    cat > "$APP/Contents/Info.plist" <<PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN"
  "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleIdentifier</key>
  <string>io.github.alliecatowo.glassy</string>
  <key>CFBundleName</key>
  <string>Glassy</string>
  <key>CFBundleDisplayName</key>
  <string>Glassy</string>
  <key>CFBundleExecutable</key>
  <string>glassy</string>
  <key>CFBundleIconFile</key>
  <string>glassy</string>
  <key>CFBundleVersion</key>
  <string>${VERSION}</string>
  <key>CFBundleShortVersionString</key>
  <string>${VERSION}</string>
  <key>CFBundlePackageType</key>
  <string>APPL</string>
  <key>CFBundleSignature</key>
  <string>????</string>
  <key>LSApplicationCategoryType</key>
  <string>public.app-category.utilities</string>
  <key>LSMinimumSystemVersion</key>
  <string>11.0</string>
  <key>NSHighResolutionCapable</key>
  <true/>
  <key>NSSupportsAutomaticGraphicsSwitching</key>
  <true/>
</dict>
</plist>
PLIST
    plutil -lint "$APP/Contents/Info.plist" >/dev/null
    "$APP/Contents/MacOS/glassy" --version
else
    echo "    note: non-macOS host ($(uname -s)); skipped macOS Glassy.app bundle assembly and plutil lint"
fi
echo "==> All headless reliability and unsigned release-path checks passed."
