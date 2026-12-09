-- One station, one fire: a station (or a relay wake target) may be bound to the fire (relay) that
-- serves it. A wake for a bound station reaches only that fire; unbound ones still go to every
-- fire of the owner. Deleting a fire unbinds what it served.
alter table stations add column fire_id uuid references principals(id) on delete set null;
alter table wake_targets add column fire_id uuid references principals(id) on delete set null;
-- the relay target a worker mint made for its cook; mints touch only that one, never a target the owner added
alter table wake_targets add column worker_managed boolean not null default false;
create index stations_fire on stations (fire_id) where fire_id is not null;
create index wake_targets_fire on wake_targets (fire_id) where fire_id is not null;

-- Workers: a pool is a signing key that may mint cooks (one cook + one fire per worker) in one pot.
-- The server keeps the Ed25519 public key; the private key never leaves the pool's deployment.
create table worker_pools (
  id uuid primary key default gen_random_uuid(),
  name text not null unique,
  owner_id uuid not null references principals(id) on delete cascade,
  team_id uuid not null references teams(id) on delete cascade,
  project_id uuid not null references projects(id) on delete cascade,
  agent_kind text not null default 'opencode',
  name_prefix text not null,
  max_workers int not null default 10 check (max_workers between 1 and 1000),
  max_leases int not null default 1 check (max_leases between 1 and 100),
  public_key bytea not null check (octet_length(public_key) = 32),
  disabled_at timestamptz,
  created_at timestamptz not null default now()
);
create index worker_pools_owner on worker_pools (owner_id);

-- One row per minted worker. `pool_id` is null for a worker a person minted directly (then
-- `worker` is the cook's name). A cook or fire that was deleted meanwhile leaves the row with a null
-- id: the next mint recreates it.
create table workers (
  id uuid primary key default gen_random_uuid(),
  pool_id uuid references worker_pools(id) on delete cascade,
  owner_id uuid not null references principals(id) on delete cascade,
  worker text not null,
  cook_id uuid references principals(id) on delete set null,
  fire_id uuid references principals(id) on delete set null,
  created_at timestamptz not null default now(),
  minted_at timestamptz not null default now()
);
create unique index workers_pool_worker on workers (pool_id, worker) where pool_id is not null;
create unique index workers_owner_worker on workers (owner_id, worker) where pool_id is null;

-- Single-use request nonces of pool-signed calls; only the last few minutes matter.
create table worker_mint_nonces (
  pool_id uuid not null references worker_pools(id) on delete cascade,
  nonce text not null,
  at timestamptz not null default now(),
  primary key (pool_id, nonce)
);
create index worker_mint_nonces_at on worker_mint_nonces (at);
