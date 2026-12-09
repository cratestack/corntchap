# Deploying corntchap on Kubernetes

`deploy/k8s` is a kustomize base: a CloudNativePG `Cluster` (2 instances) with a daily `ScheduledBackup`,
a 2-replica `Deployment`, `Service` and an ingress-nginx `Ingress`.

Prerequisites:

- the [CloudNativePG operator](https://cloudnative-pg.io) (1.26 or newer, for CNPG-I plugin support) and ingress-nginx;
- cert-manager (required by the Barman Cloud plugin, which is installed through it, and optional otherwise for TLS);
- the [Barman Cloud plugin](https://cloudnative-pg.io/plugin-barman-cloud/) in the CNPG operator's namespace
  (usually `cnpg-system`), installed once per cluster: take the manifest from its
  [releases page](https://github.com/cloudnative-pg/plugin-barman-cloud/releases) and
  `kubectl apply -f manifest.yaml`. Skip it only if you remove the backup resources (see Configure).

## Configure

1. Replace `corntchap.example.com` in `deployment.yaml` (`PUBLIC_URL`, as `https://HOST`) and `ingress.yaml`.
2. Backups: `cluster.yaml` archives WAL and base backups through the Barman Cloud plugin; the `ObjectStore`
   `corntchap-backups` in the same file holds the S3 settings (`destinationPath`, secret `corntchap-backup-s3`,
   14-day retention). Edit it for your object store, or remove the `plugins` block, the `ObjectStore` and
   `scheduledbackup.yaml` (and its line in `kustomization.yaml`) if you do not want backups.
3. TLS: the Ingress expects cert-manager with a `letsencrypt` ClusterIssuer. Otherwise drop the annotation and
   create the `corntchap-tls` secret yourself.
4. Pin the image tag in `kustomization.yaml` (`images:`) to a release or `sha-<commit>`. Note: git release tags are
   `v0.1.0`, but the published image tags drop the `v` (`0.1.0`, `0.1`), so use `newTag: 0.1.0`, not `v0.1.0`.
   The image is multi-arch (amd64 and arm64).

## Code graph (kg-worker, pgvector, embeddings)

The code graph needs the `vector` extension and a separate indexer:

- `cluster.yaml` uses `ghcr.io/cloudnative-pg/postgresql:18.7-standard-trixie` (the `standard` images ship pgvector)
  and creates the extension for **new** clusters (`bootstrap.initdb.postInitApplicationSQL`).
- **Existing cluster:** the app owner is not a superuser, so create the extension once, before deploying this version
  (the migration's `create extension if not exists` then passes without privileges). The pods roll to the new image first:
  `kubectl apply -k deploy/k8s`, wait for the cluster to be healthy, then
  `kubectl cnpg psql corntchap-db -n corntchap -- -d corntchap -c 'create extension if not exists vector'`
  and only then let the new server version start (or roll it after this step).
- `kg-worker.yaml` is the indexer (same image, `args: ["kg-worker"]`, 1 replica, `emptyDir` work dir). `kustomization.yaml`
  patches `KG_WORKER=off` onto the server so it does not also index inline. **Recommended for any install with large
  repositories or many pots:** `KG_WORKER=inline` (the default, so a one-binary install still indexes) runs extraction on the
  API process's own CPU and disk; a separate worker keeps a huge or hostile repository from slowing the API.
- Embeddings are optional and **off by default**: `embeddings.yaml` (text-embeddings-inference with
  `Qwen/Qwen3-Embedding-0.6B`, Service `tei`) is a commented line in `kustomization.yaml`. To enable: uncomment it,
  and uncomment the `KG_EMBED_*` env in `kg-worker.yaml`. Add the **same** `KG_EMBED_URL`, `KG_EMBED_MODEL` and
  `KG_EMBED_DIMS` to the server too (query and memory embedding, e.g. via another patch): the model is required whenever the
  URL is set, and a server or worker whose model is not the deployment's active one refuses to start. To change the model
  later, set the new values everywhere and run `corntchap kg-reembed` once (it embeds every repository under the new model
  first, then switches, rebuilds and drops the old index). Without `KG_EMBED_URL` search runs without the vector lane.
- **Who reads a repository's graph:** each repository is indexed once for the whole instance, but a private repository's graph
  is readable only by the team of the first pot that added it (a public one, per an anonymous GitHub lookup at each index, by
  every pot that has it). Other teams' pots see its index as `no_access`; a super-admin shares it with the MCP tool
  `share_repo_index(repo_url, team)`.

| Variable | Default | Meaning |
|---|---|---|
| `KG_WORKER` | `inline` | `inline` indexes inside `serve`; `off` for the separate worker |
| `KG_WORKER_CONCURRENCY` | `1` | jobs at once per worker |
| `KG_WORK_DIR` | OS temp dir | where archives are streamed (an `emptyDir` in k8s) |
| `KG_MAX_ARCHIVE_MB` | `512` | archive size cap |
| `KG_MAX_UNPACKED_MB` | `2048` | total size an archive may unpack to (a gzip-bomb guard); more fails `too_large` |
| `KG_MAX_FILES` | `50000` | files indexed per repo |
| `KG_INDEX_TIMEOUT_MIN` | `30` | per-job timeout |
| `KG_IGNORE_GLOBS` | - | extra paths to skip |
| `KG_EXTRACT_PDFS` | `false` | index PDF text |
| `KG_POLL_MINUTES` | `30` | forge poll interval (the leader polls the longest-unpolled repositories, 500 a round) |
| `KG_ORPHAN_DAYS` | `7` | keep data of removed repos this long |
| `KG_EXACT_MAX` | `50000` | row cap for exact (non-approximate) vector search |
| `KG_EMBED_URL` | unset | OpenAI-compatible base, e.g. `http://tei/v1`; unset = no vector lane |
| `KG_EMBED_MODEL` | - | model name sent to the endpoint; required with `KG_EMBED_URL`, the same on server and worker |
| `KG_EMBED_DIMS` | - | sent as `dimensions` when the model allows it |
| `KG_EMBED_API_KEY_FILE` | unset | file holding an API key, if the endpoint needs one |
| `KG_EMBED_BATCH` | `32` | texts per request |
| `KG_EMBED_CONCURRENCY` | `2` | parallel requests |
| `KG_EMBED_MAX_CHARS` | `8000` | per-text truncation |
| `KG_EMBED_QUERY_PREFIX` | - | prefix for queries (Qwen3: `Instruct: Given a code search query, retrieve relevant code or documentation\nQuery: `) |
| `KG_LOCAL_REPOS` | unset | dev/tests: `norm_url=/path` pairs read from a local checkout |

## Files (optional)

Uploads (screenshots, logs, build artifacts, up to 1 GiB each) live in any S3-compatible store; RustFS is used in
development. Set `S3_ENDPOINT` (how the server reaches it), `S3_PUBLIC_ENDPOINT` (how browsers and agents reach it: the
presigned upload and download URLs point there; defaults to `S3_ENDPOINT`), `S3_BUCKET`, `S3_ACCESS_KEY`,
`S3_SECRET_KEY` (secret `corntchap-s3`), and optionally `S3_PREFIX` (put in front of every object key, e.g.
`corntchap/files/` for a bucket shared with other data; default the bucket root; `.` and `..` segments stop the
server), `S3_REGION` (default `us-east-1`), `S3_PATH_STYLE`
(default on; `0` for virtual-hosted buckets), `S3_CREATE_BUCKET=1` (create it on start), `FILES_MAX_BYTES` (default
1 GiB) and `FILES_INLINE_MAX_BYTES` (base64 uploads over MCP, default 5 MiB). Without `S3_ENDPOINT` the file tools
answer that uploads are not configured.

The prefix is part of each file's stored key, so changing `S3_PREFIX` only moves new uploads. To move old files too, copy
the objects under the new prefix, then `update files set storage_key = '<new prefix>' || storage_key` (strip the old
prefix first if there was one). The prefix keeps corntchap's own writes and deletes inside it, but it is not access
control: with a key that reaches the whole bucket, a leaked key reaches the rest of the bucket too. Where the store
supports it, limit the key to `<prefix>*` with a bucket policy.

Every file has a permanent link, `$PUBLIC_URL/files/PAY-F12/name`, that only works behind corntchap's login (bearer token
or console session); it redirects to a short-lived presigned URL. The bucket itself stays private. The console shows
image previews from `S3_PUBLIC_ENDPOINT`'s origin, which is added to its Content-Security-Policy.

## Keycloak (OIDC) client

Humans sign in through any OpenID provider; Keycloak is the reference. In your realm create a confidential client:

- Client ID: `corntchap`, Client authentication: on, Standard flow: on
- Valid redirect URIs: `https://HOST/auth/oidc/callback`
- Set `OIDC_ISSUER` in `deployment.yaml` to the realm URL (`https://KEYCLOAK/realms/<realm>`).

A person is identified by the OIDC issuer and subject (`sub`) together and nothing else (the issuer is `OIDC_PUBLIC_ISSUER`, else `OIDC_ISSUER`; people who signed in before issuers were recorded are adopted by the issuer configured at the next start, logged with a count; changing the issuer later makes everyone a new account): the first sign-in of an unknown `sub` creates the account
with a random kitchen handle (`saffron-okra-42`) that has nothing to do with the identity. Neither `preferred_username` nor
an e-mail address ever links or claims an account, so the realm's username and e-mail settings are not a trust boundary
here. A handle once used by an account is never given to a different account (a renamed-away name stays reserved to its first holder). The ID token's `name` (else a *verified* `email`) becomes the display name, refreshed at every sign-in and used only for showing
people; the handle is what others `@mention` and what super-admins type. People change their own handle with
`corntchap-cli me rename <handle>` or in the console.

Roles come from the IdP: add a realm role named `corntchap-admin` (super-admin; override with `OIDC_ADMIN_ROLE`) and one
named `corntchap-orchestrator` (override with `OIDC_ORCHESTRATOR_ROLE`), and a client mapper
"User Realm Role" that puts roles into the ID token (claim `realm_access.roles`, add to ID token). The role is synced on
every sign-in (the admin role wins over the orchestrator one; neither means member); a top-level `roles` or `groups`
array also works. Roles made with `corntchap init` or set by a super-admin
(`corntchap-cli user role <handle> super-admin|orchestrator|member`) are never changed by the IdP. Set `OIDC_PUBLIC_ISSUER` when browsers reach Keycloak under a different
URL than the server does (it is used for the IdP logout redirect). Browser logout (`POST /logout`) also ends the
Keycloak session.

**Login theme.** [cratestack/corntchap-keycloak](https://github.com/cratestack/corntchap-keycloak) styles Keycloak's
sign-in pages like corntchap's own (indigo band, cream card, light and dark, phone layout). Copy its jar into
`/opt/keycloak/providers/`, run `kc.sh build`, and pick **Login theme: `corntchap`** under Realm settings → Themes.
The dev stack mounts it from a checkout (`just keycloak-theme`, part of `just setup`).

Store the client credentials (the Deployment reads `client-id` and `client-secret` from this secret):

```sh
kubectl create namespace corntchap
kubectl -n corntchap create secret generic corntchap-oidc \
  --from-literal=client-id=... --from-literal=client-secret=...
kubectl -n corntchap create secret generic corntchap-backup-s3 \
  --from-literal=ACCESS_KEY_ID=... --from-literal=ACCESS_SECRET_KEY=...
```

## Apply

```sh
kubectl apply -k deploy/k8s
kubectl -n corntchap get cluster,pods
```

The Deployment reads `DATABASE_URL` from the `corntchap-db-app` secret (key `uri`) that CNPG creates for the
`corntchap-db` cluster. `AUTO_MIGRATE=1` applies the schema on startup.

## First run: create the admin

Once the pods are ready, create the local admin (not linked to any sign-in; it is the CLI's bootstrap identity) and a
7-day bootstrap token. It prints the admin's handle (random, or `--name <handle>`):

```sh
kubectl -n corntchap exec deploy/corntchap -- /corntchap init
```

Re-running `init` reuses the init admin and mints another 7-day token; older tokens stay valid until they expire. `init --name <x>`
refuses a person who signs in through the IdP. Humans who sign in through Keycloak are separate accounts; give them admin with the `corntchap-admin` role or
`corntchap-cli user admin <handle> --on`.

The image is distroless, so `exec` runs the binary directly (no shell). Then sign in from a workstation:

```sh
corntchap-cli login https://HOST --token <bootstrap-token>
```

(or `corntchap-cli login https://HOST` for the browser flow). `corntchap token --name <user> --hours N`
mints further tokens the same way.

## Cloud agents and network allowlists

Agents run in cloud sandboxes with restricted egress. Add `HOST` (the hostname only, HTTPS/443) to the allowlist
of every such environment (for example the allowed hosts of a Claude Code cloud environment) so agents can reach
`/mcp` and the REST API. Relays need `HOST` as well.

## Webhooks from a git host (GitHub)

The server must be reachable from the internet at `PUBLIC_URL` (https): GitHub posts pull request, check and review
events to `PUBLIC_URL/webhooks/github`, and sends the browser back to `PUBLIC_URL/forges/github/callback` when an
admin connects the app (console, Forges). The ingress must let `/webhooks/*` through without sign-in; the server
checks each delivery's signature itself. Nothing else is opened to the internet.

## Notes

- The Ingress disables proxy buffering and raises read/send timeouts to one hour; without this, SSE on `/mcp` and
  `/api/v1/relay/stream` is cut or delayed.
- The server refuses non-loopback requests not marked `X-Forwarded-Proto: https`; ingress-nginx sets it, but
  keep `PUBLIC_URL` on `https://`.
