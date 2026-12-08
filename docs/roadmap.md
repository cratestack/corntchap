# Roadmap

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
