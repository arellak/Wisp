# Shared agent instructions

These rules apply to every agent working on this repository, including delegated agents. Delegating agents must pass on these rules.

Repository: https://github.com/arellak/Wisp

## Before each issue

- Read [CONTRIBUTING.md](CONTRIBUTING.md) and the relevant [ADRs](docs/adr/README.md).
- Follow the milestone and dependency order, and the claim rules. Keep changes within the claimed issue's scope.

## Bug reports and test cases

- Whenever you discover a bug, document a concrete test case in its GitHub issue immediately, including bugs found during reviews.
- Check for an existing report first. Add a `Test cases` section or comment there instead of creating a duplicate.
- Each case states the affected commit and platform, prerequisites, numbered reproduction steps, expected and observed behavior, and the assertions that distinguish the failure from the fixed behavior.
- Distinguish an executed reproduction from a proposed one. Never claim that an unrun case reproduced the bug or passed.
- When fixing, add an automated regression test where feasible and reference it in the issue.

## Blocked work

- Before starting, check native **Blocked by** relationships, `status:needs-decision` and other open prerequisites.
- Record real prerequisites as native GitHub Blocked by relationships (`POST /repos/arellak/Wisp/issues/{n}/dependencies/blocked_by` with the blocker's numeric `id`). Do not invent blocker labels.
- Document the reason and a concrete unblocking condition in the issue's *Dependencies* section.
- When a prerequisite closes, recheck its dependents.

## Local resources and cleanup

The owner's machine is the dev machine. Keep it usable.

- Never run `wsl --shutdown`. It kills every distro the owner runs. (The owner may approve it to recover a broken WSL; ask first.)
- Never touch the shared WSL utility VM's global state during development: no `nsenter -t 1`, no writes to the root cgroup or to global sysctls outside a Wisp-owned cgroup subtree. Only one agent at a time runs WSL experiments that change VM-global state (#78).
- Never touch WSL distros other than `wisp` and `wisp-test-*`. Never start, stop or modify Docker Desktop or its distros (`docker-desktop`, `docker-desktop-data`); migration code reads its data only through documented, read-only paths.
- Migration (#57) is tested against a second `wisp-test-*` engine standing in for Docker Desktop's engine (both speak the same Docker API). Running the real Docker Desktop scenarios from `docs/research/docker-desktop-layout.md` needs the owner's explicit go-ahead each time.
- Never create or edit `%USERPROFILE%\.wslconfig` without the owner's explicit confirmation (#34).
- Test distros are named `wisp-test-<purpose>` and are unregistered after the run, also on failure. Test pipes use unique names. Use a temporary `WISP_HOME` in tests.
- Stop every background process you started (`wispd`, `wsl.exe` children, servers) before you finish.
- No blanket `docker system prune` or similar against an engine that might hold the owner's data.
- Bound build parallelism (`-j 2`) when other agents run at the same time.
- Disk space: one `target` holds 15 to 55 GB. Keep each worktree's own `target` (a shared `CARGO_TARGET_DIR` makes worktrees overwrite each other's binaries, such as `xtask.exe` and `wispd.exe`, and run stale ones). Remove a worktree, its `target` and its branch as soon as its work is merged. Check free space before release or distro builds, and stop when less than 30 GB is free.
- Downloads go into `.cache/` (git-ignored) and are verified by SHA256.

## Issue traceability

- Use `GH-<number>` for issue references in code, and only where they explain a non-obvious reason.
- A commit that completes an issue includes `Fixes #<number>` in its body, one line per issue. Partial work uses `Refs GH-<number>` and states what remains.
- Open issues only in **arellak/Wisp**. Never create issues in upstream or other repositories.
