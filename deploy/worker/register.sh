#!/usr/bin/env bash
# Library sourced by entrypoint.sh (do not execute): worker identity, mint and git setup.
# It is sourced, not run, so the flock slot taken by resolve_identity stays held by the entrypoint's process
# (and everything it execs into) for the life of the container.
# shellcheck shell=bash

WORKER_UID=${WORKER_UID:-10001}
OPENCODE_PORT=${OPENCODE_PORT:-4096}

log() { echo "worker: $*" >&2; }
die() { log "$*"; exit "${2:-1}"; }

# resolve_identity: sets WORKER_ID.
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
        mkdir -p /state/slots
        local i fd
        for ((i = 1; i <= n; i++)); do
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
  WORKER_HOME=/state/workers/$WORKER_ID
  CORNTCHAP_CONFIG_DIR=$WORKER_HOME/config
  WORKER_WORKSPACE=/workspace/$WORKER_ID
  export CORNTCHAP_CONFIG_DIR WORKER_HOME WORKER_WORKSPACE
  HOME=$WORKER_HOME/home
  export HOME XDG_CONFIG_HOME=$HOME/.config XDG_DATA_HOME=$HOME/.local/share XDG_STATE_HOME=$HOME/.local/state XDG_CACHE_HOME=$HOME/.cache
}

# stage_secret SRC DEST: root copies SRC to DEST owned by the worker (0600); a non-root process uses SRC as is.
# Prints the path to use.
stage_secret() {
  local src=$1 dest=$2
  if [ "$(id -u)" -eq 0 ]; then
    mkdir -p "$(dirname "$dest")"
    install -m 0600 -o "$WORKER_UID" -g "$WORKER_UID" "$src" "$dest"
    echo "$dest"
  else
    [ -r "$src" ] || die "cannot read $src as uid $(id -u)" 2
    echo "$src"
  fi
}

# prepare_dirs: root creates the per-worker tree owned by the worker.
prepare_dirs() {
  install -d -m 0700 -o "$WORKER_UID" -g "$WORKER_UID" /state/workers "$WORKER_HOME" "$CORNTCHAP_CONFIG_DIR" "$HOME"
  install -d -m 0755 -o "$WORKER_UID" -g "$WORKER_UID" /workspace "$WORKER_WORKSPACE"
  install -d -m 0700 -o "$WORKER_UID" -g "$WORKER_UID" /run/worker
}

# stage_runtime_secrets: sets WORKER_LLM_API_KEY_FILE and WORKER_GIT_CREDENTIALS_FILE to readable copies.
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
  [ "$(id -u)" -ne 0 ] || { [ ! -d "/run/worker/$WORKER_ID" ] || chown -R "$WORKER_UID:$WORKER_UID" "/run/worker/$WORKER_ID"; }
}

# mint_worker (root, needs the pool key): mints this worker's cook, fire and tokens into the config dir.
# Exit codes of `worker mint`: 0 ok, 2 usage, 3 auth, 4 pool full (5, OpenCode, is `station add`'s).
mint_worker() {
  : "${CORNTCHAP_SERVER:?CORNTCHAP_SERVER is required}"
  : "${CORNTCHAP_POOL:?CORNTCHAP_POOL is required}"
  : "${CORNTCHAP_POOL_KEY_FILE:?CORNTCHAP_POOL_KEY_FILE is required to mint}"
  [ -r "$CORNTCHAP_POOL_KEY_FILE" ] || die "cannot read pool key $CORNTCHAP_POOL_KEY_FILE" 2
  local args=(--pool "$CORNTCHAP_POOL" --key "$CORNTCHAP_POOL_KEY_FILE" --worker "$WORKER_ID" --dir "$CORNTCHAP_CONFIG_DIR"
    --opencode-url "http://127.0.0.1:$OPENCODE_PORT" --opencode-password-env OPENCODE_SERVER_PASSWORD --force)
  [ -z "${WORKER_MODEL:-}" ] || args+=(--model "$WORKER_MODEL")
  if [ -n "${WORKER_LLM_BASE_URL:-}" ]; then args+=(--llm-base-url-env WORKER_LLM_BASE_URL); fi
  [ -z "${WORKER_LLM_API_KEY_FILE:-}" ] || args+=(--llm-key-file "$WORKER_LLM_API_KEY_FILE")
  local rc=0
  corntchap-cli worker mint "${args[@]}" || rc=$?
  case $rc in
    0) log "minted worker $WORKER_ID in pool $CORNTCHAP_POOL" ;;
    3) die "mint refused (auth): check CORNTCHAP_POOL, the pool key and the clock" 3 ;;
    4) die "pool $CORNTCHAP_POOL is full: raise max_workers or retire workers" 4 ;;
    *) die "worker mint failed (exit $rc)" "$rc" ;;
  esac
  chown -R "$WORKER_UID:$WORKER_UID" "$CORNTCHAP_CONFIG_DIR"
  find "$CORNTCHAP_CONFIG_DIR" -type f -exec chmod 0600 {} +
}

# git_setup (worker uid): credential store, https only, clone WORKER_REPO[@WORKER_BRANCH] into the workspace.
# Sets WORKER_DIR to the folder the agent works in.
git_setup() {
  WORKER_DIR=$WORKER_WORKSPACE
  if [ -z "${WORKER_REPO:-}" ]; then export WORKER_DIR; return 0; fi
  case "$WORKER_REPO" in https://*) ;; *) die "WORKER_REPO must be an https:// URL" 2 ;; esac
  local name; name=$(basename "${WORKER_REPO%/}"); name=${name%.git}
  [[ "$name" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || die "cannot derive a folder name from WORKER_REPO" 2
  WORKER_DIR=$WORKER_WORKSPACE/$name
  export WORKER_DIR
  mkdir -p "$HOME"
  git config --global fetch.uriprotocols https
  git config --global user.name "corntchap worker $WORKER_ID"
  git config --global user.email "worker-$WORKER_ID@localhost"
  if [ -n "${WORKER_GIT_CREDENTIALS_FILE:-}" ]; then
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
