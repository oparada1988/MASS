#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
cd "$SCRIPT_DIR"

ARCH="$(uname -m)"
PLATFORM="linux-${ARCH}"
VERSION="$(python3 -c "import json; print(json.load(open('manifest.json'))['version'])")"

echo "[MASS] Building release binary for ${PLATFORM}..."
cargo build --release

mkdir -p "bin/${PLATFORM}" dist
cp "target/release/ballista-mass" "bin/${PLATFORM}/ballista-mass"
chmod +x "bin/${PLATFORM}/ballista-mass"

STAGE_DIR="$(mktemp -d)"
trap 'rm -rf "$STAGE_DIR"' EXIT
PKG_ROOT="${STAGE_DIR}/com_oparada_MusicAssistant"
mkdir -p "${PKG_ROOT}/bin/${PLATFORM}" "${PKG_ROOT}/assets"

cp manifest.json LICENSE README.md "${PKG_ROOT}/"
cp "bin/${PLATFORM}/ballista-mass" "${PKG_ROOT}/bin/${PLATFORM}/ballista-mass"
if compgen -G "assets/*.png" > /dev/null || compgen -G "assets/*.svg" > /dev/null; then
  cp assets/*.png assets/*.svg "${PKG_ROOT}/assets/" 2>/dev/null || true
fi
if [ -d "assets/icons" ]; then
  mkdir -p "${PKG_ROOT}/assets/icons"
  cp assets/icons/*.svg "${PKG_ROOT}/assets/icons/" 2>/dev/null || true
fi

OUT_ZIP="${SCRIPT_DIR}/dist/MASS-v${VERSION}-${PLATFORM}.zip"
rm -f "$OUT_ZIP"
(cd "$STAGE_DIR" && zip -qr "$OUT_ZIP" "com_oparada_MusicAssistant")

echo "[MASS] Built package: ${OUT_ZIP}"
