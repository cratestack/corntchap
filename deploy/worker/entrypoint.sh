#!/usr/bin/env bash
# Container entrypoint (under tini). WORKER_MODE:
#   all   (default) mint as root, drop to uid 10001, run OpenCode + the relay
#   mint  mint as root, then exit (a Kubernetes init container: the only one that mounts the pool key)
#   run   run without the pool key, from an already-minted state (the Kubernetes main container; may be non-root)
# Root is used only to mint (the pool key is root-readable); everything else runs as uid 10001 via setpriv.
set -euo pipefail
here=$(dirname "$(readlink -f "$0")")
# shellcheck source=deploy/worker/register.sh
. "$here/register.sh"

mode=${WORKER_MODE:-all}
case "$mode" in all|mint|run) ;; container) mode=all ;; *) die "unknown WORKER_MODE=$mode (all | mint | run)" 2 ;; esac

if [ "${1:-}" != --as-worker ]; then
  resolve_identity
  if [ "$(id -u)" -eq 0 ]; then
    prepare_dirs
    # in mint mode the key files stay where they are: opencode.json records their paths for the main container
    [ "$mode" = mint ] || stage_runtime_secrets
    if [ "$mode" != run ]; then
      OPENCODE_SERVER_PASSWORD=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n'); export OPENCODE_SERVER_PASSWORD
      mint_worker
    fi
    [ "$mode" != mint ] || exit 0
    # drop root (capabilities go with it); the open flock slot descriptor (if any) is inherited across the exec
    exec setpriv --reuid="$WORKER_UID" --regid="$WORKER_UID" --clear-groups --no-new-privs "$0" --as-worker
  fi
  [ "$mode" = run ] || die "WORKER_MODE=$mode needs root to read the pool key; start as root, or use WORKER_MODE=run after a mint step" 2
  stage_runtime_secrets
  mkdir -p "$HOME" "$WORKER_WORKSPACE"
fi

# ---- from here on: unprivileged. as-worker re-resolves nothing: the identity travels in the environment.
if [ "${1:-}" = --as-worker ]; then
  HOME=$WORKER_HOME/home; export HOME
fi
[ -s "$CORNTCHAP_CONFIG_DIR/worker.json" ] || die "no minted state in $CORNTCHAP_CONFIG_DIR (run the mint step first)" 2
: "${OPENCODE_SERVER_PASSWORD:=$(head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n')}"; export OPENCODE_SERVER_PASSWORD

git_setup
cd "$WORKER_DIR"
export OPENCODE_CONFIG=$CORNTCHAP_CONFIG_DIR/opencode.json

opencode serve --hostname 127.0.0.1 --port "$OPENCODE_PORT" &
oc=$!
stop() { kill "$oc" ${fire:+"$fire"} 2>/dev/null || true; wait 2>/dev/null || true; }
trap 'stop; exit 143' TERM INT
# This worker's station, as the cook in credentials.toml, bound to its fire: a new OpenCode session, or the one
# a restart left behind (kept in /state) while OpenCode still has it. Exit code 5: OpenCode never answered.
rc=0
corntchap-cli station add --runtime opencode --new-session --wait-opencode 2m --dir "$WORKER_DIR" || rc=$?
if [ "$rc" -ne 0 ]; then log "station add failed (exit $rc); stopping"; stop; exit "$rc"; fi
corntchap-cli fire &
fire=$!
# either process exiting ends the container (the orchestrator restarts it)
wait -n "$oc" "$fire" || rc=$?
log "a process exited (status $rc); stopping"
stop
exit "$rc"
