-- The pantry as a graph (docs/plans/knowledge-graph.md, section 4): memories get a vector and typed links
-- to other memories, tasks and code. Code is linked by the repository's norm_url + path + qualified name
-- (kg_nodes.qual), never by a row id, so a link survives re-indexing; it is resolved at read time.
alter table memories
  add column model_id smallint references kg_models(id),
  add column embedding halfvec,
  add column embedded_at timestamptz;      -- dirty when null, older than updated_at, or another model
create index memories_dirty on memories (project_id) where embedded_at is null;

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
from memories m join project_repos r on r.project_id = m.project_id and lower(r.name) = any(m.tags)
on conflict do nothing;

-- Task references in the body (PAY-12): relates_to that task. The task it was learned on stays memories.task_id.
insert into memory_links (memory_id, rel, to_task, origin)
select distinct m.id, 'relates_to', t.id, 'migration'
from memories m
join projects p on p.id = m.project_id
cross join lateral regexp_matches(m.body, '\m' || p.key || '-([0-9]{1,9})\M', 'gi') as x(g)
join tasks t on t.project_id = m.project_id and t.number = x.g[1]::bigint
where t.id is distinct from m.task_id
on conflict do nothing;
