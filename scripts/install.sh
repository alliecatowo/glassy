#!/usr/bin/env bash
#
# glassy installer — downloads the latest pre-built binary from GitHub Releases,
# verifies its SHA-256 checksum, and installs it to ~/.local/bin (or
# /usr/local/bin as a fallback when ~/.local/bin is not writable / on PATH).
#
# Usage (the canonical one-liner):
#   curl -fsSL https://raw.githubusercontent.com/alliecatowo/glassy/main/scripts/install.sh | bash
#
# Environment overrides:
#   INSTALL_DIR   — absolute path for the binary (default: auto-detect)
#   GLASSY_TAG    — specific release tag, e.g. v0.2.0 (default: latest)
#   GLASSY_DOWNLOAD_BASE_URL — override release download directory URL (e.g. mirror or local file:// fixture)
#   NO_MODIFY_PATH=1 — skip the PATH export hint
#   GLASSY_INSECURE=1 — allow installing when the SHA-256 cannot be verified
#                       (missing SHA256SUMS / entry / hashing tool). Not recommended.
#
set -euo pipefail

REPO="alliecatowo/glassy"
BINARY_NAME="glassy"

# ---------------------------------------------------------------------------
# helpers
# ---------------------------------------------------------------------------
info()  { printf '\033[1;34m==>\033[0m %s\n' "$*"; }
ok()    { printf '\033[1;32m  ok\033[0m %s\n' "$*"; }
die()   { printf '\033[1;31merror:\033[0m %b\n' "$*" >&2; exit 1; }
# Unverifiable download: fatal unless the user explicitly opts out.
unverified() {
    if [ "${GLASSY_INSECURE:-}" = "1" ]; then
        printf '\033[1;33mwarn:\033[0m %s; continuing because GLASSY_INSECURE=1\n' "$1" >&2
    else
        die "$1.\nRefusing to install an unverified binary (set GLASSY_INSECURE=1 to override)."
    fi
}

need() {
    command -v "$1" >/dev/null 2>&1 || die "required tool not found: $1 — please install it and retry"
}

# ---------------------------------------------------------------------------
# OS / arch detection
# ---------------------------------------------------------------------------
detect_target() {
    local os arch
    os="$(uname -s)"
    arch="$(uname -m)"

    case "$os" in
        Linux)
            case "$arch" in
                x86_64)  echo "x86_64-linux" ;;
                aarch64|arm64) echo "aarch64-linux" ;;
                *) die "unsupported architecture: $arch (only x86_64 and aarch64 are supported on Linux)" ;;
            esac
            ;;
        Darwin)
            case "$arch" in
                x86_64)  echo "x86_64-macos" ;;
                arm64)   echo "aarch64-macos" ;;
                *) die "unsupported architecture: $arch" ;;
            esac
            ;;
        *) die "unsupported OS: $os (Windows users: see README for the MSI installer)" ;;
    esac
}

# ---------------------------------------------------------------------------
# checksum verification
# ---------------------------------------------------------------------------
verify_sha256() {
    local file="$1" expected="$2"
    local actual
    expected="$(printf '%s' "$expected" | tr '[:upper:]' '[:lower:]')"
    if command -v sha256sum >/dev/null 2>&1; then
        actual="$(sha256sum "$file" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
    elif command -v shasum >/dev/null 2>&1; then
        actual="$(shasum -a 256 "$file" | awk '{print $1}' | tr '[:upper:]' '[:lower:]')"
    else
        unverified "sha256sum / shasum not found, cannot verify the download"
        return 0
    fi
    [ "$actual" = "$expected" ] || die "checksum mismatch!\n  expected: $expected\n  got:      $actual\nAbort."
}

# ---------------------------------------------------------------------------
# resolve install dir
# ---------------------------------------------------------------------------
resolve_install_dir() {
    if [ -n "${INSTALL_DIR:-}" ]; then
        echo "$INSTALL_DIR"
        return
    fi

    local user_local="$HOME/.local/bin"
    mkdir -p "$user_local" 2>/dev/null || true

    # Prefer ~/.local/bin if it's writable and (already or soon) on PATH.
    if [ -w "$user_local" ]; then
        echo "$user_local"
    elif [ -w "/usr/local/bin" ]; then
        echo "/usr/local/bin"
    else
        # Fall back to ~/.local/bin anyway; user may need to sudo separately.
        echo "$user_local"
    fi
}

# ---------------------------------------------------------------------------
# main
# ---------------------------------------------------------------------------
main() {
    need curl
    need mktemp

    local target
    target="$(detect_target)"
    info "Detected target: $target"

    # Resolve the release tag.
    local tag="${GLASSY_TAG:-}"
    if [ -z "$tag" ]; then
        info "Fetching latest release tag from GitHub…"
        # Follow the /releases/latest redirect (…/releases/tag/<tag>) instead of the
        # rate-limited JSON API.
        tag="$(curl -fsSL -o /dev/null -w '%{url_effective}' "https://github.com/$REPO/releases/latest" \
            | sed -n 's#.*/releases/tag/\([^/?]*\)$#\1#p')"
        [ -n "$tag" ] || die "could not determine latest release tag — set GLASSY_TAG manually"
    fi
    info "Installing glassy $tag"

    local base_url="${GLASSY_DOWNLOAD_BASE_URL:-https://github.com/$REPO/releases/download/$tag}"
    base_url="${base_url%/}"
    local asset="${BINARY_NAME}-${target}"
    local sums_url="${base_url}/SHA256SUMS"
    local bin_url="${base_url}/${asset}"

    # Download to a temp dir.
    # Global (not local): the EXIT trap runs after this function has returned.
    tmpdir="$(mktemp -d)"
    trap 'rm -rf "${tmpdir:-}"' EXIT

    info "Downloading binary: $bin_url"
    curl -fSL --progress-bar -o "$tmpdir/$asset" "$bin_url" \
        || die "download of $asset failed. Release $tag may not exist or may not ship a $target build.\nCheck: https://github.com/$REPO/releases"

    # Verify the checksum. A missing SHA256SUMS or entry is fatal (fail closed).
    info "Downloading SHA256SUMS…"
    if curl -fsSL -o "$tmpdir/SHA256SUMS" "$sums_url" 2>/dev/null; then
        local expected
        # Match the exact asset filename (tolerate binary-mode '*' prefix in GNU
        # sha256sum output and CRLF line endings) without failing under
        # `set -euo pipefail` when absent.
        expected="$(awk -v asset="$asset" '{
            sub(/\r$/, "");
            file = $2;
            sub(/^\*/, "", file);
            if (file == asset) { print $1; exit }
        }' "$tmpdir/SHA256SUMS")"
        if [ -n "$expected" ]; then
            info "Verifying checksum…"
            verify_sha256 "$tmpdir/$asset" "$expected"
            ok "checksum verified"
        else
            unverified "$asset not found in SHA256SUMS"
        fi
    else
        unverified "SHA256SUMS not available for release $tag"
    fi

    # Install.
    local install_dir
    install_dir="$(resolve_install_dir)"
    mkdir -p "$install_dir"
    chmod 755 "$tmpdir/$asset"
    # Atomic replace: copy beside the target, then rename over it. A plain `cp`
    # onto a running binary fails with "Text file busy"; rename does not.
    install -m 755 "$tmpdir/$asset" "$install_dir/$BINARY_NAME.new.$$"
    mv -f "$install_dir/$BINARY_NAME.new.$$" "$install_dir/$BINARY_NAME"
    ok "installed to $install_dir/$BINARY_NAME"

    # PATH hint.
    if [ -z "${NO_MODIFY_PATH:-}" ]; then
        if ! printf '%s' ":${PATH}:" | grep -Fq ":${install_dir}:"; then
            printf '\n\033[1;33mnote:\033[0m %s is not on your PATH.\n' "$install_dir"
            printf '      Add it with:\n\n'
            printf '        export PATH="%s:$PATH"\n\n' "$install_dir"
            printf '      Then add that line to ~/.bashrc or ~/.zshrc to make it permanent.\n\n'
        fi
    fi

    info "Done! Run: glassy"
}

main "$@"
