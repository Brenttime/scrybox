#!/usr/bin/env bash
# Run the full Rust workspace test suite in Docker (Dockerfile.rust, target
# rust-test). The scanner identity tests need the real cardscan indexes, so
# the data directory is required; a run without it fails, it never skips.
#
#   scripts/rust-test.sh --cardscan-data <dir> [extra docker buildx args...]
#
# <dir> is a cardscan data directory (SCRYBOX_CARDSCAN_DATA in production).
# Only the four index files the tests read are sent to the builder.
set -euo pipefail

usage() { echo "usage: $0 --cardscan-data <dir> [docker buildx build args...]" >&2; exit 2; }

data=""
while [ $# -gt 0 ]; do
  case "$1" in
    --cardscan-data) [ $# -ge 2 ] || usage; data="$2"; shift 2 ;;
    -h|--help) usage ;;
    *) break ;;
  esac
done
[ -n "$data" ] || usage
[ -d "$data" ] || { echo "rust-test: not a directory: $data" >&2; exit 2; }

files=(oracle_titles.json oracle_index.meta.json printing_index.json printing_index.meta.json)
stage="$(mktemp -d "${TMPDIR:-/tmp}/scrybox-cardscan-data.XXXXXX")"
trap 'rm -rf "$stage"' EXIT
for f in "${files[@]}"; do
  [ -s "$data/$f" ] || { echo "rust-test: missing $data/$f" >&2; exit 2; }
  cp "$data/$f" "$stage/$f"
done
echo "rust-test: cardscan indexes (sha256):"
(cd "$stage" && sha256sum "${files[@]}")

root="$(cd "$(dirname "$0")/.." && pwd)"
# --no-cache-filter: a deliberate run executes the tests, never a cached pass.
docker buildx build --progress=plain \
  -f "$root/Dockerfile.rust" --target rust-test \
  --build-context cardscan-data="$stage" \
  --no-cache-filter rust-test \
  "$@" "$root"
echo "rust-test: PASS (cargo test exited 0)"
