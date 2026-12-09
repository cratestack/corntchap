# Plan: workers (roadmap §1)

Status: planned, paused for the knowledge graph. Versions were checked on 2026-12-08; check them again before building.

## Decisions (taken)

- **Unbound stations and relay targets:** they still go to every fire of the owner. A station binds itself to the fire after that fire's first successful run, and the console warns "any fire".
- **Minting:** a pool keypair (Ed25519, PKCS#8). The server keeps the public key. Requests are signed with `Authorization: CT-Ed25519 pool=,ts=,nonce=,sig=` over `"corntchap-worker-v1\n{METHOD}\n{path}\n{pool}\n{ts}\n{nonce}\n{hex(sha256(body))}"`, with a ±300 s window and a single-use nonce.
- **Pool scope:** one pot per pool. Re-minting rotates the tokens, which shuts out any duplicate instance.
- **Container image:**
  - It builds the CLI from source (multi-stage).
  - Base `node:26.14.0-trixie-slim`, pinned by digest.
  - `opencode-ai` 1.19.6; `@openai/codex` 0.174.0 and `@anthropic-ai/claude-code` 2.1.337 are optional.
- **Compose identity:** each replica takes a flock slot on the shared volume (local driver only).
- **k8s:** a StatefulSet; the worker id is the pod ordinal. Only a `mint` init container mounts the pool key.
- **Lifecycle and publishing:**
  - Scaling down leaves dark cooks; `worker retire` removes them.
  - The image is pushed on `v*` releases only.
  - Pools have no console UI in S1.
- **Ubuntu:** OpenCode is installed from the npm platform tarball, checked against its registry sha512 (no Node).

## 1a. Server: one station, one fire

- **Migration `0044_fire_routing_workers.sql`:**
  - `stations.fire_id`, `wake_targets.fire_id` (FK to principals, on delete set null);
  - tables `worker_pools` (name, owner, team, pot, agent_kind, name_prefix, max_workers, max_leases, public_key bytea(32), disabled_at), `workers` (pool, worker, cook_id, fire_id) and `worker_mint_nonces`.
- **Routing:** `stations::wake_fires(agent, station)` finds where a wake goes:
  1. the station's fire;
  2. otherwise the fires of all its relay targets, if every target has one;
  3. otherwise `None`, which broadcasts.

  Wake payloads carry `fires` and `station.fire`. `stream::relay_stream` filters with `payload->'fires' @> [relay.id]` when `fires` is an array, and replay is filtered the same way. `pick_for_wake` prefers a lit fire. `questions::wake` follows the same rules.
- **Run reports:** `RunReport.station`. A successful run (exit 0) adopts an unbound station of the same owner.
- **Fire checks:** `stations::fire_of(owner, name)` requires kind relay, the same owner and not disabled. `NewStation.fire`, `adminAddWakeTarget(fire)`, the `stationPage` fire filter, `STATION_JSON` gets fire and fire_lit, and `wokenBy` takes the bound station or target into account.
- **`workers.rs`:**
  - `mint` (pool or person auth) runs in one transaction: ensure the cook and the fire, team membership, one relay target bound to the fire, rotated tokens, the `workers` row and a `worker.minted` event.
  - REST: `POST /workers/mint`, `POST /workers/retire`, `GET /workers`, `GET|POST|DELETE /worker-pools`, `GET /relay/me`, `POST /stations/{id}/fire`.
  - MCP: `create_worker_pool`, `list_worker_pools`, `delete_worker_pool`, `list_workers`, `set_station_fire`.
- **Tests:** `tests/fire_routing.rs` (9 cases: only its fire, legacy broadcast, target fire, message wakes, owner check, delete unbinds, lit preferred, adoption, wokenBy) and `tests/workers.rs` (pool rules, idempotent mint and rotation, bad sig/stale ts/replay, max, disabled, person mode, retire).

## 1b. CLI and console

- **`worker` commands:**
  - `worker keygen` and `worker pool add|ls|rm`.
  - `worker mint (--pool --key --worker | --team --pot --name) [--dir --opencode-url --opencode-password-env --model --llm-base-url-env --llm-key-file] [--force --json]`. It writes `credentials.toml`, `cook.token`, `config.toml` (one `[[target]]`), `worker.json` and `opencode.json`, all 0600. Exit codes: 0 ok, 2 usage, 3 auth, 4 pool full, 5 OpenCode.
  - `worker opencode-config`, `worker ls` and `worker retire`.
- **Stations:**
  - `station add`: the cook defaults to self with a cook token; `--fire` defaults to the local fire (`GET /relay/me`); `--new-session` uses `opencode::create_session` (v1 `POST /session?directory=`, v2 `POST /api/session`); `--wait-opencode`.
  - `station bind`.
- **Relay:** logs `connected as fire <name>`. `fire doctor` lists bound and unbound stations.
- **Console:** fire chip on stations, the fire page lists its stations, fire picker for relay targets.

## 2. `scripts/worker/setup-ubuntu.sh`

- **Identity and paths:**
  - User `corntchap-worker`.
  - `/etc/corntchap-worker/{worker.env, llm.key, pool.key (root 0600), opencode.env}`.
  - State in `/var/lib/corntchap-worker/{config, workspace}`.
- **Install:** the CLI via `install.sh`; OpenCode from the npm tarball with sha512 checked.
- **Setup:** `worker mint` as root, then a git clone with the credential store and `fetch.uriprotocols https`.
- **Services:** units `corntchap-opencode` (`opencode serve` on 127.0.0.1:4096, hardened) and `corntchap-relay` (`ExecStartPre` = `station add --new-session`; `ExecStart` = `corntchap-cli fire`).
- **Uninstall:** `--uninstall [--retire] [--purge]`.
- **OpenCode config:** `opencode.json` declares an openai-compatible provider `{env:WORKER_LLM_BASE_URL}` / `{file:llm.key}`, and an MCP remote `<server>/mcp/<POT>` with `Bearer {file:cook.token}`.

## 3. `deploy/worker/` and CI

- **Files:** Containerfile, entrypoint.sh, register.sh (identity, mint, git_setup), compose.yaml (`deploy.replicas`, secrets, volumes state and workspace), `helm/values.yaml` (app-template 5.3.0, StatefulSet, mint initContainer), smoke.sh.
- **Environment:** `CORNTCHAP_SERVER`, `CORNTCHAP_POOL`, `CORNTCHAP_POOL_KEY_FILE`, `WORKER_ID`, `WORKER_ID_FROM`, `WORKER_SLOTS`, `WORKER_MODE`, `WORKER_RUNTIME`, `WORKER_REPO`, `WORKER_BRANCH`, `WORKER_GIT_PUSH_URL`, `WORKER_GIT_CREDENTIALS_FILE`, `WORKER_LLM_BASE_URL`, `WORKER_LLM_API_KEY_FILE`, `WORKER_MODEL`.
- **CI** (`.github/workflows/worker-image.yml`, called from `worker-pr.yml` and `release.yml`):
  - lint: shellcheck, hadolint v2.16.1, `compose config`, `helm template`;
  - buildah native amd64/arm64;
  - a smoke run (server and Postgres, the container's fire lights up, the station is bound, the wake reaches only it and not a decoy fire);
  - a manifest push to ghcr on release.

## Order

Do 1a, 1b, 2 and 3 in parallel on the contract above. Merge 1a, then 1b, then 2 and 3. Release v0.3.0.
