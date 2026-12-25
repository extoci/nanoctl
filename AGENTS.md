# Agent instructions

Several agents push to this repo at the same time. Don't let your push undo someone else's work.

- Rebase onto the latest `origin/master` right before you open, update or merge a PR. Never merge a branch that was cut from an older master without rebasing it first.
- Before merging, run `git fetch origin && git diff --stat origin/master...HEAD` and read the file list. Every changed file should belong to your task. If a file you didn't touch is in the list, or the diff deletes or rewrites code another PR just added, your branch is stale. Rebase and recheck.
- Resolve rebase conflicts by keeping both sides' intent, not by taking your copy of a file wholesale.
- Never force-push `master`, and never push a branch to `master` without checking the diff as described above.
- If you find that earlier work was lost, restore it from the original commit in a separate PR, and say which PR overwrote it.
- Every single PR title must be formatted conventionally. Examples: `feat(ios): support 4K streams over HEVC` or `fix(agent): memory leak in [whatever]`. Merge PRs when they are CI-green (if applicable and you have user permission). Commits can be named in any way, but conventional commits with scope are recommended.
- All synthetic benchmarks must be realistic in what they attempt to measure. For example, a benchmark/test reviewing an update to bitrate/quality must be ran on a scene that's realistic enough in examples like gaming or scrolling. It's better to even go harder than what the user will end up doing with it, just to be safe.
- `nanoctl` is not built for Linux. To be as honest as possible: **we do not care about Linux** when reviewing code. Nothing should be prevented from shipping because "it won't build on Linux".
- When filing a PR, at the bottom of its body description please include your operating system. A simple "This PR was written on macOS 26" or "This PR was written on Windows Server 2020" works.
- Start every PR description with a short, plain-language `## TLDR / ELI5` section (easy to scan, minimal jargon) explaining what improved, how you verified zero regressions, and key before/after numbers from realistic benchmarks (e.g. gaming/scrolling). Assume the user has _BAD_ ADHD and also has 10 other PR tabs open at the same time. Reduce their cognitive load so they can think better and, as a result, you and the user can collaborate better.
- Keep the ELI5 focused on user-visible impact (speed, quality, latency, CPU/RAM, or DX) before the technical `## Summary` and verification details.

## Shared machine

Agents share one machine, and its disk has reached 96% full. Don't make other agents wait for your builds.

- Run one heavy job at a time: a release or LTO build, a full test suite, or anything over about 1 GB of RAM. Run it as `flock /tmp/nanoctl-heavy.lock <command>` so it waits its turn. On a machine without `flock`, check for running `cargo` and `rustc` processes first.
- While you work, run only the tests for the code you changed, e.g. `cargo test --features udp udp_transport::`. Run the full suite once, before you push.
- Reuse your checkout's build directory. Don't point `CARGO_TARGET_DIR` at a new temporary directory for each check: every new one recompiles all dependencies (about 170 CPU-seconds and 900 MB for the agent's tests).
- Check free space with `df -h .` before a large build. Below 10 GB, delete your own leftovers first, and ask the user if that isn't enough.
- Reviewers should read the CI results instead of rebuilding a PR whose checks already passed, unless they need to reproduce a specific problem.
- Never delete build files, worktrees or caches that another agent might be using.
