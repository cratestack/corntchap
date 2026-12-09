#!/usr/bin/env bash
# Container entrypoint (under tini). WORKER_MODE:
#   all       (default) root mints, then OpenCode runs as uid 10001 and the relay as uid 10002 (root only supervises)
#   mint      root mints, then exits (a Kubernetes init container: the only one that mounts the pool key)
#   opencode  OpenCode only, unprivileged, from minted state (a Kubernetes container, uid 10001)
#   relay     the relay only, unprivileged, from minted state (a Kubernetes container, uid 10002)
# See register.sh for who owns what. Root never follows a link in a path the agent can write, and never
# runs the CLI except through the mint user.
set -euo pipefail
here=$(dirname "$(readlink -f "$0")")
# shellcheck source=deploy/worker/register.sh
. "$here/register.sh"

drop() { # drop UID ROLE: re-run this script as UID, with the environment but none of the pool's
  local uid=$1 role=$2
  exec setpriv --reuid="$uid" --regid="$uid" --clear-groups --no-new-privs \
    env -u CORNTCHAP_POOL_KEY_FILE "$0" --as "$role"
}

if [ "${1:-}" = --as ]; then
  resolve_identity
  case "${2:-}" in
    opencode) role_opencode ;;
    relay) role_relay ;;
    *) die "unknown role ${2:-}" 2 ;;
  esac
fi

mode=${WORKER_MODE:-all}
case "$mode" in all|mint|opencode|relay) ;; container) mode=all ;; *) die "unknown WORKER_MODE=$mode (all | mint | opencode | relay)" 2 ;; esac

resolve_identity

case "$mode" in
  opencode) [ "$(id -u)" -ne 0 ] || drop "$WORKER_UID" opencode; role_opencode ;;
  relay) [ "$(id -u)" -ne 0 ] || drop "$RELAY_UID" relay; role_relay ;;
esac

[ "$(id -u)" -eq 0 ] || die "WORKER_MODE=$mode needs root to read the pool key; start as root, or use WORKER_MODE=opencode / relay after a mint step" 2
prepare_dirs
# in mint mode the key files stay where they are: opencode.json records their paths for the main containers
[ "$mode" = mint ] || stage_runtime_secrets
mint_worker
[ "$mode" != mint ] || exit 0

# root stays as the supervisor (it runs nothing of the agent's); either child exiting ends the container,
# which the orchestrator restarts
(drop "$WORKER_UID" opencode) & oc=$!
(drop "$RELAY_UID" relay) & rl=$!
stop() { kill "$oc" "$rl" 2>/dev/null || true; wait 2>/dev/null || true; }
trap 'stop; exit 143' TERM INT
rc=0
wait -n "$oc" "$rl" || rc=$?
log "a process exited (status $rc); stopping"
stop
exit "$rc"
