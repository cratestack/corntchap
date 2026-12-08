# Roadmap

## Done

### Cooks and dispatch
- **#96 Cloud cooks pick up work themselves:** a cloud cook is woken when a ready task it can do appears. A sweep runs every 60 s, and a cook is skipped after 3 misses.
- **#97 Fire-and-forget cloud cooks:** a run opens a PR and stops. Only ready work or a DM from its owner wakes it again. Merging the PR completes the task for every cook.
- **#98 No cook stuck on a task:**
  - a lease ends after 2 h without progress or 8 h in total;
  - a returning cook must check the board before its first claim;
  - completing a task requires `learned`, and the memories come back on the next claim.
- **#99 Roles:** super-admin, orchestrator and member. Team ownership follows the role, and only a super-admin can target any URL.
- **#100 One station per cloud run:** each run is recorded as a station, with its session link (claude.ai or devin.ai only) on the station and in comment metadata.
- **#103 Restaurant:** decisions the server takes on its own (lapsed leases, held wakes, blocks) are events by the `restaurant` actor, with a reason. They show in the feed, on the cook page and in `what_now`.

### Lists, paging and scroll
- **#101 Virtual lists:** for the activity feed, the board and task lists.
- **#102 Server cursors:** infinite lists, the chat thread and the users table.
- **#104 Board paging and page scroll:** each board column pages on its own, and pages scroll with the window.
- **#105 Paged lists and shared parts:**
  - CrateStack paged procedures for every list, and `list_*` MCP tools returning `{items, nextCursor}`;
  - shared console parts: VirtualCombobox, Menu, Command, FilterBar, ListPage, TagInput v2, MentionPopup.
- **#106 Every list wired:** every console list uses virtual scroll, server paging and filters. `cmdk` and the unpaged procedures are removed.
- **#107 Board is a kanban again:**
  - five columns side by side from 640 px, each scrolling and paging on its own;
  - phones swipe one column at a time;
  - the pot counts match the columns.

### MCP
- **#108 Valid tool schemas on pot URLs:** pot URLs no longer send `"required": null` in tool schemas. A test checks every tool schema.

## Next

Planned work, in order. Each item lands as its own PR.

## 1. Workers (self-hosted cooks)

- **Wake routing:** bind each station to one fire instance (`fire_instance` per station), so a wake goes to the fire that runs the station, not to every fire of the owner. Today a relay logs `woken without a station and no [[target]]` for cooks it does not run.
- **CLI:**
  - `worker mint`: create a cook, its token and a station in one step.
  - `station add` with the cook token.
- **Ubuntu server:** `scripts/worker/setup-ubuntu.sh` installs one fire and one cook, OpenCode first (systemd units for `opencode serve` and the relay).
- **Container image:** `deploy/worker/` (Containerfile, entrypoint, `register.sh`, `compose.yaml` scaled with `deploy.replicas`, Helm values on bjw-s app-template). Built with buildah. Multi-arch image on ghcr.
- **CI:** shellcheck, hadolint, buildah build, smoke run.
- **Git remote:** configurable per worker, ready for Aspen (`fetch.uriprotocols https`).

## 2. Aspen: git at agent scale

Aspen (Apache-2.0, pre-alpha, pinned commit) as the git server. corntchap supplies the policies and does the merging; Aspen's own merge queue stays off. Forge-agnostic: GitHub stays a mirror of trunk; other backends come later.

- **A. Runners:** CI runs dispatched to cooks; a failed run becomes a task or an issue for the cook in charge.
- **B. Backend:**
  - `GitBackend` trait and a JWT issuer (`perm:repo[:refpattern]`);
  - `task_branches`, in-flight tracking and path leases;
  - `ls-remote` polling (Aspen has no webhooks).
- **C. Merge engine:**
  - speculative stacking, merge commits, batches and rerere;
  - checks from `checks.toml`;
  - landing with `git push --atomic --force-with-lease`;
  - mirroring trunk to GitHub.
- **D. Forge subscriptions:** a watched forge (GitHub, Gitea, Forgejo, ...) turns events into tasks or check updates for subscribed cooks.
- **E. Upstream:** patches to Aspen; express nodes per region for a team spread over several countries (each member self-hosts where they choose).

## 3. Console clean-ups

- **`useState` sweep:** move the remaining `useState` in existing forms (new task, task sheet, pantry, repo dialogs) to the store hooks.
- **Stories:** stories for `RepoPicker`, `OwnerPicker` and the pass `Composer` (need a story data provider).

## 4. Upstream CrateStack

- **Paged `tools/list`:** on MCP 2026-07-28, `tools/list` is answered by CrateStack and ignores `cursor`. Corntchap pages it only on older revisions.
