#!/usr/bin/env bash
# Smoke test of the worker image against a real server + Postgres (what CI runs; see docs/plans/workers.md).
#   IMAGE=localhost/corntchap-worker:ci BIN_DIR=target/debug deploy/worker/smoke.sh
# Needs: a Postgres superuser URL (TEST_DATABASE_ADMIN_URL, default postgres://corn:corn@127.0.0.1/postgres,
# pgvector installed), a built `corntchap` + `corntchap-cli` in BIN_DIR, openssl, curl, jq, and podman (or
# RUNTIME=docker). The worker runs with host networking so it reaches the server on 127.0.0.1.
# Checks: the container's fire lights up, its station is bound to that fire, and a task wake reaches only that
# fire (a decoy fire stays silent).
set -euo pipefail
cd "$(dirname "$0")/../.."
IMAGE=${IMAGE:?set IMAGE to the worker image}
RUNTIME=${RUNTIME:-podman}
BIN=${BIN_DIR:-target/debug}
ADMIN_URL=${TEST_DATABASE_ADMIN_URL:-postgres://corn:corn@127.0.0.1/postgres}
DB=ct_worker_smoke_$$
PORT=${PORT:-$(python3 -c 'import socket;s=socket.socket();s.bind(("127.0.0.1",0));print(s.getsockname()[1])')}
WORK=$(mktemp -d)
NAME=ct-worker-smoke-$$
chmod 0755 "$WORK"

psqlc() { if command -v psql >/dev/null; then psql "$ADMIN_URL" -qc "$1"; else echo "psql is required" >&2; return 1; fi; }
cleanup() {
  rc=$?
  if [ $rc -ne 0 ]; then
    echo "---- worker log"; "$RUNTIME" logs "$NAME" 2>&1 | tail -n 80 || true
    echo "---- server log"; tail -n 60 "$WORK/server.log" 2>/dev/null || true
    echo "---- decoy log"; tail -n 30 "$WORK/decoy.log" 2>/dev/null || true
  fi
  "$RUNTIME" rm -f "$NAME" >/dev/null 2>&1 || true
  [ -z "${SERVER_PID:-}" ] || kill "$SERVER_PID" 2>/dev/null || true
  [ -z "${DECOY_PID:-}" ] || kill "$DECOY_PID" 2>/dev/null || true
  [ -z "${TAP_PID:-}" ] || kill "$TAP_PID" 2>/dev/null || true
  psqlc "drop database if exists $DB" >/dev/null 2>&1 || true
  rm -rf "$WORK"
  exit $rc
}
trap cleanup EXIT
step() { printf '\n== %s\n' "$*"; }
fail() { echo "FAIL: $*" >&2; exit 1; }
wait_for() { # wait_for SECONDS DESCRIPTION CMD...
  local t=$1 d=$2; shift 2
  for _ in $(seq $((t * 2))); do "$@" >/dev/null 2>&1 && return 0; sleep 0.5; done
  fail "timed out waiting for $d"
}

step "server"
psqlc "create database $DB"
export DATABASE_URL="${ADMIN_URL%/*}/$DB" BIND=127.0.0.1:$PORT PUBLIC_URL=http://127.0.0.1:$PORT RUST_LOG=warn
export CORNTCHAP_NO_BROWSER=1
SERVER=http://127.0.0.1:$PORT
CLI=$(cd "$BIN" && pwd)/corntchap-cli
# the host-side CLI is the admin; the worker has its own config dir inside the container
export CORNTCHAP_CONFIG_DIR=$WORK/admin-cfg
"$BIN/corntchap" migrate
BOOT=$("$BIN/corntchap" init --name octo | sed -n 's/^bootstrap token[^:]*: //p')
"$BIN/corntchap" serve >"$WORK/server.log" 2>&1 & SERVER_PID=$!
wait_for 30 "the server" curl -sf "$SERVER/healthz"
"$CLI" login "$SERVER" --token "$BOOT"
"$CLI" team add acme
"$CLI" project add acme PAY Payments

step "pool"   # worker keygen --out F writes F (0600) and F.pub; worker pool add NAME --team T --pot POT --public-key-file F.pub
"$CLI" worker keygen --out "$WORK/pool.key"
"$CLI" worker pool add smoke --team acme --pot PAY --public-key-file "$WORK/pool.key.pub" --max-workers 2
printf 'smoke-llm-key\n' > "$WORK/llm.key"
chmod 0400 "$WORK/pool.key"   # the entrypoint refuses a pool key that other users can read
chmod 0644 "$WORK/llm.key"    # bind-mounted read-only; root in the container stages a copy for the agent

step "decoy fire (must stay silent)"
# A second fire of the same owner with a [[target]] for the worker's cook (pool smoke, worker smoke-1 =>
# cook smoke-smoke-1). A wake for that cook is bound to the worker's own fire, so it must never reach this one.
DECOY_TOKEN=$(curl -sf -H "Authorization: Bearer $BOOT" -H 'content-type: application/json' -d '{"name":"decoy"}' "$SERVER/api/v1/relays" | jq -er .token)
mkdir -p "$WORK/decoy-cfg"
cat >"$WORK/decoy-agent.sh" <<DECOY
#!/usr/bin/env bash
touch "$WORK/decoy-ran"
cat >/dev/null
DECOY
chmod +x "$WORK/decoy-agent.sh"
cat >"$WORK/decoy-cfg/config.toml" <<TOML
[[target]]
agent   = "smoke-smoke-1"
adapter = "exec"
command = ["$WORK/decoy-agent.sh"]
cwd     = "$WORK"
timeout = "1m"
TOML
CORNTCHAP_CONFIG_DIR=$WORK/decoy-cfg CORNTCHAP_RELAY_TOKEN=$DECOY_TOKEN "$CLI" fire >"$WORK/decoy.log" 2>&1 & DECOY_PID=$!
# and a raw tap on the decoy fire's wake stream: no `wake` event may arrive on it for the worker's station
curl -sN -H "Authorization: Bearer $DECOY_TOKEN" -H 'accept: text/event-stream' "$SERVER/api/v1/relay/stream" >"$WORK/decoy.sse" 2>/dev/null & TAP_PID=$!
wait_for 15 "the decoy's wake stream" grep -q 'event: ping' "$WORK/decoy.sse"

step "worker container"
"$RUNTIME" run -d --name "$NAME" --network host \
  -v "$WORK/pool.key:/run/secrets/pool_key:ro" -v "$WORK/llm.key:/run/secrets/llm_key:ro" \
  -e CORNTCHAP_SERVER="$SERVER" -e CORNTCHAP_POOL=smoke -e CORNTCHAP_POOL_KEY_FILE=/run/secrets/pool_key \
  -e WORKER_ID=smoke-1 -e WORKER_LLM_BASE_URL=http://127.0.0.1:9/v1 -e WORKER_LLM_API_KEY_FILE=/run/secrets/llm_key \
  -e WORKER_MODEL=smoke-model -e OPENCODE_PORT=$((PORT + 1)) \
  "$IMAGE" >/dev/null
logs() { "$RUNTIME" logs "$NAME" 2>&1; }
wait_for 90 "the container's fire to connect" bash -c "'$RUNTIME' logs '$NAME' 2>&1 | grep -q 'connected as fire'"
FIRE=$(logs | sed -n 's/.*connected as fire \([^ ]*\).*/\1/p' | head -n1)
[ -n "$FIRE" ] || fail "could not read the fire name from the worker log"
echo "worker fire: $FIRE"

step "station bound to the fire"
stations() { "$CLI" station ls --pot PAY --json; }
wait_for 60 "a station bound to $FIRE" bash -c "'$CLI' station ls --pot PAY --json | jq -e --arg f '$FIRE' 'map(select(.fire == \$f)) | length >= 1'"
stations | jq -e --arg f "$FIRE" 'map(select(.fire == $f and .fire_lit == true)) | length >= 1' >/dev/null || fail "the fire is not lit"

step "a wake reaches only the worker's fire"
"$CLI" task add PAY "Smoke task" --item "step one"
wait_for 60 "the worker to receive the wake" bash -c "'$RUNTIME' logs '$NAME' 2>&1 | grep -qE 'relay: (opencode at|smoke-smoke-1)'"
sleep 3
[ ! -e "$WORK/decoy-ran" ] || fail "the decoy fire was woken"
# a routing leak shows on the decoy's own stream and in its log, not only in whether its agent ran
if grep -q '^event: wake' "$WORK/decoy.sse"; then
  echo "---- decoy stream"; cat "$WORK/decoy.sse"; fail "a wake for the worker's station leaked to the decoy fire's stream"
fi
! grep -q 'smoke-smoke-1' "$WORK/decoy.log" || fail "the decoy fire's log names the worker's cook"
! grep -q 'opencode at' "$WORK/decoy.log" || fail "the decoy fire tried to reach an OpenCode"
# the worker's fire is dedicated and its token is out of the agent's reach: OpenCode's user cannot read the relay's files
# shellcheck disable=SC2016 # the script runs inside the container; only SERVER is spliced in from here
"$RUNTIME" exec "$NAME" sh -c 'set -e; w=/state/workers/smoke-1
  if setpriv --reuid=10001 --regid=10001 --clear-groups cat "$w/config/credentials.toml" >/dev/null 2>&1; then exit 1; fi
  tok=$(setpriv --reuid=10001 --regid=10001 --clear-groups cat "$w/agent/cook.token")
  # the agent'"'"'s token is bound to the pot: refused on REST
  code=$(curl -s -o /dev/null -w "%{http_code}" -H "Authorization: Bearer $tok" "'"$SERVER"'/api/v1/me" || true)
  [ "$code" = 401 ] || [ "$code" = 403 ]' || fail "file access of the agent user is wrong (the fire token must not be readable by uid 10001)"

echo; echo "WORKER SMOKE OK"
