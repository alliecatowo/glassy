#!/usr/bin/env bash
# Reproducible macOS reliability & unsigned release-path verification demo.
#
# Runs completely headlessly in an isolated temporary HOME/XDG sandbox:
#   - No GUI windows launched
#   - No code signing
#   - Never accesses real shell history, keyboard, clipboard, profiles, or $HOME
#   - Bounded to at most 2 cargo build jobs (-j2)

set -euo pipefail

REPO_ROOT="$(cd "$(dirname "$0")/.." && pwd)"
cd "$REPO_ROOT"

VERSION="$(awk -F'"' '/^version[[:space:]]*=/ { print $2; exit }' Cargo.toml)"
[ -n "$VERSION" ] || { echo "error: could not parse version from Cargo.toml" >&2; exit 1; }

SANDBOX="$(mktemp -d "${TMPDIR:-/tmp}/glassy-demo.XXXXXX")"
trap 'rm -rf "$SANDBOX"' EXIT

ISO_HOME="$SANDBOX/home"
mkdir -p "$ISO_HOME" "$SANDBOX/cfg" "$SANDBOX/data" "$SANDBOX/state" "$SANDBOX/cache"

# Preserve Cargo/Rustup toolchains while isolating all user-facing paths.
export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
export HOME="$ISO_HOME"
export ZDOTDIR="$ISO_HOME"
export XDG_CONFIG_HOME="$SANDBOX/cfg"
export XDG_DATA_HOME="$SANDBOX/data"
export XDG_STATE_HOME="$SANDBOX/state"
export XDG_CACHE_HOME="$SANDBOX/cache"
export HISTFILE=/dev/null

echo "==> [1/6] Production-path synthetic PTY reliability harness (-j2)"
cargo test -j2 --test pty_reliability

echo "==> [2/6] Terminfo compile & lookup verification (isolated dir)"
TI_DIR="$SANDBOX/terminfo"
mkdir -p "$TI_DIR"
tic -x -o "$TI_DIR" terminfo/glassy.terminfo
infocmp -A "$TI_DIR" glassy-256color >/dev/null
echo "    ok: glassy-256color compiled into $TI_DIR"

echo "==> [3/6] Shell scripts & install.sh fail-closed checksum checks"
bash -n scripts/install.sh
zsh -n shell-integration/glassy.zsh
bash -n shell-integration/glassy.bash

# Exercise the exact SHA256SUMS lookup logic from scripts/install.sh locally (offline).
printf 'deadbeef  glassy-arm64-macos\ncafebabe *glassy-x86_64-macos\n' > "$SANDBOX/SHA256SUMS"
match_arm="$(awk -v asset="glassy-arm64-macos" '{ file = $2; sub(/^\*/, "", file); if (file == asset) { print $1; exit } }' "$SANDBOX/SHA256SUMS")"
match_x64="$(awk -v asset="glassy-x86_64-macos" '{ file = $2; sub(/^\*/, "", file); if (file == asset) { print $1; exit } }' "$SANDBOX/SHA256SUMS")"
match_missing="$(awk -v asset="glassy-missing-macos" '{ file = $2; sub(/^\*/, "", file); if (file == asset) { print $1; exit } }' "$SANDBOX/SHA256SUMS")"
[ "$match_arm" = "deadbeef" ]
[ "$match_x64" = "cafebabe" ]
[ -z "$match_missing" ]
echo "    ok: install.sh syntax + exact/binary-mode/missing SHA256SUMS matching verified"

echo "==> [4/6] Homebrew formula & cask template rendering + ruby syntax check"
for tmpl in formula cask; do
    out="$SANDBOX/${tmpl}.rb"
    sed \
        -e "s|GLASSY_VERSION|${VERSION}|g" \
        -e "s|GLASSY_SHA_ARM64_MACOS|$(printf '%064x' 1)|g" \
        -e "s|GLASSY_SHA_X86_64_MACOS|$(printf '%064x' 2)|g" \
        -e "s|GLASSY_SHA_ARM64_DMG|$(printf '%064x' 3)|g" \
        -e "s|GLASSY_SHA_X86_64_DMG|$(printf '%064x' 4)|g" \
        -e "s|GLASSY_SHA_X86_64_LINUX|$(printf '%064x' 5)|g" \
        -e "s|GLASSY_SHA_AARCH64_LINUX|$(printf '%064x' 6)|g" \
        "packaging/homebrew/tap/${tmpl}.rb.tmpl" > "$out"
    ! grep -q 'GLASSY_' "$out"
    ruby -c "$out" >/dev/null
done
echo "    ok: formula.rb and cask.rb render cleanly with valid Ruby syntax"

echo "==> [5/6] Release binary build (--locked -j2) + headless CLI + staged Makefile install"
cargo build --release --locked -j2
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
echo "==> All headless macOS reliability and unsigned release-path checks passed."
