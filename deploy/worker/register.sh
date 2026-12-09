#!/usr/bin/env bash
# Library sourced by entrypoint.sh (do not execute): worker identity, the state tree, mint and git setup.
# It is sourced, not run, so the flock slot taken by resolve_identity stays held by the entrypoint's process
# (and everything it execs into) for the life of the container.
#
# Three unprivileged users, so the fire token (which acts for the pool owner everywhere) never sits where the
# agent can read it:
#   worker (10001)  OpenCode and everything the agent runs. Gets cook.token only.
#   relay  (10002)  the corntchap relay (`station add`, `fire`). Owns credentials.toml with both tokens.
#   mint   (10003)  runs `worker mint` for the few seconds it takes; gets the pool key on standard input.
# Root only creates directories, copies files and chowns LEAF files (never following a symlink), and never runs
# the CLI or anything else over a path the agent can write: /state and /workspace are root-owned, so the agent
# cannot replace a directory under them, and every path root touches is refused if it is a symlink.
# shellcheck shell=bash

WORKER_UID=10001
RELAY_UID=10002
MINT_UID=10003
OPENCODE_PORT=${OPENCODE_PORT:-4096}

log() { echo "worker: $*" >&2; }
die() { log "$*"; exit "${2:-1}"; }

# ---- paths that root may touch ----

no_symlink() {
  local p
  for p in "$@"; do
    [ ! -L "$p" ] || die "refusing $p: it is a symlink (the state volume was tampered with: remove it)" 70
  done
}

# root_dir PATH MODE: a directory owned by root (created when missing).
root_dir() {
  no_symlink "$1"
  if [ -e "$1" ]; then
    [ -d "$1" ] && [ "$(stat -c %u "$1")" = 0 ] \
      || die "$1 must be a directory owned by root (a volume from an older image? remove it)" 70
  else
    mkdir -m "$2" "$1"
  fi
}

# user_dir PATH MODE UID: a directory (created when missing) handed to UID. Its parent is root-owned, so the
# agent cannot have swapped it for a link; chown -h never follows one anyway.
user_dir() {
  no_symlink "$1"
  if [ -e "$1" ]; then [ -d "$1" ] || die "$1 is not a directory" 70; else mkdir -m "$2" "$1"; fi
  chown -h "$3:$3" "$1"
  chmod "$2" "$1"
}

# fix_volume_root PATH: a volume's own root directory belongs to root (an older image handed it to the agent).
# No agent process runs yet, so there is nothing to race with.
fix_volume_root() {
  no_symlink "$1"
  [ -d "$1" ] || die "$1 is not a directory" 70
  chown -h root:root "$1"
  chmod 0755 "$1"
}

# only_files DIR: every entry below DIR is a regular file (no links, no directories).
only_files() {
  local odd
  odd=$(find "$1" -mindepth 1 ! -type f -print -quit)
  [ -z "$odd" ] || die "refusing $odd: only regular files belong in $1" 70
}

# give_files DIR OWNER GROUP FILEMODE: leaf files only, links never followed.
give_files() {
  only_files "$1"
  find "$1" -mindepth 1 -type f -exec chown -h "$2:$3" {} + -exec chmod "$4" {} +
}

# resolve_identity: sets WORKER_ID and the paths of the worker.
#   WORKER_ID                        an explicit id
#   WORKER_ID_FROM=hostname-ordinal  the trailing -N of the hostname (StatefulSet pod ordinal)
#   WORKER_ID_FROM=hostname          the whole hostname
#   WORKER_ID_FROM=slots / WORKER_SLOTS=N  take the first free flock slot 1..N under /state/slots
#   (default: the hostname)
resolve_identity() {
  local from=${WORKER_ID_FROM:-}
  if [ -z "${WORKER_ID:-}" ]; then
    if [ -z "$from" ]; then
      if [ -n "${WORKER_SLOTS:-}" ]; then from=slots; else from=hostname; fi
    fi
    case "$from" in
      hostname) WORKER_ID=$(hostname -s | tr '[:upper:]' '[:lower:]') ;;
      hostname-ordinal)
        WORKER_ID=${HOSTNAME:-$(hostname)}; WORKER_ID=${WORKER_ID##*-}
        [[ "$WORKER_ID" =~ ^[0-9]+$ ]] || die "WORKER_ID_FROM=hostname-ordinal but hostname '${HOSTNAME:-$(hostname)}' does not end in -<number>" 2 ;;
      slots)
        local n=${WORKER_SLOTS:-}
        [[ "$n" =~ ^[1-9][0-9]*$ ]] || die "WORKER_SLOTS must be a positive number for slot identities" 2
        [ "$(id -u)" -eq 0 ] || die "slot identities are taken as root" 2
        fix_volume_root /state
        root_dir /state/slots 0755
        local i fd
        for ((i = 1; i <= n; i++)); do
          no_symlink "/state/slots/$i.lock"
          exec {fd}>"/state/slots/$i.lock" || continue
          if flock -n "$fd"; then WORKER_ID=$i; break; fi
          exec {fd}>&-
        done
        [ -n "${WORKER_ID:-}" ] || die "all $n slots in /state/slots are taken (flock works on a local volume driver only)" 4 ;;
      *) die "unknown WORKER_ID_FROM=$from (hostname | hostname-ordinal | slots)" 2 ;;
    esac
  fi
  [[ "$WORKER_ID" =~ ^[a-z0-9][a-z0-9._-]{0,39}$ ]] || die "invalid worker id '$WORKER_ID': lower-case letters, digits, . _ - (at most 40)" 2
  export WORKER_ID
  WORKER_HOME=/state/workers/$WORKER_ID        # root-owned
  CORNTCHAP_CONFIG_DIR=$WORKER_HOME/config     # the relay's: credentials.toml (both tokens), config.toml, worker.json
  WORKER_AGENT_DIR=$WORKER_HOME/agent          # root-owned, read by the agent: cook.token, opencode.json
  WORKER_AGENT_HOME=$WORKER_HOME/home          # the agent's HOME
  WORKER_PASSWORD_FILE=$WORKER_HOME/opencode.password
  WORKER_WORKSPACE=/workspace/$WORKER_ID
  export CORNTCHAP_CONFIG_DIR WORKER_HOME WORKER_AGENT_DIR WORKER_AGENT_HOME WORKER_PASSWORD_FILE WORKER_WORKSPACE
  derive_dir
}

# derive_dir: WORKER_DIR, the folder the agent works in (the checkout of WORKER_REPO, else the workspace).
derive_dir() {
  WORKER_DIR=$WORKER_WORKSPACE
  if [ -n "${WORKER_REPO:-}" ]; then
    case "$WORKER_REPO" in https://*) ;; *) die "WORKER_REPO must be an https:// URL" 2 ;; esac
    local name; name=$(basename "${WORKER_REPO%/}"); name=${name%.git}
    [[ "$name" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || die "cannot derive a folder name from WORKER_REPO" 2
    WORKER_DIR=$WORKER_WORKSPACE/$name
  fi
  export WORKER_DIR
}

# check_pool_key: the pool key must not be readable by the agent (a file secret mounted 0444 would be).
check_pool_key() {
  : "${CORNTCHAP_POOL_KEY_FILE:?CORNTCHAP_POOL_KEY_FILE is required to mint}"
  [ -r "$CORNTCHAP_POOL_KEY_FILE" ] || die "cannot read pool key $CORNTCHAP_POOL_KEY_FILE" 2
  local mode; mode=$(stat -L -c %a "$CORNTCHAP_POOL_KEY_FILE")
  if (( (8#$mode & 077) != 0 )); then
    die "the pool key $CORNTCHAP_POOL_KEY_FILE is readable by other users (mode $mode): mount it 0400 (compose: secrets long syntax with mode 0400; Kubernetes: defaultMode 0400)" 2
  fi
}

# prepare_dirs (root): the state tree. Root-owned directories hold what root writes; the agent's own
# directories (home, workspace) are handed to it and root never writes into them.
prepare_dirs() {
  fix_volume_root /state
  fix_volume_root /workspace
  root_dir /state/workers 0755
  root_dir "$WORKER_HOME" 0755
  user_dir "$CORNTCHAP_CONFIG_DIR" 0700 "$RELAY_UID"
  user_dir "$WORKER_AGENT_HOME" 0700 "$WORKER_UID"
  root_dir "$WORKER_AGENT_DIR" 0755
  user_dir "$WORKER_WORKSPACE" 0755 "$WORKER_UID"
  root_dir /run/worker 0755
  root_dir "/run/worker/$WORKER_ID" 0755
}

# stage_secret SRC DEST: root copies SRC to DEST (root-owned, readable by the agent's group, 0640); a non-root
# process uses SRC as is. Prints the path to use.
stage_secret() {
  local src=$1 dest=$2
  if [ "$(id -u)" -eq 0 ]; then
    no_symlink "$dest"
    install -m 0640 -o root -g "$WORKER_UID" "$src" "$dest"
    echo "$dest"
  else
    [ -r "$src" ] || die "cannot read $src as uid $(id -u)" 2
    echo "$src"
  fi
}

# stage_runtime_secrets: sets WORKER_LLM_API_KEY_FILE and WORKER_GIT_CREDENTIALS_FILE to copies the agent reads.
stage_runtime_secrets() {
  if [ -n "${WORKER_LLM_API_KEY_FILE:-}" ]; then
    WORKER_LLM_API_KEY_FILE=$(stage_secret "$WORKER_LLM_API_KEY_FILE" "/run/worker/$WORKER_ID/llm.key")
    export WORKER_LLM_API_KEY_FILE
  fi
  if [ -n "${WORKER_GIT_CREDENTIALS_FILE:-}" ] && [ ! -s "$WORKER_GIT_CREDENTIALS_FILE" ]; then
    unset WORKER_GIT_CREDENTIALS_FILE   # optional: no credentials mounted
  fi
  if [ -n "${WORKER_GIT_CREDENTIALS_FILE:-}" ]; then
    WORKER_GIT_CREDENTIALS_FILE=$(stage_secret "$WORKER_GIT_CREDENTIALS_FILE" "/run/worker/$WORKER_ID/git-credentials")
    export WORKER_GIT_CREDENTIALS_FILE
  fi
}

# mint_worker (root, needs the pool key): `worker mint` runs as the mint user, with the pool key on standard
# input, in directories handed to it for the occasion; root then gives every leaf file to its real owner.
# Exit codes of `worker mint`: 0 ok, 2 usage, 3 auth, 4 pool full (5, OpenCode, is `station add`'s).
mint_worker() {
  : "${CORNTCHAP_SERVER:?CORNTCHAP_SERVER is required}"
  : "${CORNTCHAP_POOL:?CORNTCHAP_POOL is required}"
  check_pool_key
  # the OpenCode server password: the relay and OpenCode both read it (the agent can use OpenCode anyway)
  no_symlink "$WORKER_PASSWORD_FILE"
  ( umask 022; head -c 24 /dev/urandom | od -An -tx1 | tr -d ' \n' > "$WORKER_PASSWORD_FILE.new" )
  mv -f "$WORKER_PASSWORD_FILE.new" "$WORKER_PASSWORD_FILE"
  chown -h root:root "$WORKER_PASSWORD_FILE"; chmod 0644 "$WORKER_PASSWORD_FILE"
  # hand the two output directories to the mint user (they hold only files we or it wrote)
  only_files "$CORNTCHAP_CONFIG_DIR"; only_files "$WORKER_AGENT_DIR"
  chown -h "$MINT_UID:$MINT_UID" "$CORNTCHAP_CONFIG_DIR" "$WORKER_AGENT_DIR"
  find "$CORNTCHAP_CONFIG_DIR" "$WORKER_AGENT_DIR" -mindepth 1 -type f -exec chown -h "$MINT_UID:$MINT_UID" {} +
  chmod 0700 "$WORKER_AGENT_DIR"
  local args=(--server "$CORNTCHAP_SERVER" --pool "$CORNTCHAP_POOL" --key - --worker "$WORKER_ID"
    --dir "$CORNTCHAP_CONFIG_DIR" --agent-dir "$WORKER_AGENT_DIR"
    --opencode-url "http://127.0.0.1:$OPENCODE_PORT" --opencode-password-env OPENCODE_SERVER_PASSWORD --force)
  [ -z "${WORKER_MODEL:-}" ] || args+=(--model "$WORKER_MODEL")
  if [ -n "${WORKER_LLM_BASE_URL:-}" ]; then args+=(--llm-base-url-env WORKER_LLM_BASE_URL); fi
  [ -z "${WORKER_LLM_API_KEY_FILE:-}" ] || args+=(--llm-key-file "$WORKER_LLM_API_KEY_FILE")
  local rc=0
  setpriv --reuid="$MINT_UID" --regid="$MINT_UID" --clear-groups --no-new-privs \
    env -i PATH="$PATH" HOME=/nonexistent \
    corntchap-cli worker mint "${args[@]}" < "$CORNTCHAP_POOL_KEY_FILE" || rc=$?
  case $rc in
    0) log "minted worker $WORKER_ID in pool $CORNTCHAP_POOL" ;;
    3) die "mint refused (auth): check CORNTCHAP_POOL, the pool key and the clock" 3 ;;
    4) die "pool $CORNTCHAP_POOL is full: raise max_workers or retire workers" 4 ;;
    *) die "worker mint failed (exit $rc)" "$rc" ;;
  esac
  # the relay's directory: the relay only. The agent's: root-owned; the agent reads cook.token and opencode.json.
  [ -f "$WORKER_AGENT_DIR/cook.token" ] && [ -f "$WORKER_AGENT_DIR/opencode.json" ] || die "worker mint wrote no agent files" 1
  chown -h "$RELAY_UID:$RELAY_UID" "$CORNTCHAP_CONFIG_DIR"; chmod 0700 "$CORNTCHAP_CONFIG_DIR"
  give_files "$CORNTCHAP_CONFIG_DIR" "$RELAY_UID" "$RELAY_UID" 0600
  chown -h root:root "$WORKER_AGENT_DIR"; chmod 0755 "$WORKER_AGENT_DIR"
  only_files "$WORKER_AGENT_DIR"
  chown -h "root:$WORKER_UID" "$WORKER_AGENT_DIR/cook.token"; chmod 0640 "$WORKER_AGENT_DIR/cook.token"
  chown -h root:root "$WORKER_AGENT_DIR/opencode.json"; chmod 0644 "$WORKER_AGENT_DIR/opencode.json"
}

# git_setup (agent uid): credential store, https only, clone WORKER_REPO[@WORKER_BRANCH] into the workspace.
git_setup() {
  [ -n "${WORKER_REPO:-}" ] || return 0
  mkdir -p "$HOME"
  git config --global fetch.uriprotocols https
  git config --global user.name "corntchap worker $WORKER_ID"
  git config --global user.email "worker-$WORKER_ID@localhost"
  if [ -n "${WORKER_GIT_CREDENTIALS_FILE:-}" ] && [ -s "$WORKER_GIT_CREDENTIALS_FILE" ]; then
    install -m 0600 "$WORKER_GIT_CREDENTIALS_FILE" "$HOME/.git-credentials"
    git config --global credential.helper store
  fi
  if [ ! -d "$WORKER_DIR/.git" ]; then
    local clone=()
    [ -z "${WORKER_BRANCH:-}" ] || clone+=(--branch "$WORKER_BRANCH")
    GIT_TERMINAL_PROMPT=0 git clone "${clone[@]}" -- "$WORKER_REPO" "$WORKER_DIR"
  fi
  [ -z "${WORKER_GIT_PUSH_URL:-}" ] || git -C "$WORKER_DIR" remote set-url --push origin "$WORKER_GIT_PUSH_URL"
}

# ---- the two unprivileged roles ----

read_password() {
  [ -s "$WORKER_PASSWORD_FILE" ] || die "no OpenCode password at $WORKER_PASSWORD_FILE (run the mint step first)" 2
  OPENCODE_SERVER_PASSWORD=$(cat "$WORKER_PASSWORD_FILE"); export OPENCODE_SERVER_PASSWORD
}

# role_opencode (uid worker): OpenCode, with cook.token and its config; nothing of the relay's.
role_opencode() {
  [ -s "$WORKER_AGENT_DIR/opencode.json" ] || die "no minted state in $WORKER_AGENT_DIR (run the mint step first)" 2
  read_password
  HOME=$WORKER_AGENT_HOME; export HOME
  export XDG_CONFIG_HOME=$HOME/.config XDG_DATA_HOME=$HOME/.local/share XDG_STATE_HOME=$HOME/.local/state XDG_CACHE_HOME=$HOME/.cache
  unset CORNTCHAP_CONFIG_DIR CORNTCHAP_POOL_KEY_FILE CORNTCHAP_RELAY_TOKEN CORNTCHAP_TOKEN
  git_setup
  cd "$WORKER_DIR" || exit 1
  export OPENCODE_CONFIG=$WORKER_AGENT_DIR/opencode.json
  exec opencode serve --hostname 127.0.0.1 --port "$OPENCODE_PORT"
}

# role_relay (uid relay): this worker's station (as the cook in credentials.toml, bound to its fire: a new
# OpenCode session, or the one a restart left behind while OpenCode still has it), then the relay.
# Exit code 5: OpenCode never answered.
role_relay() {
  [ -s "$CORNTCHAP_CONFIG_DIR/worker.json" ] || die "no minted state in $CORNTCHAP_CONFIG_DIR (run the mint step first)" 2
  read_password
  HOME=$CORNTCHAP_CONFIG_DIR; export HOME
  unset CORNTCHAP_POOL_KEY_FILE
  local rc=0
  corntchap-cli station add --runtime opencode --new-session --wait-opencode 2m --dir "$WORKER_DIR" || rc=$?
  if [ "$rc" -ne 0 ]; then log "station add failed (exit $rc); stopping"; exit "$rc"; fi
  exec corntchap-cli fire
}
