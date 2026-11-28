#!/usr/bin/env bash
set -euo pipefail

cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.."

status=0
while IFS= read -r -d '' file; do
  [[ -e "$file" ]] || continue
  case "$file" in
    deploy/compare-cloudflare/*|deploy/gcp-lab/*|deploy/linode-quadra/*|deploy/linode-small-mesh/*|deploy/low-latency/*|deploy/multicloud-qualification/*) ;;
    deploy/README.md|deploy/needletail-operations-entrypoint.service|deploy/needletail-operations.tmpfiles|deploy/operations-entrypoint.env.example) ;;
    src/*.rs|crates/*/src/*.rs|mission-control/src/*.rs|mission-control/src/style.css) ;;
    player/src/*.rs|player/src/index.html|player/src/player.css|player/src/manifest.webmanifest) ;;
    marketing-site/public/_headers|marketing-site/public/*.html|marketing-site/public/*.css|marketing-site/public/*.png) ;;
    crates/*/src/*|deploy/*|src/*|mission-control/src/*|player/src/*|marketing-site/public/*)
      printf 'Unexpected file in a production source path: %s\n' "$file" >&2
      status=1
      ;;
  esac
done < <(git ls-files -z --cached --others --exclude-standard -- \
  src crates deploy mission-control/src player/src marketing-site/public)

if rg -ni '^\s*main\s*=' marketing-site/wrangler.toml; then
  printf '%s\n' 'Marketing hosting must use static assets.' >&2
  status=1
fi

if rg -niU --pcre2 '<script\b(?!\s+src="(?:/needletail_mission_control\.js|/hls\.min\.js|/player\.js\?v=[\w.-]+)"(?:\s+(?:defer|type="module"))*\s*>)[^>]*>' \
    mission-control/index.html mission-control/fallback-index.html player/src/index.html; then
  printf '%s\n' 'Browser entry points may load generated WebAssembly bindings and the pinned HLS.js fallback.' >&2
  status=1
fi
if rg -ni '<script\b' marketing-site/public --glob '*.html'; then
  printf '%s\n' 'Marketing pages must use static assets.' >&2
  status=1
fi

exit "$status"
