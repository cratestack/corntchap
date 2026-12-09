# Worker on Ubuntu

`setup-ubuntu.sh` turns an Ubuntu 24.04+ host into a corntchap worker: OpenCode on `127.0.0.1:4096` plus the
corntchap relay (`corntchap-cli fire`), two hardened systemd services run as the user `corntchap-worker`.
Design: `docs/plans/workers.md`. Containers and Kubernetes: `deploy/worker/`.

## Install

```sh
sudo ./setup-ubuntu.sh \
  --server https://corn.example.com --pool build --pool-key-file ./pool.key \
  --llm-base-url https://llm.example.com/v1 --llm-key-file ./llm.key --model qwen3-coder \
  --repo https://github.com/acme/app.git --git-credentials-file ./git-credentials
```

Create the pool and its key first (`corntchap-cli worker keygen`, `corntchap-cli worker pool add`). The pool is bound
to one pot. `--git-credentials-file` holds git credential-store lines (`https://user:token@github.com`). The
script clones over https only (`fetch.uriprotocols https`).

Re-running is safe: it keeps the minted tokens (use `--remint` to rotate them, which shuts out any duplicate
instance), reinstalls only what changed, rewrites the units and restarts the services. Flags you leave out are
read back from `/etc/corntchap-worker/worker.env`.

## Layout

| Path | Mode | What |
|---|---|---|
| `/etc/corntchap-worker/pool.key` | 0600 root | pool private key; only the root-run `worker mint` reads it |
| `/etc/corntchap-worker/llm.key` | 0640 root:corntchap-worker | LLM API key, read by OpenCode via `{file:...}` |
| `/etc/corntchap-worker/worker.env` | 0640 | `CORNTCHAP_*` and `WORKER_*` settings |
| `/etc/corntchap-worker/opencode.env` | 0640 | `OPENCODE_SERVER_PASSWORD` (generated) |
| `/var/lib/corntchap-worker/config` | 0700 | `credentials.toml`, `cook.token`, `config.toml`, `worker.json`, `opencode.json` (0600) |
| `/var/lib/corntchap-worker/workspace` | | the clone (`<repo name>/`) |
| `/usr/local/bin/{corntchap-cli,opencode}` | | CLI via the release `install.sh` (default `v0.3.0`); OpenCode from the npm platform tarball, sha512 checked against the registry (no Node) |

Services: `corntchap-opencode` and `corntchap-relay` (its `ExecStartPre` registers the worker's station:
`station add --runtime opencode --new-session --wait-opencode 2m`). On every restart that reuses the station's OpenCode
session while OpenCode still has it, and creates a new one only when it does not. The station is the cook's own
(`credentials.toml` holds the cook token) and bound to the worker's fire, so its wakes reach only this worker.

```sh
journalctl -u corntchap-opencode -u corntchap-relay -f
corntchap-cli fire doctor          # run with CORNTCHAP_CONFIG_DIR=/var/lib/corntchap-worker/config as the worker user
```

## Uninstall

```sh
sudo ./setup-ubuntu.sh --uninstall                       # stop and remove the units
sudo ./setup-ubuntu.sh --uninstall --retire              # also retire the worker (cook, fire) server-side first
sudo ./setup-ubuntu.sh --uninstall --retire --purge      # and delete the user, /etc and /var/lib state, OpenCode
```

Scaling down without `--retire` leaves a dark cook; `corntchap-cli worker retire` removes it later.

## CLI used

`worker mint --pool --key --worker --dir --opencode-url --opencode-password-env --model --llm-base-url-env
--llm-key-file --force` (exit 0 ok, 2 usage, 3 auth, 4 pool full), `worker opencode-config` (same
`--dir/--opencode-url/--opencode-password-env/--model/--llm-*` flags; rewrites `opencode.json` and `config.toml`,
keeps the tokens), `worker retire --pool --key --worker`,
`station add --runtime opencode --new-session --wait-opencode 2m --dir` (exit 5: OpenCode never answered).
Worker ids and pool names are lower-case letters, digits, `.`, `_` and `-` (at most 40); the default id is the
lower-cased short host name.
