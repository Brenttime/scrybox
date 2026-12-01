#!/usr/bin/env bash
# Full standards gate: custom SB rules + clippy, both ratcheted against
# server/lint-baseline.json. Usage: scripts/rust-lint.sh [--update-baseline]
# Clippy needs OpenCV/libclang, so it runs in Docker (DOCKER_HOST=ssh://brain works).
set -euo pipefail
cd "$(dirname "$0")/.."
out="$(mktemp -d)"
docker build -q -f Dockerfile.rust --target opencv -t scrybox-opencv . >/dev/null
docker build -q -f server/docker/Dockerfile.lint --output "type=local,dest=$out" . >/dev/null
tail -1 "$out/clippy.stderr"
grep -q 'clippy exit 0' "$out/clippy.stderr" || { cat "$out/clippy.stderr" | tail -40; exit 1; }
python3 scripts/rust_lint.py --clippy-json "$out/clippy.json" "$@"
