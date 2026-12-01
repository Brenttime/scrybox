#!/usr/bin/env bash
# Scrybox browser E2E: boot a THROWAWAY Scrybox container from an image built
# from this checkout, seed it, run the Playwright suite in e2e/, tear it down.
#
#   scripts/e2e.sh                                    # build image locally, run all projects
#   SCRYBOX_E2E_IMAGE=scrybox-rust:x scripts/e2e.sh   # reuse an existing image
#   scripts/e2e.sh --remote-build user@host           # build on a bigger box, load here
#   scripts/e2e.sh -- --project=desktop --grep decks  # extra args -> playwright test
#   KEEP=1 scripts/e2e.sh                             # keep the instance + run dir afterwards
#
# Isolation (docs/E2E.md): the container joins a per-run `--internal` Docker
# network (no egress, no published host port), gets a fresh per-run volume for
# /app/database and loads the committed 192-card bulk fixture as its local
# Scryfall data. Every resource carries the label scrybox.e2e.run=<run id>, and
# only resources this invocation created are removed. The production container
# `bindarr`, its volume and the host ports 3001-3002/3443/13443 are never used.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/.." && pwd)"
REMOTE=""
PW_ARGS=()
while [ $# -gt 0 ]; do
  case "$1" in
    --remote-build) REMOTE="${2:?--remote-build needs user@host}"; shift 2 ;;
    --) shift; PW_ARGS=("$@"); break ;;
    *) PW_ARGS+=("$1"); shift ;;
  esac
done

RUN_ID="e2e-$(date +%s)-$(od -An -N4 -tx4 /dev/urandom | tr -d ' \n')"
NAME="scrybox-$RUN_ID"
NET="$NAME-net"
VOL="$NAME-db"
LABEL="scrybox.e2e.run=$RUN_ID"
case "$NAME" in *bindarr*) echo "refusing: generated name contains 'bindarr'" >&2; exit 2 ;; esac

# Private run dir: fixture copy, run manifest, session token. The trap goes in
# first so every later failure path cleans up whatever exists so far.
TMP="$(mktemp -d "${TMPDIR:-/tmp}/scrybox-e2e.XXXXXX")"
MADE_CONTAINER=""; MADE_NET=""; MADE_VOL=""; REMOTE_DIR=""; BASE_URL=""
SSH=(ssh -F /dev/null "$REMOTE")

q() { printf '%q' "$1"; }  # shell-quote a path for copy-paste output

cleanup() {
  local rc=$? failed=0
  # The remote staging dir is never part of a kept instance.
  if [ -n "$REMOTE_DIR" ]; then "${SSH[@]}" "rm -rf $(q "$REMOTE_DIR")" || { echo "cleanup: could not remove $REMOTE:$REMOTE_DIR" >&2; failed=1; }; fi
  if [ "${KEEP:-0}" = 1 ] && [ -n "$MADE_CONTAINER" ]; then
    echo "KEEP=1: instance $NAME at $BASE_URL"
    echo "  rerun:   cd e2e && SCRYBOX_E2E_RUN_DIR=$(q "$TMP") npx playwright test"
    echo "  cleanup: docker rm -f $NAME; docker network rm $NET; docker volume rm $VOL; rm -rf $(q "$TMP")"
    [ $failed -eq 0 ] || exit 1
    return
  fi
  if [ $rc -ne 0 ] && [ -n "$MADE_CONTAINER" ]; then
    echo "==> container log tail ($NAME)"; docker logs --tail 60 "$NAME" 2>&1 || true
  fi
  if [ -n "$MADE_CONTAINER" ]; then docker rm -f "$NAME" >/dev/null || { echo "cleanup: could not remove container $NAME" >&2; failed=1; }; fi
  if [ -n "$MADE_NET" ]; then docker network rm "$NET" >/dev/null || { echo "cleanup: could not remove network $NET" >&2; failed=1; }; fi
  if [ -n "$MADE_VOL" ]; then docker volume rm "$VOL" >/dev/null || { echo "cleanup: could not remove volume $VOL" >&2; failed=1; }; fi
  rm -rf "$TMP"
  if [ $failed -ne 0 ] && [ $rc -eq 0 ]; then exit 1; fi
}
trap cleanup EXIT

SHA="$(git -C "$ROOT" rev-parse --short=7 HEAD 2>/dev/null || echo local)"
IMAGE="${SCRYBOX_E2E_IMAGE:-scrybox-rust:e2e-$SHA}"
if [ -z "${SCRYBOX_E2E_IMAGE:-}" ]; then
  if [ -n "$REMOTE" ]; then
    echo "==> building $IMAGE on $REMOTE"
    REMOTE_DIR="$("${SSH[@]}" 'mktemp -d "${TMPDIR:-/tmp}/scrybox-e2e-build.XXXXXX"')"
    git -C "$ROOT" archive HEAD | "${SSH[@]}" "tar x -C '$REMOTE_DIR'"
    "${SSH[@]}" "cd '$REMOTE_DIR' && docker build -q -f Dockerfile.rust -t '$IMAGE' ." >/dev/null
    # Separate command: build -q prints the image id and must not share the save pipe.
    "${SSH[@]}" "docker save '$IMAGE' | gzip -1" | gunzip | docker load
  else
    echo "==> building $IMAGE locally (slow on small hosts; see --remote-build)"
    docker build -q -f "$ROOT/Dockerfile.rust" -t "$IMAGE" "$ROOT" >/dev/null
  fi
fi

mkdir -p "$TMP/lsf"
cp "$ROOT/server/crates/scrybox-server/tests/fixtures/lsf/default-cards.jsonl.gz" "$TMP/lsf/"
chmod -R a+rwX "$TMP/lsf"

# Fail rather than adopt anything that already exists under these names
# (`docker volume create` would silently reuse an existing volume). Each
# create is its own statement so `set -e` stops on failure, and ownership is
# recorded only after it succeeded.
for kind in network volume container; do
  n="$NET"; [ $kind = volume ] && n="$VOL"; [ $kind = container ] && n="$NAME"
  if docker $kind inspect "$n" >/dev/null 2>&1; then echo "$kind $n already exists" >&2; exit 1; fi
done
# `create` can succeed on a name that already exists (volumes) or that
# appeared since the check; only claim (and later delete) a resource after
# reading back this run's label on it.
owned() { [ "$(docker "$1" inspect -f "{{index .Labels \"scrybox.e2e.run\"}}" "$2")" = "$RUN_ID" ]; }
docker network create --internal --label "$LABEL" "$NET" >/dev/null
owned network "$NET" || { echo "network $NET is not this run's" >&2; exit 1; }
MADE_NET=1
docker volume create --label "$LABEL" "$VOL" >/dev/null
owned volume "$VOL" || { echo "volume $VOL is not this run's" >&2; exit 1; }
MADE_VOL=1
echo "==> starting $NAME from $IMAGE"
docker create --pull never --name "$NAME" --label "$LABEL" --network "$NET" \
  --mount "type=volume,source=$VOL,target=/app/database" \
  -v "$TMP/lsf:/e2e-lsf" \
  -e SCRYBOX_LSF_DATA_DIR=/e2e-lsf \
  -e SCRYBOX_LSF_FETCH=off \
  -e RUST_JOBS= \
  "$IMAGE" >/dev/null
MADE_CONTAINER=1
docker start "$NAME" >/dev/null

IP="$(docker inspect -f "{{(index .NetworkSettings.Networks \"$NET\").IPAddress}}" "$NAME")"
BASE_URL="http://$IP:3001"
printf '{"runId":"%s","container":"%s","network":"%s","volume":"%s","base":"%s"}\n' \
  "$RUN_ID" "$NAME" "$NET" "$VOL" "$BASE_URL" > "$TMP/run.json"

echo "==> waiting for $BASE_URL (health + a non-empty fixture search)"
deadline=$((SECONDS + 120))
until curl -sf --max-time 3 "$BASE_URL/api/health" >/dev/null 2>&1 \
   && curl -sf --max-time 3 "$BASE_URL/scryfall-portal/api/search?q=lightning" 2>/dev/null | grep -Eq '"total_cards": ?[1-9]'; do
  if [ $SECONDS -ge $deadline ]; then echo "server not ready after 120 s" >&2; exit 1; fi
  sleep 1
done

cd "$ROOT/e2e"
[ -d node_modules ] || npm ci --no-audit --no-fund
npm run -s test:guard          # offline checks of the target guard itself
export SCRYBOX_E2E_RUN_DIR="$TMP"
node seed.mjs
npx playwright test "${PW_ARGS[@]}"
