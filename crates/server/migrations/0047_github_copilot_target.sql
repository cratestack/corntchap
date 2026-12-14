-- GitHub Copilot Coding Agent (`github-copilot`) as a first-class, issue-free cloud wake target.
-- The cook stores only auth and optional defaults (model, custom_agent, fallback repo, api_url);
-- at wake time the server resolves {owner}/{repo} and base_ref dynamically from the pot's
-- repositories and ready tasks.
alter table wake_targets drop constraint wake_targets_type_check;
alter table wake_targets add constraint wake_targets_type_check
  check (type in ('relay', 'webhook', 'github-comment', 'claude-routine', 'coder', 'devin', 'github-copilot'));
alter table cloud_setups drop constraint cloud_setups_type_check;
alter table cloud_setups add constraint cloud_setups_type_check
  check (type in ('claude-routine', 'webhook', 'github-comment', 'coder', 'devin', 'github-copilot'));
alter table stations drop constraint stations_runtime_check;
alter table stations add constraint stations_runtime_check
  check (runtime in ('opencode', 'claude-code', 'codex', 'copilot', 'antigravity', 'other',
                     'webhook', 'github-comment', 'claude-routine', 'coder', 'devin', 'github-copilot'));
