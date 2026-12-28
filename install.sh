#!/usr/bin/env sh
# Continuum One-Command Installer (Linux / macOS)
# Local clone:    ./install.sh
# Remote install: curl -fsSL https://raw.githubusercontent.com/srain0626/continuum/main/install.sh | sh
set -eu

REPO="srain0626/continuum"
REBUILD=0
FROM_SOURCE=0
VERSION="latest"
TMP_DIR=""

cleanup() {
    if [ -n "$TMP_DIR" ] && [ -d "$TMP_DIR" ]; then
        rm -rf "$TMP_DIR"
    fi
}
trap cleanup EXIT INT TERM

while [ "$#" -gt 0 ]; do
    case "$1" in
        --rebuild) REBUILD=1; shift ;;
        --from-source) FROM_SOURCE=1; shift ;;
        --version) VERSION="${2:-latest}"; shift 2 ;;
        *) break ;;
    esac
done

detect_triple() {
    os="$(uname -s)"
    arch="$(uname -m)"
    case "$os/$arch" in
        Linux/x86_64|Linux/amd64) echo "x86_64-unknown-linux-gnu" ;;
        Linux/aarch64|Linux/arm64) echo "aarch64-unknown-linux-gnu" ;;
        Darwin/x86_64) echo "x86_64-apple-darwin" ;;
        Darwin/arm64) echo "aarch64-apple-darwin" ;;
        *) echo "" ;;
    esac
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$1" | awk '{print $1}'
    else
        echo ""
    fi
}

SCRIPT_DIR=""
if [ -f "./Cargo.toml" ] && grep -q '^name = "continuum"' "./Cargo.toml" 2>/dev/null; then
    SCRIPT_DIR="$(pwd)"
elif [ -n "${0:-}" ] && [ -f "$0" ]; then
    d="$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)"
    if [ -f "$d/Cargo.toml" ] && grep -q '^name = "continuum"' "$d/Cargo.toml" 2>/dev/null; then
        SCRIPT_DIR="$d"
    fi
fi

EXE=""
if [ -n "$SCRIPT_DIR" ]; then
    REL_EXE="$SCRIPT_DIR/target/release/continuum"
    if [ "$REBUILD" -eq 0 ] && [ "$FROM_SOURCE" -eq 0 ] && [ -x "$REL_EXE" ]; then
        EXE="$REL_EXE"
    else
        echo "[continuum install] Building pure-Rust binary from local source..."
        cargo build --release --manifest-path "$SCRIPT_DIR/Cargo.toml"
        EXE="$REL_EXE"
    fi
else
    TMP_DIR="$(mktemp -d)"
    TRIPLE="$(detect_triple)"
    if [ "$FROM_SOURCE" -eq 0 ] && [ -n "$TRIPLE" ] && command -v curl >/dev/null 2>&1; then
        API_URL="https://api.github.com/repos/$REPO/releases/latest"
        if [ "$VERSION" != "latest" ]; then
            API_URL="https://api.github.com/repos/$REPO/releases/tags/$VERSION"
        fi
        echo "[continuum install] Checking GitHub Release ($VERSION) for $TRIPLE..."
        TAG="$(curl -fsSL "$API_URL" 2>/dev/null | sed -n 's/.*"tag_name"[[:space:]]*:[[:space:]]*"\([^"]*\)".*/\1/p' | head -n1 || true)"
        if [ -n "$TAG" ]; then
            ASSET="continuum-${TAG}-${TRIPLE}"
            BASE_URL="https://github.com/$REPO/releases/download/$TAG"
            if curl -fsSL "$BASE_URL/$ASSET" -o "$TMP_DIR/$ASSET" 2>/dev/null && \
               curl -fsSL "$BASE_URL/SHA256SUMS" -o "$TMP_DIR/SHA256SUMS" 2>/dev/null; then
                EXPECTED="$(awk -v a="$ASSET" '{sub(/^\*/, "", $2); if ($2 == a) print tolower($1)}' "$TMP_DIR/SHA256SUMS")"
                ACTUAL="$(sha256_file "$TMP_DIR/$ASSET" | tr '[:upper:]' '[:lower:]')"
                if [ -n "$EXPECTED" ] && [ -n "$ACTUAL" ] && [ "$EXPECTED" = "$ACTUAL" ]; then
                    chmod +x "$TMP_DIR/$ASSET"
                    EXE="$TMP_DIR/$ASSET"
                    echo "[continuum install] SHA-256 verified ($ACTUAL)"
                else
                    echo "[continuum install] SHA-256 check failed; aborting binary download." >&2
                    exit 1
                fi
            fi
        fi
    fi

    if [ -z "$EXE" ]; then
        echo "[continuum install] Falling back to source build..."
        git clone --depth 1 "https://github.com/$REPO.git" "$TMP_DIR/src"
        cargo build --release --manifest-path "$TMP_DIR/src/Cargo.toml"
        EXE="$TMP_DIR/src/target/release/continuum"
    fi
fi

"$EXE" install --yes "$@"
