# Plan: workers (roadmap §1)

Status: planned, paused for the knowledge graph. Versions were checked on 2026-12-08; check them again before building.

## Decisions (taken)

- **Unbound stations and relay targets:** unbound means the fires of the cook's bound relay targets, else every *non-dedicated* fire of its owner. A worker's own fire is **dedicated** (it has a `workers` row): it gets only wakes whose `fires` list it, no broadcast and no broadcast replay, so its token (which the agent can read) never carries the owner's other sessions. A station binds itself to the fire after that fire's first successful run, but only if the cook has a relay target bound to that fire or a recent wake naming the station was routed to it (listing the fire, or broadcast to a non-dedicated one); the first such fire wins. The console warns "unbound".
- **Minting:** a pool keypair (Ed25519, PKCS#8). The server keeps the public key. Requests are signed with `Authorization: CT-Ed25519 pool=,ts=,nonce=,sig=` over `"corntchap-worker-v1\n{METHOD}\n{host}\n{path}\n{pool}\n{ts}\n{nonce}\n{hex(sha256(body))}"` (`host`: the server identity, see the contract below), with a ±300 s window and a single-use nonce.
- **Pool scope:** one pot per pool. Re-minting rotates the tokens, which shuts out any duplicate instance.
- **Container image:**
  - It builds the CLI from source (multi-stage).
  - Base `node:26.14.0-trixie-slim`, pinned by digest.
  - `opencode-ai` 1.19.6; `@openai/codex` 0.174.0 and `@anthropic-ai/claude-code` 2.1.337 are optional.
- **Compose identity:** each replica takes a flock slot on the shared volume (local driver only).
- **k8s:** a StatefulSet; the worker id is the pod ordinal. Only a `mint` init container (root, mints as uid 10003 with the key on stdin) mounts the pool key. The pod then runs two containers: `opencode` (uid 10001) and `relay` (uid 10002), no `fsGroup`.
- **Who can read what (H1/H2):** the agent's user reads `cook.token` (a separate token bound to the pot: it works on `<server>/mcp/<POT>` only, not on REST or another pot; the unscoped cook token is in the relay's `credentials.toml`), the LLM key and its own home and workspace, never the fire token: `credentials.toml` (both tokens), `config.toml` and `worker.json` are in a directory owned by the relay user (`relay` 10002 in the container, `corntchap-relay` on Ubuntu). The relay reaches OpenCode on 127.0.0.1:4096 with the server password. Root only creates directories, copies files and chowns leaf files, refusing any path that is a symlink, and never runs the CLI over a path the agent can write (`/state`, `/workspace` and `/var/lib/corntchap-worker` are root-owned; `worker mint` runs as a mint user).
- **Lifecycle and publishing:**
  - Scaling down leaves dark cooks; `worker retire` removes them.
  - The image is pushed on `v*` releases only.
  - Pools have no console UI in S1.
- **Ubuntu:** OpenCode is installed from the npm platform tarball, checked against its registry sha512 (no Node).

## 1a. Server: one station, one fire

- **Migration `0046_fire_routing_workers.sql`** (0044 and 0045 went to the code graph):
  - `stations.fire_id`, `wake_targets.fire_id` (FK to principals, on delete set null);
  - tables `worker_pools` (name, owner, team, pot, agent_kind, name_prefix, max_workers, max_leases, public_key bytea(32), disabled_at), `workers` (pool, worker, cook_id, fire_id) and `worker_mint_nonces`.
- **Routing:** `stations::wake_fires(agent, station)` finds where a wake goes:
  1. the station's fire;
  2. otherwise the fires of all its relay targets, if every target has one;
  3. otherwise `None`, which broadcasts.

  Wake payloads carry `fires` and `station.fire`. `stream::relay_stream` filters with `payload->'fires' @> [relay.id]` when `fires` is an array, and replay is filtered the same way. `pick_for_wake` prefers a lit fire. `questions::wake` follows the same rules.
- **Run reports:** `RunReport.station`. A successful run (exit 0) adopts an unbound station of the same owner, when the cook has a relay target bound to the reporting fire or a recent wake that named the station was routed to it. A dedicated fire reports runs only for cooks with a relay target bound to it.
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
- **Services:** units `corntchap-opencode` (user `corntchap-worker`, `opencode serve` on 127.0.0.1:4096, hardened) and `corntchap-relay` (user `corntchap-relay`) (`ExecStartPre` = `station add --new-session`; `ExecStart` = `corntchap-cli fire`).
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

## Contract as built (1a)

- **Signing:** header `Authorization: CT-Ed25519 pool=<name>,ts=<unix s>,nonce=<8-64 chars of A-Za-z0-9-_.~>,sig=<base64url, no padding, of the 64-byte signature>` (standard base64 and padding are accepted too). `host` in the signed string is the lower-cased host of the server URL, with the port when it is not the scheme's default (the server uses `PUBLIC_URL`, the client `CORNTCHAP_SERVER`); `path` is the request path relative to the API root, without the query: `/workers/mint` (so a proxy prefix in front of `/api/v1` changes nothing). A pool-signed mint needs the pool's owner to be an enabled user still in the pool's team (403). `worker mint --key -` reads the key from standard input (`/dev/fd/N` paths work too), so an installer can run the CLI as an unprivileged user and pass the key on an inherited descriptor. Every failure of a signed request (unknown pool, bad signature, stale `ts`, reused nonce) is a bare 401; a disabled pool is 403; a full pool 409.
- **Pool public key** (`public_key` of `POST /worker-pools`): the 32 raw bytes in base64 (either alphabet) or hex, or its SPKI DER in base64, or a `BEGIN PUBLIC KEY` PEM.
- **`POST /api/v1/workers/mint`** answers `{pool, worker, cook, cook_token, mcp_token, fire, fire_token, target, team, pot, agent_kind, max_leases, created}`. Pool-signed body: `{"worker": "3"}` (worker id: lower-case letters, digits, `.`, `_`, `-`, at most 40; cook = `name_prefix` + worker, fire = cook + `-fire`). Person (bearer) body: `{"pool": "farm", "worker": "3"}` for a pool they own, or `{"team", "pot", "name", "agent_kind"?, "max_leases"?}` for a worker with no pool (cook = `name`, fire = `name-fire`). `mcp_token` is a second token of the cook with `tokens.pot_id` = the pot: the agent's MCP bearer (the CLI writes it to `cook.token`); `cook_token` is unscoped (REST: `station add`). Minting again rotates all three (`created: false`).
- **`POST /api/v1/workers/retire`**: same two callers; bodies `{"worker": "3"}` (signed), `{"pool", "worker"}` or `{"name"}` (person). Answers `{retired, worker, cook, fire}`.
- **`GET /api/v1/workers[?pool=]`**: `[{pool, worker, cook, fire, fire_lit, last_seen_at, team, pot, owner, created_at, minted_at}]`. **`GET|POST /api/v1/worker-pools`**: `{name, team, pot, public_key, agent_kind?, name_prefix?, max_workers?, max_leases?}`; **`DELETE /api/v1/worker-pools/{name}[?force=true]`** (409 while it has workers unless forced).
- **`GET /api/v1/relay/me`** (a fire's token): `{id, name, owner}`; `id` is what `fires` in a wake lists.
- **Fire routing:** `POST /api/v1/stations` takes `fire` (name); `POST /api/v1/stations/{id}/fire` takes `{"fire": "name"}` (no fire: unbind); `POST /api/v1/agents/{cook}/wake-targets` takes `fire`; stations and wake targets show `fire` (name), stations also `fire_lit`. `POST /api/v1/relay/runs` takes `station` and answers `{ok, adopted}`. The SSE `wake` data has `station.fire` (fire id or null); the stored wake event has `fires` (array of fire ids, or null for every fire).

## Test vector

For the signer of the CLI and the container scripts (also in `crates/server/tests/workers.rs`, checked against the `cryptography` Python package):

```
private key (seed, hex)  000102030405060708090a0b0c0d0e0f101112131415161718191a1b1c1d1e1f
public key (hex)         03a107bff3ce10be1d70dd18e74bc09967e4d6309ba50d5f1ddc8664125531b8
method / host / path     POST corn.example.com /workers/mint
pool / ts / nonce        farm / 1700000000 / n0nce-abc123
body                     {"worker":"3"}
sha256(body) (hex)       c42e574057cff1aad8ee6273ac719a6c5c70cf6e338516300eeeaf34da7819b0
signed string            "corntchap-worker-v1\nPOST\ncorn.example.com\n/workers/mint\nfarm\n1700000000\nn0nce-abc123\nc42e574057cff1aad8ee6273ac719a6c5c70cf6e338516300eeeaf34da7819b0"
signature (hex)          ecdcf6e65b13b7aab6b5e3230ebc91ac8e9aa2c7fd99b1b858724957823661aa92d85e264b28855200f2b7228508800bba4731bbfd065ad15f1366872a88fb04
signature (base64url)    7Nz25lsTt6q2teMjDryRrI6aosf9mbG4WHJJV4I2YaqS2F4mSyiFUgDytyKFCIALukcxu_0GWtFfE2aHKoj7BA
```

The signed string has real newlines (`\n` above) and no trailing newline. Ed25519 is deterministic, so the signature is fixed.

## Order

Do 1a, 1b, 2 and 3 in parallel on the contract above. Merge 1a, then 1b, then 2 and 3. Release v0.3.0.
