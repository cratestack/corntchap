# Plan: code knowledge graph per repository, and the pantry as a graph

Status: implemented (code graph, pantry graph, console), reviewed once (PR cratestack/corntchap#113); the review's fixes are in the text below and folded into sections 1, 2 and 8. Versions were checked against the registries on 2026-12-08 (table at the end); check them again before building.

What it gives an agent on a pot's MCP URL (`/mcp/<POT>`): for every repository of the pot, a graph of the default branch (files, symbols, docs, calls, containment, doc mentions) with hybrid search (meaning + words + names), navigation (callers, callees, neighbours, paths, outlines) and an "explain" view per directory, file or symbol. The pantry becomes a graph too: memories link to each other, to tasks and to code, are embedded, and recall follows the links.

Basis: [lightbridge-code-intelligence](https://github.com/ADORSYS-GIS/lightbridge-code-intelligence) (LCI) for the pipeline shape, [lci-codegraph](https://github.com/ADORSYS-GIS/lci-codegraph) as the extractor.

## Decisions for the user (recommendation first)

1. **Graph store:** plain edge tables in Postgres with recursive CTEs and bounded BFS, **not Apache AGE** (AGE is in neither the pgvector nor the CNPG images, its PG 18 packages are still `1.8.0~rc0` on PGDG, it needs `LOAD 'age'` on every connection and cannot join pgvector, full-text and our ACL in one plan).
2. **Where indexing runs:** the same binary as a subcommand `corntchap kg-worker` (separate process in k8s), plus `KG_WORKER=inline` (default) so a one-binary install still indexes. Not cooks: the graph is shared across teams and must be deterministic and trusted.
3. **Fetch:** download the forge's archive of the exact commit (GitHub `tarball/{sha}` with the App installation token), not a shallow clone. No git binary in the distroless image, no disk cache, no credential helper; a `Source` trait leaves room for Aspen later.
4. **Incremental:** parse the whole tree on each commit (cross-file call resolution needs every file; parsing is seconds), but rewrite rows and call the embedding endpoint only for files whose content hash changed. True changed-files-only parsing needs a serializable `FileSymbols` upstream (later).
5. **Branch:** index the forge's default branch (read from the forge at index time), ignoring a pot's `default_branch` when they disagree.
6. **Embeddings:** one model per deployment, any OpenAI-compatible `/embeddings` endpoint the operator runs. Recommended: TEI `cpu-1.10.1` serving `Qwen/Qwen3-Embedding-0.6B` (Apache-2.0, 1024 dims). Store `halfvec`, index with HNSW per model (expression + partial index created at runtime), so the dimension is config, not migration. Without an endpoint everything works except the vector lane.
7. **pgvector version:** pin **0.8.7** now (in PGDG, in CNPG `standard` images, Docker `0.8.7-pg18-trixie`); 1.0.0 shipped today (2026-12-08) and is not in PGDG/CNPG yet. Move with `alter extension vector update` once it is; the queries below are 1.0-safe (no distance filter in `where` under an index scan).
8. **Markdown:** add `.md` support **upstream in lci-codegraph** (heading sections, `links_to` and `mentions` edges) with pulldown-cmark, not tree-sitter-md (0.5.4 needs tree-sitter 0.27, codegraph pins 0.26). Until the rev bump, `.md` is indexed as codegraph's `text` windows.
9. **"Understanding" layer:** deterministic (module digests, ranks, docs that mention the code) plus agent-written memories linked to code. There are no model-written summaries: `kg_modules.summary*` columns are reserved and nothing writes them (a later phase, if ever, behind its own settings).
10. **Memories:** keep `memories.task_id` as the "learned on" edge; new `memory_links` for everything else; links to code store the repository's `norm_url` + path / symbol key (survive a repo being removed and re-added, and re-indexing). Hard cutover: `recall` becomes hybrid + graph-expanded in the same release, no flag.
11. **Migrations:** this lands before the workers plan, so it takes `0044_code_graph.sql` and `0045_memory_graph.sql`; `docs/plans/workers.md` renumbers to 0046.
12. **lci-codegraph dependency:** it is **not on crates.io** (`/api/v1/crates/lci-codegraph` → 404; only tag `v0.2.0` is pushed; `main` = release commit `a031b0f`, 0.3.0, 2026-09-14). Depend by git rev like LCI does; needs push rights on ADORSYS-GIS/lci-codegraph for the upstream changes (who reviews?).
13. **CrateStack:** stay on 0.20.6 (latest is 0.23.1, 2026-12-05); upgrading is its own PR.

## 1. Scope and identity

- **One graph per repository, not per pot.** Key: `kg_repos.norm_url` = `repos::normalize_git_url` (the same value as `project_repos.norm_url`). No FK to `project_repos`: the join is on `norm_url`, so every pot that has the repository reads the same graph.
- **Snapshot:** only the latest indexed commit is kept (`kg_repos.indexed_sha`). History lives in `kg_jobs` (30 days). A new commit is applied in place, in one transaction: readers see the old snapshot until commit (MVCC), never a half-written one (LCI ADR-0117/0120: whole or absent).
- **Access control:** the graph is indexed once, but a caller may read it iff (a) it can see a pot that has the repository (`service::project_by_key(project)`: team member or super-admin; a `project_repos` row of that pot with the alias, then `kg_repos` by `norm_url`) **and** (b) that pot's team may read the graph: `kg_repos.public` (an anonymous GitHub `GET /repos/{owner}/{repo}` answered 200 with `private: false` at the last index, refreshed on every index; an inconclusive answer keeps the old value) or a row in `kg_repo_teams (repo_id, team_id)`. The team of the **first pot that added the repository** (the add that created the graph, or brought it back from an orphan) gets the row; a pot of another team that adds the same private repository gets none, so its tools answer NotFound "this repository's graph belongs to another team" (`kg::access::DENIED`) and its `RepoIndexView` shows `state: no_access`. A super-admin shares a graph with another team by the MCP tool `share_repo_index(repo_url, team)`. Applied in `kg::access` (`scope`/`scopes`), the code tools, the memory-link resolution (`symbol_exists`, `missing_symbols`, `symbol_neighbours`, `code_auto_links`: a link into a graph the pot's team cannot read is taken as given, so it is no oracle for its symbols), `what_now`, and the SQL of `repos::repo_json` (the `index` of a pot's repositories). `shared_pots` counts only the pots the caller can see (the pots of the pot's own team in the pot listing's SQL). Migration 0044 gives each existing graph the team of the first pot that had it. Pot-URL tokens are already confined to their pot by `mcp_compat::pot_args`. Memories never cross pots, even when two pots share a graph.
- **Dedupe:** `kg_repos` is unique by `norm_url`; `kg_jobs` has at most one queued job per (repo, kind) (newest sha wins) and one running job per repo; a job whose sha equals `indexed_sha` is `skipped`. Ten pots adding the same url index it once.
- **Triggers** (all call `kg::enqueue`, which upserts `kg_repos` and the job, and `pg_notify('kg', repo_id)`):
  - `repos::insert_repo` (behind `add_repo`, `add_repos` / `forge::pick::add_many`, and `create_project` with `repo_url`): in the caller's transaction. A repo that is already `ready` gets no job.
  - `forge::events::push` (GitHub `push`, GitLab/Gitea later): when `norm_url` has a `kg_repos` row and `branch = kg_repos.branch`, enqueue `sha = after`. Added before the PR logic; a push nobody follows is still ignored.
  - Poll (leader, `jobs.rs`, every `KG_POLL_MINUTES`=30): for repos with no push in that time, read the head sha (`GET /repos/{o}/{r}/commits/{branch}`, `Accept: application/vnd.github.sha`) and enqueue when it moved. Covers missed webhooks and repos the App does not cover (public ones).
  - `reindex_repo` (tool / console, pot managers): `full_rebuild` re-parses and rewrites everything (vectors still reused by hash).
  - Migration 0044 enqueues every existing `project_repos.norm_url` (`reason = 'migration'`).
  - Note: `link_repo` is a dependency between two repositories of a pot, not an attach; it triggers nothing.
- **Orphans:** `repos::remove_repo` sets `kg_repos.state = 'orphaned', orphaned_at = now()` when no `project_repos` row has the `norm_url` any more; re-adding clears it; the leader deletes orphans after `KG_ORPHAN_DAYS` (7), cascading to every `kg_*` row.

## 2. Indexing: where, how, limits, failures

**Process.** `corntchap kg-worker` (new `Cmd::KgWorker` in `main.rs`) builds the same `AppState` as `serve` (it needs `forge::sync::access_for` for tokens) and runs `kg::worker::run(state, concurrency)`. `serve` runs the same loop in-process when `KG_WORKER=inline` (default; `off` in the k8s manifests, which add a `kg-worker` Deployment). The leader (`jobs.rs::run_jobs`) only schedules: the poll sweep, re-queuing jobs whose worker lease lapsed, orphan purge, job retention. Any number of workers: jobs are claimed with `for update skip locked`.

**One job (`kind = 'index'`):**
1. Claim (`state = 'running'`, `worker`, `lease_until = now() + 5 min`, heartbeat every minute). `LISTEN kg` + a 30 s poll.
2. Access: `forge::sync::access_for(host, full_name)` → installation token (the App manifest already asks `contents: read`). No installation: anonymous for a public GitHub repo (`codeload.github.com`), else fail `no_access`. Non-GitHub hosts fail `unsupported_host` until their `Forge` exists (GitLab `GET /projects/:id/repository/archive.tar.gz?sha=`, Gitea `GET /repos/{o}/{r}/archive/{sha}.tar.gz`).
3. Resolve: `branch` (repo API `default_branch`) and `sha` (job sha, else branch head). Skip when `sha = indexed_sha` and not `full_rebuild`.
4. Fetch: stream `GET {api}/repos/{o}/{r}/tarball/{sha}` to a temp file under `KG_WORK_DIR` (default the OS temp dir; an `emptyDir` in k8s), aborting past `KG_MAX_ARCHIVE_MB` (512). Never send the token to another host than the connection's (as `catalog::installation_repos` already does); follow the codeload redirect without the header.
5. Extract (`spawn_blocking`, timeout `KG_INDEX_TIMEOUT_MIN`=30): read the tar.gz (tar 0.4.46 + flate2), strip the archive's top folder, drop paths matched by `lci_codegraph::IgnoreList` (defaults + `KG_IGNORE_GLOBS`), cap `KG_MAX_FILES` (50 000), and push each file as a `RawInput` into `lci_codegraph::Indexer` (`build_graph: true`, `extract_pdfs: KG_EXTRACT_PDFS`=false). `kg::extract::snapshot(output)` maps it to rows (section 3).
6. Diff: `kg::store::changed_files(repo, files)` compares `content_sha` with `kg_files`.
7. Embed (outside the transaction): chunks of changed files whose `embed_sha` has no vector anywhere (`kg::store::known_vectors`, any repo, same model) go to the endpoint in batches of `KG_EMBED_BATCH` (32), `KG_EMBED_CONCURRENCY` (2) in flight. Vectors are written to `kg_pending_vectors` as they arrive, so a crash or retry never pays twice. Chunks of unchanged files keep their vectors even when their callers/callees header moved; `full_rebuild` refreshes those.
8. Apply (`kg::store::apply`, one transaction serialized per repository by `pg_advisory_xact_lock` on the repository id (no row lock: webhooks, `add_repo` and the poll never wait for a running apply), `set local statement_timeout = '15min'`, writes in pages of 5 000 rows): files upserted/removed; nodes and chunks of changed or removed files deleted and re-inserted; synthetic nodes (`route:`, `service:`) and **all edges** replaced (edges are cheap and resolution may change anywhere); ranks and fan-in/out updated for every node; modules replaced; `kg_repos` gets `indexed_sha`, `indexed_at`, `stats`, `state = 'ready'`, `error = null`. Then `kg_pending_vectors` rows of the job are deleted.
9. Events: the first successful index of a repository, and the first success after a failure, emit `kg.indexed` (actor `restaurant`) in every pot that has it, with `{repo, sha, files, symbols, chunks, changed_files, took_s}`. Routine updates emit nothing (the status is in `list_repo_index`).

**Embedding endpoint down:** do not fail the snapshot. Apply with `embedding = null` for the missing chunks, record `stats.embedded < stats.chunks`, enqueue `kind = 'embed'` with backoff. Search keeps the text and name lanes meanwhile.

**Failures** become restaurant decisions: `restaurant::decide` with decision `kg.index_failed`, reason `no_access | unsupported_host | too_large | too_many_files | fetch | parse_timeout | gave_up | db`, a `why` sentence ("install the GitHub App on acme/api, or make it public"), keyed by `norm_url`, quiet 6 h, written in every pot that has the repository. `kg_repos.state = 'failed'`, `error = {reason, why, at, attempts}`. Retry with backoff 1 m, 5 m, 30 m, 2 h, then daily, **at most 8 attempts** (then `gave_up`: only a push, a manual reindex or the once-a-day poll tries again); `no_access`, `unsupported_host` and `gave_up` wait for the next push/poll/manual reindex instead. A GitHub rate limit (403/429 with `retry-after` or `x-ratelimit-remaining: 0`) is a transient `fetch` failure that waits at least what GitHub says, never `no_access`. A worker that dies mid-job: its lease lapses, the leader re-queues it (`attempts` kept, `lapses` counted); a job whose lease lapsed 3 times is failed for good (`gave_up`). Error texts never carry a URL's query string (codeload's redirect holds a token). `embed` jobs never fail the repository: an error requeues the job (8 attempts, then the job fails, the snapshot stays readable). `finish` and `fail` only act on a job the worker still owns (`worker = me and state = 'running'`).

**Resources:** one job per worker at a time (`KG_WORKER_CONCURRENCY`=1); memory is dominated by the source text held by the `Indexer` (bounded by the archive cap); an archive may unpack to at most `KG_MAX_UNPACKED_MB` (2048) in total (a gzip bomb fails `too_large`), and the extraction checks a cancel flag per file, raised when `KG_INDEX_TIMEOUT_MIN` passes, so a timed-out job does not run on unseen; k8s `kg-worker`: requests 500m/1Gi, limits 2 CPU/3Gi. Inline mode (the default, so a one-binary install indexes) uses the same caps on the API process's own CPU and disk; **large installs (big monorepos, many pots) should run the separate `kg-worker` and set `KG_WORKER=off` on the server.** PDF extraction stays off by default: codegraph documents its residual PDF risks and recommends process isolation.

**Security:** repository content is untrusted. It is parsed only in the worker; tool output carries code as data (excerpts, with path and lines). Agents should treat README instructions in results like any file they read.

## 3. Storage (migration `0044_code_graph.sql`)

Raw SQL is used where CrateStack cannot express it, and only there: the `kg_*` tables are shared across pots (visibility goes through a `norm_url` join that `@@allow` cannot express) and hold `halfvec`/`tsvector` columns CrateStack has no scalar for, so they get **no cstack models**; every read is a hand-written procedure (as the existing procedures already are) with sqlx: hybrid search (RRF over tsvector + pgvector + trigram), BFS adjacency reads, batched ingest, and the runtime vector-index DDL. CrateStack still declares every tool, input, output type and the console client.

```sql
-- Code graph (docs/plans/knowledge-graph.md). One graph per repository, shared by every pot that has it.
create extension if not exists vector;   -- pgvector >= 0.8.7; not a trusted extension: in prod a superuser creates it first (deploy/README.md)
create extension if not exists pg_trgm;  -- trusted

-- The embedding model. One active per deployment; its HNSW index is created at runtime (dims are config).
create table kg_models (
  id smallint generated always as identity primary key,
  name text not null,
  dims int not null check (dims between 1 and 4000),   -- HNSW on halfvec indexes at most 4000
  active boolean not null default false,
  created_at timestamptz not null default now(),
  unique (name, dims)
);
create unique index kg_models_active on kg_models (active) where active;

create table kg_repos (
  id uuid primary key default gen_random_uuid(),
  norm_url text not null unique,            -- repos::normalize_git_url, = project_repos.norm_url
  url text not null,                        -- as first given
  provider text,                            -- github (later gitlab, gitea, aspen); null: unknown host
  full_name text,                           -- owner/name on the forge
  branch text,                              -- the forge's default branch, resolved at index time
  indexed_sha text,                         -- the snapshot readers see
  indexed_at timestamptz,
  state text not null default 'queued' check (state in ('queued','indexing','ready','failed','orphaned')),
  error jsonb,                              -- {reason, why, at, attempts}
  stats jsonb not null default '{}',        -- files, symbols, chunks, edges, embedded, langs, calls_resolved, ...
  public boolean not null default false,    -- anonymous GET /repos/{owner}/{repo} said private:false at the last index; anyone may read
  polled_at timestamptz,                    -- the leader's last head poll: the poll rotates through the ready repositories
  orphaned_at timestamptz,
  created_at timestamptz not null default now(),
  updated_at timestamptz not null default now()
);
create trigger kg_repos_touch before update on kg_repos for each row execute function touch_updated_at();
create index kg_repos_poll on kg_repos (polled_at nulls first) where state in ('ready', 'failed');

-- Who may read a private repository's graph: the team of the first pot that added it, and the teams a super-admin shared it with.
create table kg_repo_teams (
  repo_id uuid not null references kg_repos(id) on delete cascade,
  team_id uuid not null references teams(id) on delete cascade,
  primary key (repo_id, team_id)
);

create table kg_jobs (
  id bigint generated always as identity primary key,
  repo_id uuid not null references kg_repos(id) on delete cascade,
  kind text not null default 'index' check (kind in ('index','embed')),
  sha text,                                 -- null: the branch head when the job starts
  full_rebuild boolean not null default false,
  reason text not null check (reason in ('repo_added','push','poll','manual','retry','model','migration')),
  state text not null default 'queued' check (state in ('queued','running','done','failed','skipped')),
  attempts int not null default 0,
  lapses int not null default 0,            -- times the lease lapsed while running (the leader fails the job at 3)
  run_after timestamptz not null default now(),
  worker text,
  lease_until timestamptz,
  requested_by uuid references principals(id) on delete set null,
  stats jsonb,
  error jsonb,
  created_at timestamptz not null default now(),
  started_at timestamptz,
  finished_at timestamptz
);
create unique index kg_jobs_queued on kg_jobs (repo_id, kind) where state = 'queued';   -- enqueue: on conflict update sha
create unique index kg_jobs_running on kg_jobs (repo_id) where state = 'running';      -- one writer per repository
create index kg_jobs_due on kg_jobs (run_after) where state = 'queued';

-- Vectors received for a running job, so a retry does not embed twice.
create table kg_pending_vectors (
  job_id bigint not null references kg_jobs(id) on delete cascade,
  embed_sha bytea not null,
  model_id smallint not null references kg_models(id),
  embedding halfvec not null,
  primary key (job_id, embed_sha)
);

create table kg_files (
  id bigint generated always as identity primary key,
  repo_id uuid not null references kg_repos(id) on delete cascade,
  path text not null,
  language text not null,                   -- codegraph language id (rust, typescript, cstack, markdown, text, ...)
  kind text not null check (kind in ('code','doc','config','data')),
  content_sha bytea not null,               -- sha256 of the bytes: unchanged files are not rewritten
  bytes int not null,
  lines int not null,
  unique (repo_id, path)
);

create table kg_nodes (
  id bigint generated always as identity primary key,
  repo_id uuid not null references kg_repos(id) on delete cascade,
  file_id bigint references kg_files(id) on delete cascade,   -- null: route:/service: nodes
  cg_id text not null,                      -- codegraph node_id: path, path#line:name, route:GET:/x, service:pay
  qual text not null,                       -- stable across commits: path::Outer::name, path#heading-slug
  kind text not null,                       -- file, doc, section, module, struct, enum, trait, impl, class, interface,
                                            -- function, method, route, external_service, model, procedure, symbol
  name text not null,                       -- label without "()"
  start_line int,                           -- 1-based
  end_line int,
  signature text,                           -- first line of the definition, at most 300 chars
  fan_in int not null default 0,
  fan_out int not null default 0,
  rank real not null default 0,             -- PageRank over calls + mentions, for ordering
  unique (repo_id, cg_id)
);
create index kg_nodes_qual on kg_nodes (repo_id, qual);
create index kg_nodes_name on kg_nodes (repo_id, lower(name));
create index kg_nodes_name_trgm on kg_nodes using gin (name gin_trgm_ops);
create index kg_nodes_file on kg_nodes (file_id);

create table kg_edges (
  repo_id uuid not null references kg_repos(id) on delete cascade,
  src bigint not null references kg_nodes(id) on delete cascade,
  dst bigint not null references kg_nodes(id) on delete cascade,
  rel text not null check (rel in ('contains','method','calls','links_to','mentions','imports','references')),
  primary key (src, rel, dst)
);
create index kg_edges_in on kg_edges (dst, rel);
create index kg_edges_repo on kg_edges (repo_id);

create table kg_chunks (
  id bigint generated always as identity primary key,
  repo_id uuid not null references kg_repos(id) on delete cascade,
  file_id bigint not null references kg_files(id) on delete cascade,
  node_id bigint references kg_nodes(id) on delete set null,  -- the definition this chunk is the body of
  chunk_type text not null,                 -- function, method, class, impl, struct, section, window, ...
  symbol text,
  heading text,                             -- doc chunks: "Install > Shell completions"
  start_line int not null,                  -- 1-based (codegraph chunks are 0-based: +1 at ingest)
  end_line int not null,
  content text not null,
  terms text not null default '',           -- built in Rust: path words, symbol split on case/_ , heading
  search tsvector generated always as (
    setweight(to_tsvector('simple', terms), 'A') || setweight(to_tsvector('english', content), 'B')
  ) stored,
  embed_sha bytea not null,                 -- sha256(model name \0 embed_input): same text, same vector
  model_id smallint references kg_models(id),
  embedding halfvec                         -- dims of model_id; null until embedded
);
create index kg_chunks_search on kg_chunks using gin (search);
create index kg_chunks_repo on kg_chunks (repo_id);
create index kg_chunks_file on kg_chunks (file_id);
create index kg_chunks_node on kg_chunks (node_id);
create index kg_chunks_vector_reuse on kg_chunks (model_id, embed_sha) where embedding is not null;
-- Per active model, created by kg::models::ensure at startup (concurrently, outside a transaction):
--   create index concurrently if not exists kg_chunks_vec_m{id} on kg_chunks
--     using hnsw ((embedding::halfvec({dims})) halfvec_cosine_ops) where model_id = {id};

-- Directories (and the repository root, path ''): the deterministic part of explain_code.
create table kg_modules (
  repo_id uuid not null references kg_repos(id) on delete cascade,
  path text not null,
  files int not null, symbols int not null, lines int not null,
  langs jsonb not null,                     -- {"rust": 31, "markdown": 4}
  top jsonb not null,                       -- [{qual, kind, fan_in}] by rank, at most 15
  entry jsonb not null,                     -- routes, mains, symbols called from other modules
  deps jsonb not null,                      -- [{path, calls}] modules this one calls
  used_by jsonb not null,                   -- [{path, calls}]
  docs jsonb not null,                      -- [{qual, heading}] README / doc sections of or about it
  digest_sha bytea not null,                -- of the above: a summary is regenerated only when it changes
  summary text, summary_model text, summary_sha bytea, summarized_at timestamptz,   -- reserved: nothing writes a summary
  primary key (repo_id, path)
);

-- Hard cutover: every repository a pot already has is indexed once.
insert into kg_repos (norm_url, url)
select distinct on (norm_url) norm_url, url from project_repos order by norm_url, created_at;
insert into kg_jobs (repo_id, reason) select id, 'migration' from kg_repos;
```

**Mapping lci-codegraph output to rows** (`kg::extract`, pure Rust, no DB):

| codegraph | row |
|---|---|
| input path, bytes | `kg_files` (`content_sha` = sha256, `kind` from language: markdown/text → doc, json/yaml/toml → config) |
| `GraphNode{node_id, label, source_file, start_line}` | `kg_nodes`: `cg_id = node_id`, `name` = label without `()`, `start_line` as is (graph lines are 1-based) |
| node kind | file node when `node_id == source_file`; `route:` → route, `service:` → external_service; else the `chunk_type` of the chunk whose `node_id` is this node; else `function` when the label ends with `()`, else `symbol`. Upstream `kind` field replaces this (section 9). |
| `end_line`, `signature` | from that chunk (`end_line + 1`, first line of `content`); none for nodes without a chunk |
| `qual` | `path` + `::` + container names along `contains`/`method` edges + `::name`. Rust `impl` labels are bare `impl`: take the type from the impl chunk's header (`impl Shape for Square` → `<Square as Shape>`, `impl Square` → `Square`) until upstream exposes it. Duplicates get `~2`, `~3` in start-line order. Doc sections: `path#slug-of-heading-path`. |
| `GraphEdge{source, target, relation}` | `kg_edges` (cg ids → row ids at apply). `contains`, `method`, `calls` today; `links_to`, `mentions` with upstream markdown; `imports`, `references` reserved for later upstream work. "defines" in the request = `contains`/`method`. |
| `Chunk` | `kg_chunks`: lines +1, `node_id` via `Chunk.node_id` (the one-walk identity of LCI ADR-0116), `terms`, `embed_sha` from the graph-aware `embed_input` (callers/callees header) |
| `IndexStats` | `kg_repos.stats` (+ our counts) |
| derived | `fan_in`/`fan_out` (calls), `rank` (PageRank, 20 iterations, calls + mentions), `kg_modules` per directory |

**Vector search:** queries cast with the active model's dims (an integer read from `kg_models`, inlined): `order by embedding::halfvec(1024) <=> $q::halfvec(1024)`. A repository with at most `KG_EXACT_MAX` (50 000) embedded chunks is searched exactly (a `materialized` CTE filtered by `repo_id` first: no recall loss, LCI's choice); above it the HNSW index with `set local hnsw.iterative_scan = relaxed_order; set local hnsw.ef_search = 100` (pgvector ≥ 0.8; default on in 1.0) and a re-sort. Changing model: register the new row, `embed` jobs re-embed by `(model_id, embed_sha)`, the new partial index is built, `active` flips, the old model's index and vectors are dropped. Nothing is truncated first.

**Hybrid ranking (RRF, k = 60):** three lanes, each at most 50 rows: full-text (`websearch_to_tsquery('simple', q)` on `search`, `ts_rank_cd`), vector (above), names (`lower(name) = lower(q)` or `name % q` on `kg_nodes`, joined to their chunks). Score `Σ w / (60 + rank)` with weights text 1, vector 1, exact name 2, trigram name 0.5, plus `0.05 * node rank` as a tie-break; then grouped per node (a symbol's best chunk) and per section for docs.

## 4. Memory as a graph (migration `0045_memory_graph.sql`)

Memories stay the nodes (`memories`, per pot). New: their vector, and typed links.

```sql
alter table memories
  add column model_id smallint references kg_models(id),
  add column embedding halfvec,
  add column embedded_at timestamptz;      -- dirty when null, older than updated_at, or another model

create table memory_links (
  id uuid primary key default gen_random_uuid(),
  memory_id uuid not null references memories(id) on delete cascade,
  rel text not null check (rel in ('relates_to','about','supersedes','contradicts','derived_from')),
  to_memory uuid references memories(id) on delete cascade,   -- same pot (checked in Rust)
  to_task uuid references tasks(id) on delete cascade,         -- same pot (checked in Rust)
  to_repo text,                             -- a repository's norm_url; resolved through the pot's project_repos at read
  to_path text,                             -- with to_repo: file or directory ('' = the repository)
  to_symbol text,                           -- with to_repo: kg_nodes.qual
  note text check (length(note) <= 500),
  origin text not null default 'agent' check (origin in ('agent','person','auto','migration')),
  created_by uuid references principals(id) on delete set null,
  created_at timestamptz not null default now(),
  check (num_nonnulls(to_memory, to_task, to_repo) = 1),
  check (to_repo is not null or (to_path is null and to_symbol is null)),
  check (rel not in ('supersedes','contradicts') or to_memory is not null),
  check (to_memory is distinct from memory_id)
);
create unique index memory_links_one on memory_links
  (memory_id, rel, coalesce(to_memory::text, to_task::text, to_repo), coalesce(to_path, ''), coalesce(to_symbol, ''));
create index memory_links_to_memory on memory_links (to_memory) where to_memory is not null;
create index memory_links_to_task on memory_links (to_task) where to_task is not null;
create index memory_links_to_code on memory_links (to_repo, to_path, to_symbol) where to_repo is not null;

-- Hard cutover. Tags naming one of the pot's repositories: about that repository.
insert into memory_links (memory_id, rel, to_repo, origin)
select m.id, 'about', r.norm_url, 'migration'
from memories m join project_repos r on r.project_id = m.project_id and r.name = any(m.tags)
on conflict do nothing;
-- Task references in the body (PAY-12): relates_to that task. The task it was learned on stays memories.task_id.
insert into memory_links (memory_id, rel, to_task, origin)
select distinct m.id, 'relates_to', t.id, 'migration'
from memories m
join projects p on p.id = m.project_id
cross join lateral regexp_matches(m.body, '\m' || p.key || '-([0-9]+)\M', 'gi') as x(g)
join tasks t on t.project_id = m.project_id and t.number = x.g[1]::int
where t.id is distinct from m.task_id
on conflict do nothing;
```

- **Edges:** `memories.task_id` is the `learned_on` edge (kept: `relevant()`, `learned-<TASK>` and claims use it). `memory_links` holds `relates_to` (memory/task), `about` (task, repository, directory, file, symbol), `supersedes` (the old memory drops out of recall and points to the new one), `contradicts` (shown side by side, never hidden), `derived_from`.
- **Embedding:** the worker embeds dirty memories (`kind`, `title`, `tags`, `body`) every 30 s in batches, same model and client. Per-pot memory sets are small: exact cosine, no ANN index.
- **Auto links (`origin = 'auto'`):** on `remember`, and once per memory after its pot's repositories are first indexed: task refs (`events::refs_in`), memory keys in backticks, and code mentions (backticked identifiers and paths) resolved against the pot's graphs with the same unique-name rule as doc mentions (`kg::mentions::resolve`). Ambiguous names make no link.
- **Recall (hard cutover):** `recall` = RRF over the existing full-text lanes and the vector lane, then expansion: for each hit, add its 1-hop `relates_to`/`about`-sharing memories (marked `via`), replace superseded hits by their successor, and with `about` filter by code (memories about that path, symbol, or the symbol's neighbours). The claim's `memories` gain the vector lane against the task title + body.
- **Code to memories:** `get_symbol` and `explain_code` list the caller's pot's memories about the target (and its file and directory). A memory in pot A is never shown in pot B.
- **Stale code links:** a `to_symbol` no longer in the latest snapshot is returned with `stale: true` (renamed or deleted), never dropped silently.

## 5. MCP tools (on `/mcp` and every `/mcp/<POT>`)

Declared in new `schema/procedures/code.cstack` and `schema/types/code.cstack`; implemented in `src/code_tools.rs` over `crates/kg`. Conventions kept: `project` defaults to the pot on a pot URL; `repo` is the pot's alias and may be left out when the pot has one repository (else the error names them); lists are `CursorPage<T>` with `page: CursorPageInput?` and answer `{items, nextCursor}`; every answer carries `index {sha, indexed_at, state, stale}` so an agent can compare with its checkout (`stale`: a newer commit is queued). A `symbol` argument takes a `qual`, a codegraph id, `path:line`, or a bare name (unique, else the error lists candidates). Excerpts are capped at 400 chars, bodies at 8 000 with `truncated`.

| tool (procedure) | args | answer |
|---|---|---|
| `code_search` (`codeSearch`) | project, repo? (omitted: every repository of the pot, at most 10, fused), query, scope? (`code`, `docs`, `all`=default), kind?, path? (prefix), limit? (10, max 50), expand? (callers/callees of each hit, default false) | `CodeSearchView {index[], items: CodeHit[]}`; `CodeHit {repo, kind (symbol, chunk, section), path, start_line, end_line, symbol: SymbolView?, heading?, excerpt, score, matched: [text, vector, name], callers?, callees?}` |
| `find_symbol` (`symbolFind`) | project, repo?, name (exact, prefix, then trigram), kind?, path?, page? | `CursorPage<SymbolView>`; `SymbolView {id (qual), kind, name, path, start_line, end_line, signature, fan_in, fan_out}` |
| `get_symbol` (`symbolGet`) | project, repo?, symbol | `SymbolDetail {symbol, container?, body, truncated, callers[≤10], callees[≤10], members[≤30], docs: DocRef[], memories: MemoryRef[], index}` |
| `code_neighbors` (`codeNeighbors`) | project, repo?, symbol, direction? (`in`, `out`=default, `both`), rel? (comma list; default `calls`), depth? (1, max 3), page? | `CursorPage<NeighborView {symbol, rel, direction, depth, via}>`; callers = `direction: in`. BFS with a frontier cap of 2 000 nodes, `capped` on the last page. |
| `code_path` (`codePath`) | project, repo?, from, to, rel? (default `calls`), undirected? (false), max_depth? (6) | `CodePathView {found, hops: NeighborView[], explored}`; bidirectional BFS, at most 20 000 nodes explored |
| `file_outline` (`fileOutline`) | project, repo?, path, page? | `CursorPage<SymbolView>` in source order, nested by `depth`; for a doc: its sections |
| `explain_code` (`codeExplain`) | project, repo?, target? (directory, file or symbol; default the repository root) | `CodeExplainView {target, kind (repo, module, file, symbol), summary?, summary_source? (memory, model), files, symbols, langs, top, entry, deps, used_by, children (≤50, `more`), docs, memories, index}` |
| `list_repo_index` (`repoIndexPage`) | project, page? | `CursorPage<RepoIndexView {repo, url, branch, state, sha, indexed_at, files, symbols, chunks, embedded, languages, error, error_reason, queued_sha, shared_pots (count only)}>` |
| `reindex_repo` (`repoReindex`, mutation) | project, repo, full? | `RepoIndexView`; same managers as `add_repo` |
| `share_repo_index` (`repoShare`, mutation, super-admins only) | repo_url, team | `RepoShareView {repo, team, added, public, teams[]}`: lets a team's pots read a private repository's graph (section 1) |
| `link_memory` (`memoryLink`, mutation) | project, key, to (`memory:<key>`, `task:PAY-3`, `repo:<alias>`, `file:<alias>:<path>`, `symbol:<alias>:<qual>`), rel? (`relates_to` default; `about` for repo/file/symbol), note? | `MemoryLinksView {key, links: MemoryLinkView[], linked_from: MemoryLinkView[]}` |
| `unlink_memory` (`memoryUnlink`, mutation) | project, key, to, rel? | `MemoryLinksView`; agents may unlink only links they made |
| `memory_neighbors` (`memoryNeighbors`) | project, key, rel?, depth? (1, max 3), page? | `CursorPage<MemoryEdgeView {rel, direction, depth, target_kind, memory?: MemoryView (excerpt), task?, repo?, path?, symbol?: SymbolView, stale}>` |

Changed tools: `recall` (+ `about?`, `expand?` default true; `MemoryView` gains `via?`, `superseded_by?`), `remember` (+ `about?` comma list of the `to` forms, `supersedes?` key), `get_memory` (+ `links`, `linked_from`), `list_projects`/`repoPage` (`RepoView` gains `index: RepoIndexView?`), `what_now` (one `code` line for the station's repository: state and sha, "use code_search").

`mcp_compat::INSTRUCTIONS` gains: "Each repository of a pot has a code graph of its main branch (`index.sha` in every answer; your branch may differ). Start with code_search (meaning, words and names), then get_symbol, code_neighbors (callers with direction in), file_outline, explain_code; code_path links two symbols. When you understand a module or a symbol, save it with remember about=file:<repo>:<path> or symbol:...; recall about=... reads what others learned there." README: a "Code graph" section next to the pantry one.

## 6. The understanding layer (`explain_code`)

1. **Structure, at index time:** `kg_modules` per directory (files, symbols, languages, top symbols by PageRank, entry points: routes, `main`, symbols called from other modules; module-to-module call counts both ways) and per symbol (fan in/out, rank). Deterministic, cheap, shared across pots.
2. **Docs as meaning:** markdown sections are chunks with embeddings and `mentions`/`links_to` edges, so `explain_code` shows the README and doc sections of a directory and every section that mentions its symbols; `code_search scope=docs` finds intent ("how is the lease renewed?").
3. **What agents learned:** memories linked `about` the target (this pot's), shown first. The INSTRUCTIONS ask agents to save module understanding there. No server-side model needed.
4. **Model summaries:** not built (the `summary*` columns are reserved).

## 7. Console (mobile first, minimal)

- **Repos** (`components/repos.tsx`, pot About): each row gets an index chip from `RepoView.index`: dot + state, short sha, age (`ready · 3f9c2a1 · 2h`, `indexing`, `queued`, `failed: no access`). Tap: a bottom sheet on phones (dialog from `md`) with the stats, the error's `why`, and Reindex for managers. Live through the existing event stream (`kg.indexed`, `restaurant.decided`). Failures already show in the restaurant log.
- **Pantry memory sheet** (`components/pantry.tsx`): a Links section (links and linked-from, stale marked), "Add link" with the existing pickers (memory, task, repo) and a symbol `VirtualCombobox` over `find_symbol`.
- **Later:** a Code page under `/pots/:key/code`: search, hit list, symbol page with callers/callees lists, all list-based and virtualized (no canvas graph; phones first). Offline: the list sources' cache keeps the last pages, nothing new.

## 8. Ops

**Config** (`state::Config`, `KG_*`): `KG_WORKER` (inline | off), `KG_WORKER_CONCURRENCY` (1), `KG_WORK_DIR`, `KG_MAX_ARCHIVE_MB` (512), `KG_MAX_FILES` (50000), `KG_INDEX_TIMEOUT_MIN` (30), `KG_IGNORE_GLOBS`, `KG_EXTRACT_PDFS` (false), `KG_POLL_MINUTES` (30), `KG_ORPHAN_DAYS` (7), `KG_EXACT_MAX` (50000), `KG_MAX_UNPACKED_MB` (2048); embeddings: `KG_EMBED_URL` (base, e.g. `http://tei/v1`; unset: no vector lane), `KG_EMBED_MODEL`, `KG_EMBED_DIMS` (sent as `dimensions` when the model allows it), `KG_EMBED_API_KEY_FILE` (optional), `KG_EMBED_BATCH` (32), `KG_EMBED_CONCURRENCY` (2), `KG_EMBED_MAX_CHARS` (8000), `KG_EMBED_QUERY_PREFIX` (Qwen3: `Instruct: Given a code search query, retrieve relevant code or documentation\nQuery: `); `KG_LOCAL_REPOS` (dev/tests: `norm_url=/path` pairs read from a local checkout instead of a forge); `KG_MAX_UNPACKED_MB` (2048: the total an archive may unpack to). Our own names, not codegraph's `OPENAI_BASE_URL`: we do the HTTP ourselves (async, with the dedupe cache), and agent tooling in the same container often sets `OPENAI_*` for other purposes.

**Compose** (`compose.yaml`): `db` image `postgres:18` → `pgvector/pgvector:0.8.7-pg18-trixie` (same PGDATA layout; `corn` is superuser, so the migration creates the extension). New profile `embeddings`: `ghcr.io/huggingface/text-embeddings-inference:cpu-1.10.1` with `--model-id Qwen/Qwen3-Embedding-0.6B`, a model cache volume; `just setup` prints `KG_EMBED_URL`. `corntchap` keeps `KG_WORKER=inline`.

**Kubernetes** (`deploy/k8s`): `cluster.yaml` `imageName: ghcr.io/cloudnative-pg/postgresql:18` (a deprecated legacy rolling tag) → `ghcr.io/cloudnative-pg/postgresql:18.7-standard-trixie` (the `standard` images ship pgvector). The app owner is not a superuser: add `bootstrap.initdb.postInitApplicationSQL: ["create extension if not exists vector"]` for new clusters, and for the existing one run once `kubectl cnpg psql corntchap-db -- -d corntchap -c 'create extension if not exists vector'` before deploying (the migration's `if not exists` then passes without privileges). New `kg-worker.yaml` Deployment (same image, `args: ["kg-worker"]`, `KG_WORKER=off` on the server, `emptyDir` on the work dir, the resources above), an optional TEI Deployment + Service, `deploy/README.md` section.

**CI** (`.github/workflows/ci.yml`): the `postgres` service image → `pgvector/pgvector:0.8.7-pg18-trixie`. Tests keep creating one database per test through `TEST_DATABASE_ADMIN_URL` (superuser, so `create extension` works) and `app::migrate`. No embedding model in CI: a mock OpenAI-compatible `/embeddings` (axum, deterministic hash vectors of 8 dims) in `tests/common`, like the mock IdP. No network fetch: `KG_LOCAL_REPOS` points at fixture directories.

**Local dev in this container:** Ubuntu 24.04 with Ubuntu's PostgreSQL 16.15 (cluster `16/main`, down) and no pgvector. `archive.ubuntu.com` answers 403 through this container's proxy; PGDG is reachable and has `postgresql-16-pgvector 0.8.7-2.pgdg24.04+1` (depends only on `postgresql-16`):

```sh
install -d /usr/share/postgresql-common/pgdg
curl -fsSL -o /usr/share/postgresql-common/pgdg/apt.postgresql.org.asc https://www.postgresql.org/media/keys/ACCC4CF8.asc
echo "deb [signed-by=/usr/share/postgresql-common/pgdg/apt.postgresql.org.asc] https://apt.postgresql.org/pub/repos/apt noble-pgdg main" > /etc/apt/sources.list.d/pgdg.list
apt-get update -o Dir::Etc::sourcelist=/etc/apt/sources.list.d/pgdg.list -o Dir::Etc::sourceparts=- && apt-get install -y postgresql-16-pgvector
pg_ctlcluster 16 main start
```

Everything in the schema must therefore run on PG 16 as well as 18 (no `uuidv7()`, no PG 17+ syntax).

**Embedding model switch and request paths.** The deployment has one ACTIVE model (`kg_models.active`); worker and query side use its id and name, and only while the configured `KG_EMBED_MODEL` (and `KG_EMBED_DIMS` when set) is that model. `serve` and `kg-worker` refuse to start otherwise, telling the operator to run `corntchap kg-reembed`: it registers the new model, embeds every indexed repository's chunks under it into `kg_pending_vectors` (by `embed_sha`, so equal text is embedded once; readers are untouched and a failing endpoint stops it before anything changed), flips `active`, rebuilds every repository (a full rebuild that finds every vector pending, so no embedding calls), then drops the old model's HNSW index and clears its leftover vectors. Memories are re-embedded by the leader's `embed_pending` (their model id no longer matches). It is resumable. Embedding on a request path (a claim's vector lane, `recall`, `code_search`, `remember`'s embed-on-save) is one attempt within 2 s (`REQUEST_EMBED_TIMEOUT`), never retried; a recall embeds nothing (the leader's scheduled `embed_pending` embeds dirty memories, oldest first, settling a memory the endpoint refuses without a vector so it cannot starve the rest); a failed dimension probe is not repeated for 60 s. Each code tool call reads inside one `REPEATABLE READ READ ONLY` transaction (`kg::query::read_tx`), so a commit in between cannot mix two snapshots in one answer. The vector query inlines the model id and dimension so the partial HNSW index applies. A batch the endpoint refuses (fatal) is halved until the refused inputs stand alone (`Embedder::embed_lenient`); they are skipped, not retried for ever.

## 9. Upstream lci-codegraph changes (PR to ADORSYS-GIS/lci-codegraph)

1. **Markdown** (`src/doc/markdown.rs`, pulldown-cmark 0.13.6): language `markdown` for `.md`/`.markdown`; one chunk per heading section (`chunk_type: "section"`, `symbol_name` = heading path `Install > Shell completions`, oversized sections windowed); nodes `path#slug` (label = heading), `contains` file → section → subsection; new relations `links_to` (relative links to files, sections, other docs, resolved in `finish`) and `mentions` (inline code spans and path-like words resolved to definitions by the existing unique-name rule; ambiguous → no edge). Fenced code blocks stay in the section chunk, no mentions from them. Goldens: `tests/golden/docs-repo.graph.json`.
2. **Node facts:** additive `GraphNode` fields `kind`, `end_line`, and `container` (Rust impl type via the existing `callee::impl_type_name`), `#[serde(default, skip_serializing_if)]` so the current JSON is unchanged when absent. Needs the maintainers' agreement: the README calls the relation vocabulary closed.
3. **Embedding prep without HTTP:** `embed::prepare_inputs(&mut [Chunk], &Graph, max_input_chars, max_context_refs)` sets `embed_input` only (today it is reachable only through `embed_chunks`, which also calls the endpoint with blocking `ureq`).
4. Later: `references`/`implements` from the `@reference.*` captures of `tags.scm`, `imports` per language, and `Serialize`/`Deserialize` on `FileSymbols` (cached per content hash: changed-files-only parsing).

## 10. Implementation chunks (parallel, disjoint files)

New crate `crates/kg` (package `corntchap-kg`, lib `kg`): extraction, embedding client, store and queries; no dependency on the server. The server adds access control, fetch, the worker, procedures and triggers. Dependencies (`crates/kg/Cargo.toml`): `lci-codegraph = { git = "https://github.com/ADORSYS-GIS/lci-codegraph", rev = "a031b0f9fb040720289c0a8a01d419bb630be985" }`, `pgvector = { version = "0.4.2", features = ["sqlx", "halfvec"] }`, `tar = "0.4.46"`, `flate2`, `sqlx = "=0.9.0"` (as the server), `reqwest = "0.13.5"`, `sha2 = "0.11.1"`, tokio, serde, serde_json, uuid, chrono, anyhow, thiserror, tracing. MSRV: codegraph 1.88 ≤ workspace 1.98.

**Skeleton first (C1's first commit, before anyone else starts):** workspace member, `Cargo.toml` with every dependency above, `src/lib.rs` declaring `pub mod model; pub mod extract; pub mod embed; pub mod store; pub mod models; pub mod query; pub mod mentions;`, empty module files, and `src/model.rs` exactly as below. Every chunk codes against these types.

```rust
// crates/kg/src/model.rs: the contract between extract, store and query.
pub type Sha = [u8; 32];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Rel { Contains, Method, Calls, LinksTo, Mentions, Imports, References }   // as_str(): db text

#[derive(Clone, Debug)] pub struct FileRow { pub path: String, pub language: String, pub kind: &'static str, pub content_sha: Sha, pub bytes: i32, pub lines: i32 }
#[derive(Clone, Debug)] pub struct NodeRow { pub cg_id: String, pub path: Option<String>, pub qual: String, pub kind: String, pub name: String,
    pub start_line: Option<i32>, pub end_line: Option<i32>, pub signature: Option<String>, pub fan_in: i32, pub fan_out: i32, pub rank: f32 }
#[derive(Clone, Debug)] pub struct EdgeRow { pub src: String, pub dst: String, pub rel: Rel }            // cg ids
#[derive(Clone, Debug)] pub struct ChunkRow { pub path: String, pub node: Option<String>, pub chunk_type: String, pub symbol: Option<String>,
    pub heading: Option<String>, pub start_line: i32, pub end_line: i32, pub content: String, pub terms: String, pub embed_input: String, pub embed_sha: Sha }
#[derive(Clone, Debug)] pub struct ModuleRow { pub path: String, pub files: i32, pub symbols: i32, pub lines: i32, pub langs: serde_json::Value,
    pub top: serde_json::Value, pub entry: serde_json::Value, pub deps: serde_json::Value, pub used_by: serde_json::Value, pub docs: serde_json::Value, pub digest_sha: Sha }
#[derive(Clone, Debug, Default)] pub struct Snapshot { pub sha: String, pub files: Vec<FileRow>, pub nodes: Vec<NodeRow>, pub edges: Vec<EdgeRow>,
    pub chunks: Vec<ChunkRow>, pub modules: Vec<ModuleRow>, pub stats: serde_json::Value }
#[derive(Clone, Debug)] pub struct Model { pub id: i16, pub name: String, pub dims: i32 }
```

Function contracts (owner in brackets):

```rust
// extract.rs [C2]   CPU-bound: call inside spawn_blocking
pub struct ExtractOptions { pub ignore_globs: Vec<String>, pub max_files: usize, pub extract_pdfs: bool, pub embed_max_chars: usize, pub model_name: String }
pub fn snapshot<'a>(sha: &str, inputs: impl IntoIterator<Item = lci_codegraph::RawInput<'a>>, o: &ExtractOptions) -> anyhow::Result<Snapshot>;
pub fn read_archive(path: &std::path::Path, o: &ExtractOptions) -> anyhow::Result<Vec<lci_codegraph::RawInput<'static>>>; // tar.gz, top folder stripped
// models.rs [C1]
pub async fn ensure(db: &PgPool, name: &str, dims: i32) -> Result<Model>;          // row + `create index concurrently if not exists`
pub async fn active(db: &PgPool) -> Result<Option<Model>>;
// store.rs [C1]
pub struct Changed { pub changed: Vec<String>, pub removed: Vec<String>, pub unchanged: usize }
pub async fn changed_files(db: &PgPool, repo: Uuid, files: &[FileRow]) -> Result<Changed>;
pub async fn known_vectors(db: &PgPool, model: i16, shas: &[Sha]) -> Result<HashMap<Sha, HalfVector>>;  // kg_chunks + kg_pending_vectors
pub async fn save_pending(db: &PgPool, job: i64, model: i16, v: &[(Sha, Vec<f32>)]) -> Result<()>;
pub async fn apply(db: &PgPool, repo: Uuid, job: i64, s: &Snapshot, changed: &Changed, model: Option<&Model>) -> Result<serde_json::Value>; // one tx
// embed.rs [C3]
pub struct EmbedConfig { pub base_url: String, pub model: String, pub dims: Option<i32>, pub api_key: Option<String>, pub batch: usize, pub concurrency: usize, pub max_chars: usize, pub query_prefix: String, pub timeout: Duration }
pub enum EmbedError { Transient(String), Fatal(String), Dims { expected: i32, got: usize } }
impl Embedder { pub fn new(c: EmbedConfig) -> Self; pub async fn embed(&self, inputs: &[String]) -> Result<Vec<Vec<f32>>, EmbedError>; pub async fn query(&self, q: &str) -> Result<Vec<f32>, EmbedError>; } // query: prefix + LRU(1024, 10 min)
// query.rs [C4]   every fn takes the repo id the server's access check returned
pub async fn search(db: &PgPool, repos: &[Uuid], a: &SearchArgs, qvec: Option<&[f32]>, model: Option<&Model>, exact_max: i64) -> Result<Vec<Hit>>;
pub async fn find(db: &PgPool, repo: Uuid, name: &str, kind: Option<&str>, path: Option<&str>, page: &Paging) -> Result<(Vec<Symbol>, Option<String>)>;
pub async fn resolve(db: &PgPool, repo: Uuid, sel: &str) -> Result<Resolved>;     // One(Symbol) | Many(Vec<Symbol>) | None
pub async fn symbol(db: &PgPool, repo: Uuid, node: i64) -> Result<SymbolDetail>;
pub async fn neighbors(db: &PgPool, repo: Uuid, node: i64, dir: Dir, rels: &[Rel], depth: u8, cap: usize) -> Result<(Vec<Hop>, bool)>;
pub async fn path(db: &PgPool, repo: Uuid, from: i64, to: i64, rels: &[Rel], undirected: bool, max_depth: u8, cap: usize) -> Result<(Option<Vec<Hop>>, usize)>;
pub async fn outline(db: &PgPool, repo: Uuid, path: &str, page: &Paging) -> Result<(Vec<Symbol>, Option<String>)>;
pub async fn explain(db: &PgPool, repo: Uuid, target: Option<&str>) -> Result<Explain>;
// mentions.rs [C2]   shared by docs and memories
pub fn candidates(markdown: &str) -> Vec<Mention>;                                   // backticked identifiers, paths, task refs
pub async fn resolve_mentions(db: &PgPool, repos: &[(String /*alias*/, Uuid)], m: &[Mention]) -> Result<Vec<CodeRef>>;
// crates/server/src/kg/access.rs [C6]
pub struct CodeScope { pub project: Uuid, pub key: String, pub alias: String, pub norm_url: String, pub repo: Option<Uuid> /* kg_repos.id, None: not indexed yet */ }
pub async fn scope(c: &mut PgConnection, p: &Principal, project: &str, repo: Option<&str>) -> Result<CodeScope>;
pub async fn scopes(c: &mut PgConnection, p: &Principal, project: &str) -> Result<Vec<CodeScope>>;   // every repo of the pot
// crates/server/src/kg/enqueue.rs [C5]
pub async fn enqueue(c: &mut PgConnection, norm_url: &str, url: &str, sha: Option<&str>, reason: &str, by: Option<Uuid>) -> Result<Option<i64>>;
pub async fn orphan_if_unused(c: &mut PgConnection, norm_url: &str) -> Result<()>;
```

| chunk | files (only these) | can start | tests |
|---|---|---|---|
| **C0 upstream** | ADORSYS-GIS/lci-codegraph: section 9 items 1-3 | now | goldens for a docs fixture; `prepare_inputs` equals `embed_chunks`' inputs; existing goldens unchanged |
| **C1 schema + store** | root `Cargo.toml` (member), `crates/kg/{Cargo.toml, src/lib.rs, src/model.rs, src/models.rs, src/store.rs, tests/common.rs, tests/store.rs}`, `crates/server/migrations/0044_code_graph.sql`, `compose.yaml` (db image only), `.github/workflows/ci.yml` (postgres image only) | **now (first)** | apply twice = no change; one file edited → only its rows replaced, other node ids stable; file removed; vectors reused by `embed_sha` (no new pending rows); runtime HNSW index exists for the model and `explain` shows it used above `KG_EXACT_MAX`; model switch; orphan cascade; runs on PG 16 and 18 |
| **C2 extract** | `crates/kg/src/{extract.rs, qual.rs, digest.rs, mentions.rs}`, `crates/kg/tests/{extract.rs, fixtures/**}` | after skeleton | qual stable when lines shift; Rust impl quals; kinds; 1-based lines; `embed_sha` deterministic; module digest; ignore globs; tar.gz with top folder; mention candidates |
| **C3 embed** | `crates/kg/src/embed.rs`, `crates/kg/tests/{embed.rs, mock_embed.rs}` | after skeleton | batching; re-sort by `index`; 429 + `Retry-After`; 5xx retry then `Transient`; 400 → `Fatal` with body; dims mismatch; query prefix + cache |
| **C4 query** | `crates/kg/src/query/{mod.rs, search.rs, graph.rs, explain.rs}`, `crates/kg/tests/query.rs` | after skeleton (inserts rows by SQL in tests) | exact name ranks first; text-only without a model; vector lane; multi-repo fusion; neighbors depth/cycles/cap; path found / none / cap; outline order; cursor pages stable; explain root and module |
| **C5 worker + triggers** | `crates/server/src/kg/{mod.rs, enqueue.rs, fetch.rs, worker.rs}`, `src/lib.rs`, `src/main.rs` (`kg-worker`), `src/state.rs` (KG config), `src/repos.rs` (enqueue in `insert_repo`, orphan in `remove_repo`), `src/forge/events.rs` (`push`), `src/jobs.rs` (poll, lease reaper, orphan purge, retention), `crates/server/Cargo.toml`, `tests/kg_worker.rs` | after C1 merged | two pots add one url → one job; push on main enqueues, other branch ignored; same sha skipped; `KG_LOCAL_REPOS` fixture indexed end to end with the mock embedder; endpoint down → ready with `embedded < chunks` + `embed` job; failure → `kg.index_failed` decision in both pots, quiet window; lapsed worker lease re-queued; orphan after last remove, cleared on re-add; `assert_no_anonymous_events` |
| **C6 tools** | `schema/procedures/code.cstack`, `schema/types/code.cstack`, `schema/corntchap.cstack` (part lines), `schema/types/projects.cstack` (`RepoView.index`), `src/kg/access.rs`, `src/code_tools.rs`, `src/procs.rs` (new methods appended after `repo_page`), `src/what_now.rs` (code line), `src/mcp_compat.rs` (INSTRUCTIONS), `README.md` (Code graph section), `tests/code_tools.rs` | after C1; uses C4 | ACL: pot without the repo → NOT_FOUND, pot-URL token cannot read another pot's repo; repo defaulted when single, error lists names when several; not-yet-indexed answers `state: queued` without failing; every tool schema passes `tests/mcp_tools.rs`; usage recorded |
| **C7 memory graph** | `crates/server/migrations/0045_memory_graph.sql`, `src/memory_links.rs`, `src/pantry.rs`, `schema/procedures/memory.cstack`, `schema/types/memory.cstack`, `src/procs.rs` (memory methods only), `tests/memory_graph.rs` | after C1; code links need C6 `access.rs` (stub `to_symbol` resolution until then) | migration backfill (tags → repo, `PAY-12` → task, own task excluded); link/unlink rules and same-pot checks; supersedes hides the old one in recall; contradicts shown; hybrid recall with the mock embedder; code-anchored recall; cross-pot isolation; stale symbol link |
| **C8 console** | `console/src/components/{repos.tsx, pantry.tsx}`, new `console/src/components/{repo-index.tsx, memory-links.tsx}`, `console/src/lib/sources.ts` | after C6/C7 schemas merged (generated client) | stories for the index chip states and memory links; phone/tablet/desktop shots (`scripts/ui/shots.mjs`) |
| **C9 ops** | `deploy/k8s/{cluster.yaml, kg-worker.yaml, embeddings.yaml, kustomization.yaml}`, `deploy/README.md`, `compose.yaml` (embeddings profile), `Justfile` (`setup` prints `KG_EMBED_URL`) | now | `kubectl kustomize` renders; compose config valid; README steps for the extension on an existing CNPG cluster |
| **C10 later** | summaries job, Code page, codegraph rev bump with section 9 items | after C0-C8 | summary regenerated only when `digest_sha` changes; budget respected |

**Order:** C1 skeleton commit, then C1-C4, C9 and C0 in parallel; merge C1, then C2-C4; then C5 and C6 in parallel, then C7, then C8. Bump the codegraph rev when C0 merges upstream (only `extract.rs` mapping changes: kinds and quals from the new fields, `.md` sections). `procs.rs` is touched by C6 and C7 in separate regions; `lib.rs` by C5 and C6 (one line each).

## What corntchap takes from LCI, and what it does not

| LCI | here |
|---|---|
| one walk, `Chunk.node_id` ties a chunk to its symbol (ADR-0116) | same, `kg_chunks.node_id` |
| Neo4j for structure + pgvector for chunks (ADR-0003, 0089) | one Postgres: edge tables + pgvector; no Neo4j, no AGE |
| WRRF hybrid search (ADR-0114) | RRF in SQL over text, vector and name lanes |
| snapshot keyed by the commit actually indexed, readable only when complete (ADR-0120, 0050) | archive fetched by exact sha; `indexed_sha` flips inside the apply transaction |
| sweeper keeps the latest snapshot (ADR-0052) | only the latest snapshot exists; updated in place |
| paged writes, indexed identity (ADR-0117) | 5 000-row pages, `unique (repo_id, cg_id)` |
| index on default-branch push, dedupe in-flight | push + poll, one queued and one running job per repository |
| dimension guard: truncate on change | partial HNSW per model; switch by re-embedding through the hash cache |
| embeddings client: retry 429/5xx, `Retry-After`, re-sort by `index` (ADR-0018, 0039) | same rules in `kg::embed` |
| runner without DB access, internal API | the worker is the same trusted binary and writes Postgres directly |
| PR overlays (RFC-0002) | not built: main only |
| external memory MCP (RFC-0004) | memory is first-party (the pantry) and becomes a graph |

## Versions (checked 2026-12-08)

| what | version | source |
|---|---|---|
| lci-codegraph | 0.3.0, `main` = `a031b0f` (2026-09-14); not on crates.io (404); MIT; MSRV 1.88; tree-sitter 0.26; languages: Rust, Python, JS, TS/TSX, Java (+Spring), CrateStack, Scala, Dart, Swift graphed; JSON, Jinja2, Postgres parsed; `.md`/`.txt`/`.toml`/`.yaml` only as `text` windows | git, crates.io API |
| pgvector (extension) | 0.8.7 (2026-10-01); 1.0.0 released 2026-12-08 | git tags, CHANGELOG |
| pgvector images | `pgvector/pgvector:0.8.7-pg18-trixie` (2026-11-12), `1.0.0-pg18-trixie` (2026-12-08); also pg16/17 | Docker Hub |
| PGDG noble | `postgresql-16-pgvector` 0.8.7-2.pgdg24.04+1 (also 17, 18); `postgresql-18-age` 1.8.0~rc0 | apt.postgresql.org |
| CNPG image | `18.7-standard-trixie` (latest build `18.7-202612070809`), includes pgvector | ghcr.io, postgres-containers README |
| pgvector crate | 0.4.2 (2026-05-22), sqlx `>=0.8, <0.10` | crates.io |
| pulldown-cmark | 0.13.6 (2026-10-30), MSRV 1.71 | crates.io |
| tar | 0.4.46 (2026-05-18) | crates.io |
| tree-sitter-md | 0.5.4 needs tree-sitter 0.27 (0.5.3: 0.26) | crates.io |
| TEI | `cpu-1.10.1` (2026-12-02), Apache-2.0 | ghcr.io |
| Qwen/Qwen3-Embedding-0.6B | Apache-2.0, 1024 dims, 32k context | huggingface.co |
| cratestack-pg | 0.23.1 (2026-12-05); corntchap stays on 0.20.6 | crates.io |
