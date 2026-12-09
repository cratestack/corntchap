# Worker image

A corntchap worker in a container: OpenCode (`127.0.0.1:4096`) and the corntchap relay (`corntchap-cli fire`) as
uid 10001 under tini. Design: `docs/plans/workers.md`. On a plain Ubuntu host use `scripts/worker/setup-ubuntu.sh`.

| File | What |
|---|---|
| `Containerfile` | multi-stage: `corntchap-cli` from source (pinned Rust image), then `node:26.14.0-trixie-slim` (pinned by digest) + `opencode-ai`; optional `--build-arg INSTALL_CODEX=1` / `INSTALL_CLAUDE_CODE=1` |
| `entrypoint.sh`, `register.sh` | identity (`WORKER_ID` / hostname ordinal / flock slot), mint as root, drop to uid 10001 with `setpriv`, git setup, run |
| `compose.yaml` | `deploy.replicas`, file secrets, `state` + `workspace` volumes |
| `helm/values.yaml` | bjw-s app-template 5.3.0: StatefulSet, `mint` init container, PVC templates |
| `smoke.sh` | the CI smoke test |

Build from the repository root (CI uses buildah, native per architecture):

```sh
buildah build -f deploy/worker/Containerfile --ignorefile deploy/worker/Containerfile.dockerignore -t corntchap-worker .
# docker: docker build -f deploy/worker/Containerfile -t corntchap-worker .   (picks up Containerfile.dockerignore)
```

## Environment

`CORNTCHAP_SERVER`, `CORNTCHAP_POOL`, `CORNTCHAP_POOL_KEY_FILE` (root-readable; only the mint step reads it),
`WORKER_ID`, `WORKER_ID_FROM` (`hostname` | `hostname-ordinal` | `slots`), `WORKER_SLOTS`, `WORKER_MODE`
(`all` default: mint then run; `mint`: mint and exit; `run`: no pool key, from minted state), `WORKER_RUNTIME`
(`opencode`), `WORKER_REPO` (https), `WORKER_BRANCH`, `WORKER_GIT_PUSH_URL`, `WORKER_GIT_CREDENTIALS_FILE`
(credential-store lines), `WORKER_LLM_BASE_URL`, `WORKER_LLM_API_KEY_FILE`, `WORKER_MODEL`.
Per worker the state lives in `/state/workers/<id>` and the checkout in `/workspace/<id>/<repo>`. Worker ids are
lower-case letters, digits, `.`, `_` and `-` (the hostname is lower-cased). The entrypoint runs `worker mint`, then
`opencode serve`, `station add --runtime opencode --new-session --wait-opencode 2m` (a restart reuses the session
that `/state` still has) and `corntchap-cli fire`; a failing step ends the container with its exit code (5: OpenCode).

## Compose

```sh
cd deploy/worker
cp /path/to/pool.key pool.key; cp /path/to/llm.key llm.key; touch git-credentials   # an empty file means no git login
CORNTCHAP_SERVER=https://corn.example.com CORNTCHAP_POOL=build \
WORKER_LLM_BASE_URL=https://llm.example.com/v1 WORKER_MODEL=qwen3-coder WORKER_REPLICAS=3 docker compose up -d
```

Each replica takes the first free flock slot (1..`WORKER_SLOTS`, default 8) on the shared `state` volume as its worker
id, so stay on the local volume driver and keep one compose project per pool. A restarted container gets its slot
back. Each start re-mints (rotates the tokens), which shuts out any duplicate holding the same id.

## Kubernetes

See the header of `helm/values.yaml`: create the three secrets, then `helm upgrade --install` the app-template
chart. The worker id is the pod ordinal. Only the `mint` init container mounts the pool key.

Scaling down leaves dark cooks; remove them with `corntchap-cli worker retire`.

## Smoke test

`IMAGE=... BIN_DIR=target/debug deploy/worker/smoke.sh` needs Postgres with pgvector (`TEST_DATABASE_ADMIN_URL`), a
built `corntchap` and `corntchap-cli`, and podman (or `RUNTIME=docker`). It checks that the container's fire lights up,
its station is bound to that fire, and a wake for the worker's cook reaches it and not a decoy fire (a second fire
with a target for the same cook).
