#!/usr/bin/env bash
# Scrybox browser E2E: boot a THROWAWAY Scrybox container from an image built
# from this checkout, seed it, run the Playwright suite in e2e/, tear it down.
#
#   scripts/e2e.sh                       # build image locally, run all projects
#   SCRYBOX_E2E_IMAGE=scrybox-rust:x scripts/e2e.sh   # reuse an existing image
#   scripts/e2e.sh --remote-build user@host           # build on a bigger box, load here
#   scripts/e2e.sh -- --project=desktop --grep decks  # extra args -> playwright test
#
# Isolation (see docs/E2E.md): the container joins a per-run `--internal`
# Docker network (no egress, so no Scryfall/network calls can leak out and no
# host port is published), gets a fresh per-run named volume for
# /app/database, and loads the committed 192-card bulk fixture
# (server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz) as
# its local Scryfall data. The production container `bindarr`, its volume and
# ports 3001-3002/3443/13443 on the host are never touched.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
RUN_ID="e2e-$(date +%s)-$$"
NAME="scrybox-$RUN_ID"
NET="scrybox-$RUN_ID-net"
VOL="scrybox-$RUN_ID-db"
REMOTE=""
PW_ARGS=()

while [ $# -gt 0 ]; do
  case "$1" in
    --remote-build) REMOTE="$2"; shift 2 ;;
    --) shift; PW_ARGS=("$@"); break ;;
    *) PW_ARGS+=("$1"); shift ;;
  esac
done

case "$NAME$VOL" in
  *bindarr*) echo "refusing: generated names must never collide with production 'bindarr'" >&2; exit 2 ;;
esac

SHA="$(git -C "$ROOT" rev-parse --short=7 HEAD 2>/dev/null || echo local)"
IMAGE="${SCRYBOX_E2E_IMAGE:-scrybox-rust:e2e-$SHA}"

if [ -z "${SCRYBOX_E2E_IMAGE:-}" ]; then
  if [ -n "$REMOTE" ]; then
    echo "==> building $IMAGE on $REMOTE"
    SSH=(ssh -F /dev/null "$REMOTE")
    git -C "$ROOT" archive HEAD | "${SSH[@]}" "rm -rf ~/scrybox-ci/e2e-build && mkdir -p ~/scrybox-ci/e2e-build && tar x -C ~/scrybox-ci/e2e-build"
    "${SSH[@]}" "cd ~/scrybox-ci/e2e-build && docker build -q -f Dockerfile.rust -t $IMAGE ." >/dev/null
    # Separate command: build -q prints the image id and must not share the save pipe.
    "${SSH[@]}" "docker save $IMAGE | gzip -1" | gunzip | docker load
  else
    echo "==> building $IMAGE locally (slow on small hosts; see --remote-build)"
    docker build -q -f "$ROOT/Dockerfile.rust" -t "$IMAGE" "$ROOT" >/dev/null
  fi
fi

TMP="$(mktemp -d "${TMPDIR:-/tmp}/scrybox-e2e.XXXXXX")"
mkdir -p "$TMP/lsf"
cp "$ROOT/server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz" "$TMP/lsf/"
chmod -R a+rwX "$TMP/lsf"

cleanup() {
  local rc=$?
  if [ "${KEEP:-0}" = 1 ]; then
    echo "KEEP=1: left $NAME ($BASE_URL), volume $VOL, network $NET, dir $TMP"
    return
  fi
  if [ $rc -ne 0 ]; then
    echo "==> container log tail ($NAME)"; docker logs --tail 60 "$NAME" 2>&1 || true
  fi
  docker rm -f "$NAME" >/dev/null 2>&1 || true
  docker network rm "$NET" >/dev/null 2>&1 || true
  docker volume rm "$VOL" >/dev/null 2>&1 || true
  rm -rf "$TMP"
}
BASE_URL=""
trap cleanup EXIT

docker network create --internal "$NET" >/dev/null
docker volume create "$VOL" >/dev/null
echo "==> starting $NAME from $IMAGE"
docker run -d --name "$NAME" --network "$NET" \
  -v "$VOL:/app/database" \
  -v "$TMP/lsf:/e2e-lsf" \
  -e SCRYBOX_LSF_DATA_DIR=/e2e-lsf \
  -e SCRYBOX_LSF_FETCH=off \
  -e RUST_JOBS= \
  "$IMAGE" >/dev/null

IP="$(docker inspect -f "{{(index .NetworkSettings.Networks \"$NET\").IPAddress}}" "$NAME")"
BASE_URL="http://$IP:3001"
echo "==> waiting for $BASE_URL"
for i in $(seq 1 120); do
  if curl -sf "$BASE_URL/api/health" >/dev/null 2>&1 \
     && curl -sf "$BASE_URL/scryfall-portal/api/search?q=lightning" 2>/dev/null | grep -q '"total_cards"'; then
    break
  fi
  if [ "$i" = 120 ]; then echo "server not ready after 120 s" >&2; exit 1; fi
  sleep 1
done

cd "$ROOT/e2e"
[ -d node_modules ] || npm ci --no-audit --no-fund
export SCRYBOX_E2E_BASE_URL="$BASE_URL"
node seed.mjs
npx playwright test "${PW_ARGS[@]}"
