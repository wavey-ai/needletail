#!/bin/sh
set -eu

ROOT=$(CDPATH= cd -- "$(dirname -- "$0")/.." && pwd)
DIST=${1:-"${ROOT}/dist"}
CARGO=${CARGO:-cargo}
TRUNK=${TRUNK:-trunk}
WASM_BINDGEN=${WASM_BINDGEN:-wasm-bindgen}

if command -v "${TRUNK}" >/dev/null 2>&1; then
  cd "${ROOT}"
  env -u NO_COLOR TRUNK_COLOR=never "${TRUNK}" build \
    --release --dist "${DIST}"
  cp "${DIST}/style.css" "${DIST}/needletail-mission-control.css"
  cp "${DIST}/needletail-mission-control.js" "${DIST}/needletail_mission_control.js"
  cp "${DIST}/needletail-mission-control_bg.wasm" "${DIST}/needletail_mission_control_bg.wasm"
  exit 0
fi

command -v "${WASM_BINDGEN}" >/dev/null 2>&1 || {
  printf '%s\n' 'Needletail Operations asset build requires trunk or wasm-bindgen.' >&2
  exit 1
}

"${CARGO}" build --locked --release --target wasm32-unknown-unknown \
  --manifest-path "${ROOT}/Cargo.toml"

TARGET_DIR=${CARGO_TARGET_DIR:-"${ROOT}/target"}
WASM="${TARGET_DIR}/wasm32-unknown-unknown/release/needletail-mission-control.wasm"

rm -rf "${DIST}"
mkdir -p "${DIST}"
"${WASM_BINDGEN}" "${WASM}" --target web --out-dir "${DIST}" \
  --out-name needletail_mission_control
printf '\nawait __wbg_init();\n' >> "${DIST}/needletail_mission_control.js"
cp "${ROOT}/src/style.css" "${DIST}/needletail-mission-control.css"
cp "${ROOT}/assets/world-map.png" "${DIST}/world-map.png"
cp "${ROOT}/assets/needletail-mark-128.png" "${DIST}/needletail-mark-128.png"
cp "${ROOT}/assets/needletail-mark-256.png" "${DIST}/needletail-mark-256.png"
cp "${ROOT}/assets/hls.min.js" "${DIST}/hls.min.js"
cp "${ROOT}/assets/observer-player.js" "${DIST}/observer-player.js"
cp "${ROOT}/fallback-index.html" "${DIST}/index.html"
