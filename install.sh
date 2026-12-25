#!/bin/sh
# install.sh - portable installer for yt-dlp-rs release binaries.
#
# Quick start (Linux/macOS, AMD64/ARM64; piped into sh, bash or zsh):
#
#   curl -fsSL https://hakergeniusz.github.io/yt-dlp-rs/install.sh | sh
#
# Options work when piped too (use `sh -s --` so `sh` does not eat them):
#
#   curl -fsSL https://hakergeniusz.github.io/yt-dlp-rs/install.sh \
#     | sh -s -- --prefix "$HOME/bin" --name yt-dlp-rs
#
# Safer alternative: download, read, then run.
#
#   curl -fsSLO https://hakergeniusz.github.io/yt-dlp-rs/install.sh
#   sh ./install.sh
#
# Strict POSIX sh, reads nothing from stdin (so `curl | sh` cannot consume the
# script), verifies the published SHA-256 sidecar before installing, and writes
# only into the chosen prefix and a temporary directory cleaned up on exit.
# By default it installs as `yt-dlp` so callers like RustTube find it on PATH;
# pass --name yt-dlp-rs to keep an existing Python yt-dlp untouched.

set -eu

REPO='hakergeniusz/yt-dlp-rs'
PREFIX="${HOME:-$PWD}/.local/bin"
NAME='yt-dlp'
TAG=''
API_URL="${YTDLPRS_API_URL:-}"
RELEASE_BASE="${YTDLPRS_RELEASE_BASE:-https://github.com/${REPO}/releases/download}"

die() { printf 'install.sh: error: %s\n' "$*" >&2; exit 1; }
info() { printf '[*] %s\n' "$*"; }
ok() { printf '[+] %s\n' "$*"; }
warn() { printf '[!] %s\n' "$*" >&2; }

usage() {
    cat <<EOF
Usage: install.sh [OPTIONS]

Install the yt-dlp-rs release binary for this OS and CPU.

Options:
  --prefix DIR    Install directory (default: \$HOME/.local/bin)
  --name NAME     Executable name (default: yt-dlp; try yt-dlp-rs to avoid
                  replacing an existing Python yt-dlp)
  --version TAG   Pin a release tag, e.g. v0.6.3 (default: latest release)
  -h, --help      Show this help

Environment (for mirrors and offline testing):
  YTDLPRS_API_URL      Override the GitHub release API URL
  YTDLPRS_RELEASE_BASE Override the release download base URL

Supported targets: Linux and macOS, AMD64 (x86_64) and ARM64 (aarch64).
EOF
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --prefix)
            [ "$#" -ge 2 ] || die '--prefix requires a directory'
            PREFIX=$2; shift 2 ;;
        --prefix=*)
            PREFIX=${1#*=}; shift ;;
        --name)
            [ "$#" -ge 2 ] || die '--name requires a name'
            NAME=$2; shift 2 ;;
        --name=*)
            NAME=${1#*=}; shift ;;
        --version)
            [ "$#" -ge 2 ] || die '--version requires a tag'
            TAG=$2; shift 2 ;;
        --version=*)
            TAG=${1#*=}; shift ;;
        -h|--help)
            usage; exit 0 ;;
        *)
            die "unknown option: $1 (try --help)" ;;
    esac
done

case "$NAME" in
    ''|*/*) die "invalid --name: $NAME" ;;
esac
[ -n "$PREFIX" ] && [ "$PREFIX" != '/' ] || die "refusing to install into '$PREFIX'"

case "$(uname -s)" in
    Linux)  OS='unknown-linux-gnu' ;;
    Darwin) OS='apple-darwin' ;;
    *)      die "unsupported OS '$(uname -s)': Linux and macOS only" ;;
esac
case "$(uname -m)" in
    x86_64|amd64)   ARCH='x86_64' ;;
    arm64|aarch64)  ARCH='aarch64' ;;
    *)              die "unsupported architecture '$(uname -m)': AMD64 and ARM64 only" ;;
esac
TARGET="${ARCH}-${OS}"

command -v curl >/dev/null 2>&1 || die 'curl is required'
if command -v tar >/dev/null 2>&1; then :; else die 'tar is required'; fi

sha256_of() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        die 'neither sha256sum nor shasum is available to verify the download'
    fi
}

if [ -z "$TAG" ]; then
    if [ -n "$API_URL" ]; then
        api="$API_URL"
    else
        api="https://api.github.com/repos/${REPO}/releases/latest"
    fi
    info "Querying latest release for ${TARGET} ..."
    tmp_json=$(mktemp "${TMPDIR:-/tmp}/ytdlprs-json.XXXXXX")
    trap 'rm -f "$tmp_json"' EXIT INT TERM
    curl -fsSL --retry 3 --retry-delay 1 "$api" -o "$tmp_json" \
        || die "could not query release API: $api"
    TAG=$(sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' "$tmp_json" | head -n 1)
    [ -n "$TAG" ] || die "no tag_name in response from $api"
    rm -f "$tmp_json"
    trap - EXIT INT TERM
fi

ASSET="yt-dlp-rs-${TAG}-${TARGET}.tar.gz"
BASE="${RELEASE_BASE%/}"
URL="${BASE}/${TAG}/${ASSET}"
SHA_URL="${URL}.sha256"

work=$(mktemp -d "${TMPDIR:-/tmp}/ytdlprs-install.XXXXXX")
trap 'rm -rf "$work"' EXIT INT TERM

info "Release : $TAG ($TARGET)"
info "Fetching: $URL"
curl -fsSL --retry 3 --retry-delay 1 "$URL" -o "$work/$ASSET" \
    || die "no release asset for ${TARGET} at ${URL}"

if curl -fsSL --retry 3 --retry-delay 1 "$SHA_URL" -o "$work/$ASSET.sha256"; then
    expected=$(awk 'NR==1 {print $1}' "$work/$ASSET.sha256")
    [ -n "$expected" ] || die "empty SHA-256 sidecar: $SHA_URL"
    actual=$(sha256_of "$work/$ASSET")
    [ "$actual" = "$expected" ] || die "SHA-256 mismatch: expected $expected, got $actual"
    ok "SHA-256 verified: $actual"
else
    warn "no SHA-256 sidecar at $SHA_URL; checksum for transparency: $(sha256_of "$work/$ASSET")"
fi

mkdir -p "$work/extract"
tar -xf "$work/$ASSET" -C "$work/extract" || die "could not extract $ASSET"
bin="$work/extract/yt-dlp-rs-${TARGET}"
[ -f "$bin" ] || bin="$work/extract/yt-dlp-rs"
[ -f "$bin" ] || die "binary not found inside $ASSET"

mkdir -p "$PREFIX"
dest="${PREFIX}/${NAME}"
if [ -e "$dest" ]; then
    current=$("$dest" --version 2>/dev/null || true)
    case "$current" in
        yt-dlp-rs*) ;;
        *) warn "replacing $dest (currently: ${current:-unknown}); pass --name yt-dlp-rs to keep it" ;;
    esac
fi
cp "$bin" "$dest"
chmod 0755 "$dest"
installed_ver=$("$dest" --version 2>/dev/null || true)
ok "Installed $dest (${installed_ver:-unknown})"

case ":${PATH:-}:" in
    *":$PREFIX:"*) ;;
    *) info "Note: $PREFIX is not in PATH; add it if '$NAME' is not found" ;;
esac
