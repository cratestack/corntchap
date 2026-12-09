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

-- Who may read a private repository's graph: the team of the first pot that added the repository (the add that
-- caused the fetch) and the teams a super-admin shared it with (share_repo_index). A public repository is
-- readable by every pot that has it, whatever its team.
create table kg_repo_teams (
  repo_id uuid not null references kg_repos(id) on delete cascade,
  team_id uuid not null references teams(id) on delete cascade,
  primary key (repo_id, team_id)
);
create index kg_repo_teams_team on kg_repo_teams (team_id);

create table kg_jobs (
  id bigint generated always as identity primary key,
  repo_id uuid not null references kg_repos(id) on delete cascade,
  kind text not null default 'index' check (kind in ('index','embed')),
  sha text,                                 -- null: the branch head when the job starts
  full_rebuild boolean not null default false,
  reason text not null check (reason in ('repo_added','push','poll','manual','retry','model','migration')),   -- model: a rebuild after kg-reembed switched the embedding model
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
  digest_sha bytea not null,                -- of the above
  summary text, summary_model text, summary_sha bytea, summarized_at timestamptz,   -- reserved: nothing writes a summary yet
  primary key (repo_id, path)
);

-- Hard cutover: every repository a pot already has is indexed once.
insert into kg_repos (norm_url, url)
select distinct on (norm_url) norm_url, url from project_repos order by norm_url, created_at;
insert into kg_jobs (repo_id, reason) select id, 'migration' from kg_repos;
-- The team of the first pot that had each repository may read its graph (any other team asks a super-admin to
-- share it, or the repository turns out public at the first index).
insert into kg_repo_teams (repo_id, team_id)
select distinct on (k.id) k.id, p.team_id
from kg_repos k
join project_repos r on r.norm_url = k.norm_url
join projects p on p.id = r.project_id
order by k.id, r.created_at, r.seq;
