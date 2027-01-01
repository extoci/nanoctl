# Agent instructions

Several agents push to this repo at the same time. Don't let your push undo someone else's work.

- Rebase onto the latest `origin/master` right before you open, update or merge a PR. Never merge a branch that was cut from an older master without rebasing it first.
- Before merging, run `git fetch origin && git diff --stat origin/master...HEAD` and read the file list. Every changed file should belong to your task. If a file you didn't touch is in the list, or the diff deletes or rewrites code another PR just added, your branch is stale. Rebase and recheck.
- Resolve rebase conflicts by keeping both sides' intent, not by taking your copy of a file wholesale.
- In a new worktree on Linux or macOS, run `bun run warm` before your first `cargo` command. It copies in the dependencies another worktree already compiled. `bun run test:agent` and `bun run build:agent` do this themselves. After building something they don't cover, such as the app, run `bun run warm --save` once so the next worktree starts from it.
- Never force-push `master`, and never push a branch to `master` without checking the diff as described above.
- If you find that earlier work was lost, restore it from the original commit in a separate PR, and say which PR overwrote it.
- Every single PR title must be formatted conventionally. Examples: `feat(ios): support 4K streams over HEVC` or `fix(agent): memory leak in [whatever]`. Merge PRs when they are CI-green (if applicable and you have user permission). Commits can be named in any way, but conventional commits with scope are recommended.
- A version bump is green when the `master` commit it is based on is green. If the PR changes only version lines, don't wait for its own checks: merge it as soon as `master` is green, then push the `vX.Y.Z` tag on the merge commit right away. `release.yml` waits for that commit's build and publishes nothing if it fails. Releases still need the user's permission.
- Don't hold your turn open for CI. No `gh run watch`, `gh pr checks --watch` or `sleep` loops: push, start the next piece of work, and look again when it is done. If nothing else is left, use your harness's PR watch or background wait, or say what is still running and end the turn. macOS jobs often queue for 15 minutes or more.
- Keep build caches when you clean up. `target` folders of a worktree still in use, `~/.cargo` and `~/.cache/nanoctl` are not leftovers, and deleting them makes the next build compile everything again.
- All synthetic benchmarks must be realistic in what they attempt to measure. For example, a benchmark/test reviewing an update to bitrate/quality must be ran on a scene that's realistic enough in examples like gaming or scrolling. It's better to even go harder than what the user will end up doing with it, just to be safe.
- Bandwidth is free. Streams go directly between the user's own devices, and the user already pays for the connection. Never lower the bitrate to save data. Aim for the maximum bitrate. "Reduce bandwidth" means fitting the same picture into fewer bits, so the room that frees up can carry more: better quality, more frames or a higher resolution. Saving bits without using them is not a win. The only reason to send less is that the connection can't carry it or that it measurably adds delay, and then climb back as fast as the connection allows. A bitrate that stays below the maximum on a connection that can carry more is a bug.
- Record a fuckton of useful info for debugging: timings, sizes, decisions and the reason for each one, errors, device and driver details. Don't turn intensive logging into malware. If the user types "banana", that a key arrived and how long it took is useful. "banana" is not. The same goes for clipboard contents, screen contents and sound.
- Set and forget. nanoctl recovers by itself, and nobody should have to turn the same thing on twice.
- Input comes first. Video, sound and logging never make a click, key or button press wait.
- Connections are direct. No nanoctl account, server or relay.
- Every Lab has to earn its place. Real use proves it and it becomes the default, or it gets deleted.
- Report the worst case, not only the average, and say what wasn't tested on real hardware. Passing CI doesn't prove that it feels better.
- Keep it short and plain in the app, in PRs and in replies.
- `nanoctl` is not built for Linux. To be as honest as possible: **we do not care about Linux** when reviewing code. Nothing should be prevented from shipping because "it won't build on Linux".
- When filing a PR, at the bottom of its body description please include your operating system. A simple "This PR was written on macOS 26" or "This PR was written on Windows Server 2020" works.
- Start every PR description with a short, plain-language `## TLDR / ELI5` section (easy to scan, minimal jargon) explaining what improved, how you verified zero regressions, and key before/after numbers from realistic benchmarks (e.g. gaming/scrolling). Assume the user has _BAD_ ADHD and also has 10 other PR tabs open at the same time. Reduce their cognitive load so they can think better and, as a result, you and the user can collaborate better.
- Keep the ELI5 focused on user-visible impact (speed, quality, latency, CPU/RAM, or DX) before the technical `## Summary` and verification details.
