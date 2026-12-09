#!/usr/bin/env bash
# Set up a corntchap worker on Ubuntu >= 24.04: OpenCode (127.0.0.1:4096) + the corntchap relay, as two
# hardened systemd services running as the unprivileged user `corntchap-worker`. Run as root; safe to re-run.
#
#   sudo ./setup-ubuntu.sh --server https://corn.example.com --pool build --pool-key-file ./pool.key \
#        --llm-base-url https://llm.example.com/v1 --llm-key-file ./llm.key --model qwen3-coder \
#        --repo https://github.com/acme/app.git --git-credentials-file ./git-credentials
#   sudo ./setup-ubuntu.sh --uninstall [--retire] [--purge]
#
# Layout:
#   /etc/corntchap-worker/{worker.env, llm.key, opencode.env}   0640 root:corntchap-worker
#   /etc/corntchap-worker/pool.key                              0600 root (never readable by the services)
#   /var/lib/corntchap-worker/{config, workspace, home}         owned by corntchap-worker
# See scripts/worker/README.md and docs/plans/workers.md.
set -euo pipefail
# shellcheck disable=SC1091  # sourcing the env files we write

# Pinned versions. opencode-ai 1.19.6 is the registry's latest (checked 2026-12-09, registry.npmjs.org/opencode-ai/latest).
OPENCODE_VERSION_DEFAULT=1.19.6
CLI_VERSION_DEFAULT=v0.3.0
REPO_SLUG=cratestack/corntchap

WORKER_USER=corntchap-worker
ETC=/etc/corntchap-worker
STATE=/var/lib/corntchap-worker
CFG=$STATE/config
WORKSPACE=$STATE/workspace
HOME_DIR=$STATE/home
OPENCODE_DIR=/usr/local/lib/corntchap-worker
OPENCODE_BIN=/usr/local/bin/opencode
CLI_BIN=/usr/local/bin/corntchap-cli
UNIT_DIR=/etc/systemd/system
OPENCODE_PORT=4096

die() { echo "setup-ubuntu: $*" >&2; exit 1; }
log() { echo "==> $*"; }

usage() {
  cat <<'EOF'
usage: setup-ubuntu.sh --server URL --pool NAME (--pool-key-file FILE | --pool-key-stdin) [options]
       setup-ubuntu.sh --uninstall [--retire] [--purge]

required (install):
  --server URL               corntchap server, e.g. https://corn.example.com
  --pool NAME                worker pool name
  --pool-key-file FILE       the pool's Ed25519 private key (PKCS#8 PEM); copied to /etc/corntchap-worker/pool.key
  --pool-key-stdin           read the pool key from stdin instead
  --llm-base-url URL         OpenAI-compatible endpoint, e.g. https://llm.example.com/v1
  --llm-key-file FILE        its API key (first line); --llm-key-stdin is not offered, stdin carries the pool key
  --model NAME               model id served by that endpoint

options:
  --worker-id ID             worker id inside the pool: lower-case letters, digits, . _ - (default: this host's name)
  --repo URL                 git repository to clone into the workspace (https only)
  --branch NAME              branch to check out (default: the remote's default)
  --git-push-url URL         push URL when it differs from --repo
  --git-credentials-file F   git credential-store file (lines like https://user:token@host)
  --cli-version TAG          corntchap-cli release (default: v0.3.0)
  --opencode-version V       OpenCode npm version (default: 1.19.6)
  --remint                   mint again (rotates the worker's tokens) even when already minted
  --no-start                 install and enable, do not start the services
uninstall:
  --uninstall                stop and remove the services and unit files
  --retire                   first retire the worker server-side (needs the pool key)
  --purge                    also delete users, /etc/corntchap-worker, /var/lib/corntchap-worker and OpenCode
EOF
}

SERVER="" POOL="" POOL_KEY_FILE="" POOL_KEY_STDIN=0 LLM_BASE_URL="" LLM_KEY_FILE="" MODEL=""
WORKER_ID="" REPO="" BRANCH="" PUSH_URL="" GIT_CRED_FILE=""
CLI_VERSION=$CLI_VERSION_DEFAULT OPENCODE_VERSION=$OPENCODE_VERSION_DEFAULT
REMINT=0 NO_START=0 UNINSTALL=0 RETIRE=0 PURGE=0

need() { [ $# -ge 2 ] || die "$1 needs a value"; }
while [ $# -gt 0 ]; do
  case "$1" in
    --server) need "$@"; SERVER=${2%/}; shift 2 ;;
    --pool) need "$@"; POOL=$2; shift 2 ;;
    --pool-key-file) need "$@"; POOL_KEY_FILE=$2; shift 2 ;;
    --pool-key-stdin) POOL_KEY_STDIN=1; shift ;;
    --llm-base-url) need "$@"; LLM_BASE_URL=$2; shift 2 ;;
    --llm-key-file) need "$@"; LLM_KEY_FILE=$2; shift 2 ;;
    --model) need "$@"; MODEL=$2; shift 2 ;;
    --worker-id) need "$@"; WORKER_ID=$2; shift 2 ;;
    --repo) need "$@"; REPO=$2; shift 2 ;;
    --branch) need "$@"; BRANCH=$2; shift 2 ;;
    --git-push-url) need "$@"; PUSH_URL=$2; shift 2 ;;
    --git-credentials-file) need "$@"; GIT_CRED_FILE=$2; shift 2 ;;
    --cli-version) need "$@"; CLI_VERSION=$2; shift 2 ;;
    --opencode-version) need "$@"; OPENCODE_VERSION=$2; shift 2 ;;
    --remint) REMINT=1; shift ;;
    --no-start) NO_START=1; shift ;;
    --uninstall) UNINSTALL=1; shift ;;
    --retire) RETIRE=1; shift ;;
    --purge) PURGE=1; shift ;;
    -h|--help) usage; exit 0 ;;
    *) usage >&2; die "unknown argument: $1" ;;
  esac
done

[ "$(id -u)" -eq 0 ] || die "run as root (sudo)"

# ---------------------------------------------------------------- uninstall
uninstall() {
  if [ "$RETIRE" = 1 ]; then
    if [ ! -r "$ETC/worker.env" ] || [ ! -r "$ETC/pool.key" ]; then die "--retire needs $ETC/worker.env and $ETC/pool.key"; fi
    log "retiring the worker server-side"
    # shellcheck disable=SC1091
    ( set -a; . "$ETC/worker.env"; set +a
      CORNTCHAP_CONFIG_DIR=$CFG "$CLI_BIN" worker retire --pool "$CORNTCHAP_POOL" --key "$ETC/pool.key" --worker "$WORKER_ID" ) \
      || echo "warning: retire failed; the cook stays (dark) until you run 'corntchap-cli worker retire'" >&2
  fi
  log "stopping services"
  systemctl disable --now corntchap-relay.service corntchap-opencode.service 2>/dev/null || true
  rm -f "$UNIT_DIR/corntchap-relay.service" "$UNIT_DIR/corntchap-opencode.service"
  systemctl daemon-reload
  if [ "$PURGE" = 1 ]; then
    log "purging"
    rm -rf "$ETC" "$STATE" "$OPENCODE_DIR"
    rm -f "$OPENCODE_BIN"
    userdel "$WORKER_USER" 2>/dev/null || true
    if getent group "$WORKER_USER" >/dev/null; then groupdel "$WORKER_USER" 2>/dev/null || true; fi
    echo "left in place (shared): $CLI_BIN"
  else
    echo "kept: $ETC, $STATE, the user and the binaries (use --purge to delete them)"
  fi
  log "uninstalled"
}

if [ "$UNINSTALL" = 1 ]; then
  uninstall
  exit 0
fi
if [ "$RETIRE" = 1 ] || [ "$PURGE" = 1 ]; then die "--retire and --purge go with --uninstall"; fi

# ---------------------------------------------------------------- checks
[ -r /etc/os-release ] || die "no /etc/os-release"
# shellcheck disable=SC1091
. /etc/os-release
[ "${ID:-}" = ubuntu ] || die "Ubuntu only (found ${ID:-unknown})"
major=${VERSION_ID%%.*}
[ "${major:-0}" -ge 24 ] 2>/dev/null || die "Ubuntu >= 24.04 required (found ${VERSION_ID:-?})"
command -v systemctl >/dev/null || die "systemd is required"

# Re-runs may omit what is already stored in worker.env.
if [ -r "$ETC/worker.env" ]; then
  # shellcheck disable=SC1091
  ( set -a; . "$ETC/worker.env"; set +a
    printf 'SERVER=%s\nPOOL=%s\nWORKER_ID=%s\nLLM_BASE_URL=%s\nMODEL=%s\nREPO=%s\nBRANCH=%s\nPUSH_URL=%s\n' \
      "${CORNTCHAP_SERVER:-}" "${CORNTCHAP_POOL:-}" "${WORKER_ID:-}" "${WORKER_LLM_BASE_URL:-}" "${WORKER_MODEL:-}" \
      "${WORKER_REPO:-}" "${WORKER_BRANCH:-}" "${WORKER_GIT_PUSH_URL:-}" ) > /run/corntchap-worker.prev
  while IFS='=' read -r k v; do
    case "$k" in
      SERVER) [ -n "$SERVER" ] || SERVER=$v ;;
      POOL) [ -n "$POOL" ] || POOL=$v ;;
      WORKER_ID) [ -n "$WORKER_ID" ] || WORKER_ID=$v ;;
      LLM_BASE_URL) [ -n "$LLM_BASE_URL" ] || LLM_BASE_URL=$v ;;
      MODEL) [ -n "$MODEL" ] || MODEL=$v ;;
      REPO) [ -n "$REPO" ] || REPO=$v ;;
      BRANCH) [ -n "$BRANCH" ] || BRANCH=$v ;;
      PUSH_URL) [ -n "$PUSH_URL" ] || PUSH_URL=$v ;;
    esac
  done < /run/corntchap-worker.prev
  rm -f /run/corntchap-worker.prev
fi
[ -n "$WORKER_ID" ] || WORKER_ID=$(hostname -s | tr '[:upper:]' '[:lower:]')

[ -n "$SERVER" ] || die "--server is required"
[ -n "$POOL" ] || die "--pool is required"
[ -n "$LLM_BASE_URL" ] || die "--llm-base-url is required"
[ -n "$MODEL" ] || die "--model is required"
[ -f "$ETC/llm.key" ] || [ -n "$LLM_KEY_FILE" ] || die "--llm-key-file is required"
[ -f "$ETC/pool.key" ] || [ -n "$POOL_KEY_FILE" ] || [ "$POOL_KEY_STDIN" = 1 ] || die "--pool-key-file (or --pool-key-stdin) is required"
[ -z "$POOL_KEY_FILE" ] || [ -r "$POOL_KEY_FILE" ] || die "cannot read $POOL_KEY_FILE"
[ -z "$LLM_KEY_FILE" ] || [ -r "$LLM_KEY_FILE" ] || die "cannot read $LLM_KEY_FILE"
[ -z "$GIT_CRED_FILE" ] || [ -r "$GIT_CRED_FILE" ] || die "cannot read $GIT_CRED_FILE"
case "$SERVER" in https://*|http://127.0.0.1*|http://localhost*) ;; *) die "--server must be https:// (or a loopback http:// for tests)" ;; esac
case "$REPO" in ''|https://*) ;; *) die "--repo must be an https:// URL" ;; esac
[[ "$WORKER_ID" =~ ^[a-z0-9][a-z0-9._-]{0,39}$ ]] || die "--worker-id must be lower-case letters, digits, . _ - (at most 40)"
[[ "$POOL" =~ ^[a-z0-9][a-z0-9._-]*$ ]] || die "--pool must be lower-case letters, digits, . _ -"
[[ "$CLI_VERSION" =~ ^v[0-9]+\.[0-9]+\.[0-9]+([-+.][0-9A-Za-z.-]+)?$ ]] || die "--cli-version must look like v0.3.0"
[[ "$OPENCODE_VERSION" =~ ^[0-9]+\.[0-9]+\.[0-9]+$ ]] || die "--opencode-version must look like 1.19.6"

# ---------------------------------------------------------------- packages and user
log "installing packages"
export DEBIAN_FRONTEND=noninteractive
apt-get update -qq
apt-get install -y -qq --no-install-recommends ca-certificates curl git jq tar gzip coreutils openssl util-linux >/dev/null

if ! id "$WORKER_USER" >/dev/null 2>&1; then
  log "creating user $WORKER_USER"
  useradd --system --home-dir "$HOME_DIR" --shell /usr/sbin/nologin --user-group "$WORKER_USER"
fi
install -d -m 0750 -o root -g "$WORKER_USER" "$ETC"
install -d -m 0755 -o "$WORKER_USER" -g "$WORKER_USER" "$STATE"
install -d -m 0700 -o "$WORKER_USER" -g "$WORKER_USER" "$CFG" "$HOME_DIR"
install -d -m 0755 -o "$WORKER_USER" -g "$WORKER_USER" "$WORKSPACE"

# ---------------------------------------------------------------- corntchap-cli
have_cli=""
if [ -x "$CLI_BIN" ]; then
  have_cli=$("$CLI_BIN" --version 2>/dev/null | awk '{print $NF}' || true)
fi
if [ "v${have_cli#v}" != "$CLI_VERSION" ]; then
  log "installing corntchap-cli $CLI_VERSION"
  tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
  curl -fsSL "https://github.com/$REPO_SLUG/releases/download/$CLI_VERSION/install.sh" -o "$tmp/install.sh"
  VERSION=$CLI_VERSION INSTALL_DIR=/usr/local/bin sh "$tmp/install.sh"
else
  log "corntchap-cli $CLI_VERSION already installed"
fi

# ---------------------------------------------------------------- OpenCode (npm platform tarball, no Node)
have_oc=""
[ -x "$OPENCODE_DIR/opencode-$OPENCODE_VERSION" ] && have_oc=1
if [ -z "$have_oc" ]; then
  case "$(uname -m)" in
    x86_64|amd64)
      # the plain build needs AVX2; the baseline one runs anywhere
      if grep -qw avx2 /proc/cpuinfo; then pkg=opencode-linux-x64; else pkg=opencode-linux-x64-baseline; fi ;;
    aarch64|arm64) pkg=opencode-linux-arm64 ;;
    *) die "unsupported architecture $(uname -m)" ;;
  esac
  log "installing $pkg $OPENCODE_VERSION"
  tmp=$(mktemp -d); trap 'rm -rf "$tmp"' EXIT
  meta=$(curl -fsSL "https://registry.npmjs.org/$pkg/$OPENCODE_VERSION") || die "registry has no $pkg $OPENCODE_VERSION"
  tarball=$(jq -er '.dist.tarball' <<<"$meta")
  integrity=$(jq -er '.dist.integrity' <<<"$meta")
  case "$integrity" in sha512-*) ;; *) die "registry gave no sha512 integrity for $pkg" ;; esac
  case "$tarball" in https://registry.npmjs.org/*) ;; *) die "unexpected tarball host: $tarball" ;; esac
  curl -fsSL "$tarball" -o "$tmp/oc.tgz"
  got=$(openssl dgst -sha512 -binary "$tmp/oc.tgz" | openssl base64 -A)
  [ "sha512-$got" = "$integrity" ] || die "sha512 mismatch for $pkg $OPENCODE_VERSION (registry says $integrity, got sha512-$got)"
  echo "sha512 ok"
  tar -xzf "$tmp/oc.tgz" -C "$tmp" package/bin/opencode
  install -d -m 0755 "$OPENCODE_DIR"
  install -m 0755 "$tmp/package/bin/opencode" "$OPENCODE_DIR/opencode-$OPENCODE_VERSION"
else
  log "OpenCode $OPENCODE_VERSION already installed"
fi
ln -sfn "$OPENCODE_DIR/opencode-$OPENCODE_VERSION" "$OPENCODE_BIN"

# ---------------------------------------------------------------- secrets and env files
if [ -n "$POOL_KEY_FILE" ]; then
  install -m 0600 -o root -g root "$POOL_KEY_FILE" "$ETC/pool.key"
elif [ "$POOL_KEY_STDIN" = 1 ]; then
  ( umask 077; cat > "$ETC/pool.key" ); chown root:root "$ETC/pool.key"; chmod 0600 "$ETC/pool.key"
fi
[ -s "$ETC/pool.key" ] || die "$ETC/pool.key is empty"
[ -z "$LLM_KEY_FILE" ] || install -m 0640 -o root -g "$WORKER_USER" "$LLM_KEY_FILE" "$ETC/llm.key"

if [ ! -s "$ETC/opencode.env" ]; then
  ( umask 077; printf 'OPENCODE_SERVER_PASSWORD=%s\n' "$(openssl rand -hex 24)" > "$ETC/opencode.env" )
fi
chown root:"$WORKER_USER" "$ETC/opencode.env"; chmod 0640 "$ETC/opencode.env"

TARGET_DIR=$WORKSPACE
repo_name=""
if [ -n "$REPO" ]; then
  repo_name=$(basename "${REPO%/}"); repo_name=${repo_name%.git}
  [[ "$repo_name" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ ]] || die "cannot derive a folder name from $REPO"
  TARGET_DIR=$WORKSPACE/$repo_name
fi

# values are single-quoted: systemd EnvironmentFile and `. file` both accept that; reject quotes inside
for v in "$SERVER" "$POOL" "$WORKER_ID" "$LLM_BASE_URL" "$MODEL" "$REPO" "$BRANCH" "$PUSH_URL"; do
  case "$v" in *\'*|*$'\n'*) die "values may not contain quotes or newlines: $v" ;; esac
done
{
  echo "# written by setup-ubuntu.sh; edit and run 'systemctl restart corntchap-opencode corntchap-relay'"
  echo "CORNTCHAP_SERVER='$SERVER'"
  echo "CORNTCHAP_POOL='$POOL'"
  echo "CORNTCHAP_POOL_KEY_FILE='$ETC/pool.key'"
  echo "CORNTCHAP_CONFIG_DIR='$CFG'"
  echo "WORKER_ID='$WORKER_ID'"
  echo "WORKER_MODE='systemd'"
  echo "WORKER_RUNTIME='opencode'"
  echo "WORKER_LLM_BASE_URL='$LLM_BASE_URL'"
  echo "WORKER_LLM_API_KEY_FILE='$ETC/llm.key'"
  echo "WORKER_MODEL='$MODEL'"
  echo "WORKER_REPO='$REPO'"
  echo "WORKER_BRANCH='$BRANCH'"
  echo "WORKER_GIT_PUSH_URL='$PUSH_URL'"
} > "$ETC/worker.env.new"
chown root:"$WORKER_USER" "$ETC/worker.env.new"; chmod 0640 "$ETC/worker.env.new"
mv -f "$ETC/worker.env.new" "$ETC/worker.env"

# ---------------------------------------------------------------- stop services while we touch credentials
systemctl stop corntchap-relay.service corntchap-opencode.service 2>/dev/null || true

# ---------------------------------------------------------------- mint (as root: only root may read pool.key)
mint_flags=(--pool "$POOL" --key "$ETC/pool.key" --worker "$WORKER_ID" --dir "$CFG"
  --opencode-url "http://127.0.0.1:$OPENCODE_PORT" --opencode-password-env OPENCODE_SERVER_PASSWORD
  --model "$MODEL" --llm-base-url-env WORKER_LLM_BASE_URL --llm-key-file "$ETC/llm.key")
if [ -s "$CFG/worker.json" ] && [ "$REMINT" = 0 ]; then
  log "already minted (worker.json exists); keeping the tokens. Use --remint to rotate them."
  # regenerate only opencode.json (model / LLM settings may have changed)
  # shellcheck source=/dev/null
  ( set -a; . "$ETC/worker.env"; . "$ETC/opencode.env"; set +a
    "$CLI_BIN" worker opencode-config --dir "$CFG" --opencode-url "http://127.0.0.1:$OPENCODE_PORT" \
      --opencode-password-env OPENCODE_SERVER_PASSWORD --model "$MODEL" \
      --llm-base-url-env WORKER_LLM_BASE_URL --llm-key-file "$ETC/llm.key" )
else
  log "minting worker $WORKER_ID in pool $POOL"
  set +e
  # shellcheck source=/dev/null
  ( set -a; . "$ETC/worker.env"; . "$ETC/opencode.env"; set +a
    "$CLI_BIN" worker mint "${mint_flags[@]}" --force )
  rc=$?
  set -e
  case $rc in
    0) ;;
    2) die "worker mint: usage error (exit 2; see the message above)" ;;
    3) die "worker mint: the server refused the pool key / signature (exit 3); check --pool, the key and the clock" ;;
    4) die "worker mint: the pool is full (exit 4); raise max_workers or retire a worker" ;;
    *) die "worker mint failed (exit $rc)" ;;
  esac
fi
chown -R "$WORKER_USER:$WORKER_USER" "$CFG"
find "$CFG" -type f -exec chmod 0600 {} +
chmod 0700 "$CFG"

# ---------------------------------------------------------------- git
as_worker() { runuser -u "$WORKER_USER" -- env HOME="$HOME_DIR" "$@"; }
if [ -n "$REPO" ]; then
  log "git setup"
  as_worker git config --global fetch.uriprotocols https
  as_worker git config --global --replace-all credential.helper store
  as_worker git config --global user.name "corntchap worker $WORKER_ID"
  as_worker git config --global user.email "worker-$WORKER_ID@localhost"
  if [ -n "$GIT_CRED_FILE" ]; then
    install -m 0600 -o "$WORKER_USER" -g "$WORKER_USER" "$GIT_CRED_FILE" "$HOME_DIR/.git-credentials"
  fi
  if [ ! -d "$TARGET_DIR/.git" ]; then
    log "cloning $REPO"
    clone_args=()
    [ -z "$BRANCH" ] || clone_args+=(--branch "$BRANCH")
    as_worker env GIT_TERMINAL_PROMPT=0 git clone "${clone_args[@]}" -- "$REPO" "$TARGET_DIR"
  else
    log "repository already cloned"
  fi
  [ -z "$PUSH_URL" ] || as_worker git -C "$TARGET_DIR" remote set-url --push origin "$PUSH_URL"
fi

# ---------------------------------------------------------------- systemd units
log "writing systemd units"
cat > "$UNIT_DIR/corntchap-opencode.service" <<EOF
[Unit]
Description=corntchap worker: OpenCode server
After=network-online.target
Wants=network-online.target

[Service]
Type=simple
User=$WORKER_USER
Group=$WORKER_USER
WorkingDirectory=$TARGET_DIR
EnvironmentFile=$ETC/worker.env
EnvironmentFile=$ETC/opencode.env
Environment=HOME=$HOME_DIR
Environment=XDG_CONFIG_HOME=$HOME_DIR/.config
Environment=XDG_DATA_HOME=$HOME_DIR/.local/share
Environment=XDG_STATE_HOME=$HOME_DIR/.local/state
Environment=XDG_CACHE_HOME=$HOME_DIR/.cache
Environment=OPENCODE_CONFIG=$CFG/opencode.json
ExecStart=$OPENCODE_BIN serve --hostname 127.0.0.1 --port $OPENCODE_PORT
Restart=always
RestartSec=3
# hardening: the agent may write only under the state directory
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=$STATE
PrivateTmp=yes
PrivateDevices=yes
ProtectHome=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
ProtectClock=yes
ProtectHostname=yes
RestrictNamespaces=yes
RestrictSUIDSGID=yes
RestrictRealtime=yes
LockPersonality=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
SystemCallArchitectures=native
CapabilityBoundingSet=
AmbientCapabilities=
UMask=0077

[Install]
WantedBy=multi-user.target
EOF

cat > "$UNIT_DIR/corntchap-relay.service" <<EOF
[Unit]
Description=corntchap worker: relay (fire)
After=network-online.target corntchap-opencode.service
Wants=network-online.target
Requires=corntchap-opencode.service

[Service]
Type=simple
User=$WORKER_USER
Group=$WORKER_USER
WorkingDirectory=$TARGET_DIR
EnvironmentFile=$ETC/worker.env
EnvironmentFile=$ETC/opencode.env
Environment=HOME=$HOME_DIR
Environment=CORNTCHAP_CONFIG_DIR=$CFG
# This worker's station: a new OpenCode session, or the one a restart left (reused while OpenCode still
# has it), registered for the cook in credentials.toml and bound to this fire. Waits for OpenCode to answer
# (exit 5 when it never does; systemd retries the unit).
TimeoutStartSec=180
ExecStartPre=$CLI_BIN station add --runtime opencode --new-session --wait-opencode 2m --dir $TARGET_DIR
ExecStart=$CLI_BIN fire
Restart=always
RestartSec=5
NoNewPrivileges=yes
ProtectSystem=strict
ReadWritePaths=$STATE
PrivateTmp=yes
PrivateDevices=yes
ProtectHome=yes
ProtectKernelTunables=yes
ProtectKernelModules=yes
ProtectKernelLogs=yes
ProtectControlGroups=yes
RestrictNamespaces=yes
RestrictSUIDSGID=yes
LockPersonality=yes
RestrictAddressFamilies=AF_INET AF_INET6 AF_UNIX
SystemCallArchitectures=native
CapabilityBoundingSet=
UMask=0077

[Install]
WantedBy=multi-user.target
EOF
chmod 0644 "$UNIT_DIR"/corntchap-opencode.service "$UNIT_DIR"/corntchap-relay.service

systemctl daemon-reload
systemctl enable corntchap-opencode.service corntchap-relay.service >/dev/null 2>&1
if [ "$NO_START" = 1 ]; then
  log "enabled, not started (--no-start)"
else
  log "starting services"
  systemctl restart corntchap-opencode.service corntchap-relay.service
  sleep 2
  systemctl --no-pager --lines=0 status corntchap-opencode.service corntchap-relay.service || true
fi
log "done. logs: journalctl -u corntchap-opencode -u corntchap-relay -f"
