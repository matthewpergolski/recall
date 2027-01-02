# Agent Instructions

These instructions are for Codex and other coding agents working on Recall.

## Purpose

Recall is a local-first macOS terminal app for meeting memory. It captures microphone and system/call audio, transcribes locally when possible, and can optionally generate summaries/actions with a headless CLI agent.

## Always Follow

- Keep Recall local-first and free-first.
- Do not add stealth recording behavior, permission bypasses, disguised capture flows, or hidden background capture.
- Do not commit private meeting data, model files, local tool binaries, build output, or memory-bank files.
- Use `rg` / `rg --files` for search.
- Use `apply_patch` for manual edits.
- Do not revert user changes unless explicitly asked.
- Keep changes scoped and incremental.
- Do not add a line that says an agent made something: no "Generated with ..." in a pull request, a release note, a comment, or a file, and no `Co-Authored-By` line for an agent in a commit.
- Do not force-push, rewrite pushed history, or skip hooks unless the user asks.
- Never invent a command or a test result. If you could not run a check, say so.

## Working

- State assumptions. If a request has two readings, ask. Do not pick silently.
- Write the minimum code for the asked task. No speculative features or extra abstraction.
- Touch only the task. No drive-by refactors or reformats. Match local style.
- Name the verify command before you edit. Run it.
- A test must check a behavior. Confirm that a new check can fail.
- If confused, stop and name the confusion.
- Ask first: a new dependency; anything that makes Recall use the network or download a model; a change to what is recorded or when; deleting a file you did not add; anything that touches secrets.

## Writing

For summaries, commit messages, and memory notes. Not for code or identifiers.

- One action per sentence. Active voice. Imperative for steps.
- Plain words, one meaning each. The same word for the same thing.
- A summary says what changed, why, the verify command and its result, and what was left alone.

## Features and Specs

A change is small when it touches one or two files and changes no rule of behavior: a wording change, a layout tweak, a typo. Make it, run the check that covers it, and stop.

Anything larger takes these steps:

1. Write a spec in `memory-bank/specs/YYYY-MM-DD-<feature>.md`: goal, behavior with the unhappy paths, out of scope, how we verify, ask-first items, risks. Do not write code yet.
2. Wait for an explicit yes. A reply that only answers a question is not approval. Write the date and the user's words of approval at the top of the spec.
3. Build what the spec says and nothing more. If the work shows the spec was wrong, stop and go back to the user.
4. Run the commands the spec named. Report what ran, what failed, and what you could not run.
5. Before a user-facing push, have a reviewer that did not write the code read the diff: a different headless agent. Give each finding one answer in writing: fixed, accepted with the reason, or rejected with the reason.
6. When the feature ships, add a line at the top of the spec: where it landed and what changed after approval. From then on the spec is frozen. It records what was agreed; `activeContext.md` records what is true now.

## Progressive Context

Read only the docs relevant to the task:

- Product scope: `docs/SPEC.md`
- Setup and first run: `docs/SETUP.md`
- Dependency sources and no-Brew setup: `docs/DEPENDENCIES.md`
- macOS audio capture: `docs/AUDIO_CAPTURE.md`
- Transcription behavior and limits: `docs/TRANSCRIPTION.md`
- Headless agent summaries/actions: `docs/AGENT_ANALYSIS.md`
- Moving the repo or installed binary: `docs/PORTABILITY.md`
- Going back to an earlier version: `docs/ROLLBACK.md` and `uv run scripts/versions.py`
- First real-call validation: `docs/FIRST_SESSION_TEST.md`
- Current roadmap: `docs/ROADMAP.md`

Public/user-facing documentation belongs in `README.md` and `docs/`.

## Memory Bank

The local `memory-bank/` is ignored by Git. It may contain private testing details and project-continuity state.

Maintain four core files:

- `activeContext.md`: current task/constraints, state, verified, not verified,
  next step, and waiting on the user. Rewrite stale sections; at most 60 lines.
  This is current state, not an append-only investigation log. Name the commit
  it describes as `HEAD abc1234`.
- `projectbrief.md`: stable purpose, constraints, and scope.
- `decisions.md`: append dated decisions, rationale, and evidence/scope.
  Mark superseded entries; do not log routine activity.
- `techContext.md`: an index. One line per subject file in `tech/` saying when
  to read it, and one line per spec in `specs/`. Durable lessons, reproduction
  commands, and testing caveats live in the subject files.

Specs live in `specs/`; "Features and Specs" above says when to write one and
when it is frozen.

If cairnkit is set up for this checkout (see `memory status`), run
`cairnkit check` at the start and at the end of a session and fix what it
reports. `./scripts/check.sh` runs that only when `cairnkit` is on PATH and
`memory status` succeeds; otherwise it skips silently. Legacy in-repo
`memory-bank/` alone is not cairnkit setup. Meet a limit by cutting, not by
packing more into a line.

Before non-trivial work, read activeContext and projectbrief if present, then
only relevant decisions, the subject files you need, and indexed specs.
On a fresh clone, create missing core files when needed from verified source/docs
and user instructions; mark unknowns. Older files are historical references,
not competing current-state instructions.

After implementation, a diagnostic result, a material decision, or a handoff
(and when explicitly asked to update memory):

1. Replace outdated status and next steps; remove claims no longer true.
2. Separate dated verification evidence from assumptions and untested behavior.
3. Record new decisions and durable lessons in their respective files.
4. Label temporary artifacts disposable; include recreation commands rather than
   relying on old temp binaries/paths. Do not store secrets or raw transcripts.
5. Move detail out of activeContext instead of appending more history, and
   add a new subject or spec to the techContext index in the same step.

Memory is checkout-local. Identify the checkout and source baseline in
activeContext; verify Git state before relying on it. It is authoritative only
for work in that checkout, not another worktree or a newer revision.
After a merge, reconcile durable decisions, technical findings, verification
scope, and open issues into the destination's memory. Do not blindly copy logs
or overwrite newer destination state. Git does not transfer ignored memory;
explicitly record pending handoffs.

## Architecture

- Rust owns CLI, TUI, session state, config, transcription orchestration, and analysis orchestration.
- Swift helper owns macOS-specific capture APIs.
- `ratatui` + `crossterm` power the terminal UI.
- Session artifacts are plain local files.
- Generated private artifacts live under `sessions/`.
- Local models and tool binaries live under `models/` and `tools/`.

## Verification

For Rust (and agent-facing) changes, run the one check entry point:

```sh
./scripts/check.sh
```

That runs, in order, and fails fast: `cargo fmt --check`, `cargo check`, `cargo test`, `cargo clippy -- -D warnings`, then optional `cairnkit check` only when cairnkit is on PATH and `memory status` shows a memory folder for this checkout (otherwise skipped silently; legacy `memory-bank/` alone does not trigger it), then a warning-only crate-version freshness reminder, then self-checks for `.githooks/commit-msg` and the cairnkit gate, then the identity, version, and optional PR-body scripts below. Prefer this over scattering the cargo bullets. macOS CI (GitHub Actions on `macos-*`) is an optional future and is not implemented here — runner minutes are the cost.

`scripts/check_version_freshness.sh` only prints a warning (exit 0) when `src/` or `capture-helper/` changed since the latest `v*` tag but `Cargo.toml` version did not. It does not rewrite `recall --version`; installed freshness already uses `RECALL_BUILD_COMMIT`. With no `v*` tags yet, it skips gracefully.

`./scripts/check.sh` runs `scripts/install-git-hooks.sh`, which sets `core.hooksPath` to `.githooks` when it is unset. A different path is left unchanged and the check fails. `pre-commit` checks a staged `Cargo.lock`. `commit-msg` runs `scripts/check_identity.py --commit-msg`. `pre-push` runs `scripts/check_version_bump.py` against the current `origin/main`, then `scripts/check.sh`. Do not use `--no-verify`.

`cargo test` already runs unit tests and `tests/cli_smoke.rs`, which invokes the compiled `recall` binary. Use that (or `cargo run -- <args>`) to verify CLI behavior from this checkout. Do not ask the user to `cargo install` or start a live meeting just to prove flag parsing, resume errors, or other non-TUI paths.

The interactive TUI needs a real terminal. Agent command output is not a TTY (`TERM=dumb`, piped stdin/stdout), so `cargo run` cannot drive the dashboard from this shell.

For a TUI smoke of capture/resume/session-mode changes, drive **Ghostty** through its own AppleScript (not System Events): `new window with configuration` to run `target/debug/recall --storage <temp> --consent provided --no-auto-analyze`, then `focus` and `send key` with press+release. **Enter** starts/ends a take; **Space** was unreliable. Identify the window by the id returned at create time (title stays `👻`). Close only that window. Do not quit Ghostty or touch the user's other tabs. Screen Recording and Accessibility are optional; without them, infer state from the temp session folder and `pgrep`. This is Ghostty-specific. Apple Terminal can `do script` to launch a command, but has no `send key`. There is no generic “any terminal” API.

### Feature capture tests

When the task is a capture, resume, transcription, or recorder-path change, agents may run a **short, obvious, throwaway** mic/system recording to verify the feature. This is standing permission for that kind of work only. Do not record during docs-only, CLI-parse, or unrelated changes.

Rules:

- Use a temp `--session-dir` / `--storage` under the system temp directory. Never write test captures into the user's real `sessions/`.
- Prefer the duration-limited Swift helper, which does not need a TUI:

```sh
swift run --package-path capture-helper recall-capture record-mic --session-dir /tmp/recall-agent-smoke --duration 3
swift run --package-path capture-helper recall-capture record-audio-tap --session-dir /tmp/recall-agent-smoke --duration 3
```

- Keep it a few seconds. Do not leave recorders running.
- Do not hide, disguise, or background-capture after the test. Delete the temp session when finished.
- Do not commit those files. macOS may still prompt for Microphone / System Audio Recording; if permission is denied, report that and stop rather than bypassing it.

The installed `~/.cargo/bin/recall` is a separate binary. Source edits are verified with `cargo test` / `cargo run`; install only when the user wants their shell `recall` command refreshed.

## Branches and releases

- `main` is what users get. `scripts/install.sh` clones it, and `recall update` installs `origin/main`. It changes only when Matthew says yes to a batch.
- `dev` holds finished work that waits for that yes. Start a branch from `origin/dev` and point its pull request at `dev`.
- A pull request may land on `dev` when its checks are green and a separate reviewer, who did not write it, has accepted it.
- Ask Matthew before a change lands when it can delete, overwrite, or move recordings, transcripts, or notes, or when it is on the "Ask first" list under "Working".
- All the work on `dev` since the last release is one batch. A batch has one version number, one step above `main`.

### Land a pull request on `dev`

Do not use GitHub's merge button. It makes GitHub the committer, and the identity check fails. Squash in a clean checkout instead:

```sh
git fetch origin
git switch --detach origin/dev
git merge --squash <head commit of the pull request>
git -c user.name='recall contributors' -c user.email=contributors@recall.invalid commit -m '<title> (#<number>)'
git push origin HEAD:dev
```

Then close the pull request by hand, with a comment that names the new commit on `dev`. GitHub shows it as closed, not merged. Check that the run on `dev` is green.

### Release `dev` to `main`

A release moves `main` forward to a commit on `dev`. Do not squash and do not use a pull request, so that both branches keep the same history.

1. Check that the run on `dev` is green at the commit you will name.
2. Ask Matthew. Name the exact commit and what the batch brings. Only Matthew's yes to that named batch counts.
3. Push exactly that commit from a clean checkout, also when `dev` has moved on since:

```sh
git fetch origin
git switch --detach <approved commit>
./scripts/check.sh
git push origin <approved commit>:main
```

If `check.sh` fails, do not push. If Git refuses the push because `main` has a commit that `dev` lacks, stop and ask. Do not force it.

## Versioning

`recall --version` is `CARGO_PKG_VERSION` of the running binary. Installed freshness is the embedded git commit (`RECALL_BUILD_COMMIT`), not the crate version.

`recall update` already-up-to-date uses that running version. After a refresh or fast-forward install, print the checkout crate version from `cargo metadata` (`packages[].version` where `name == "recall"`), not the old binary's compile-time version.

`scripts/check_version_bump.py` compares `Cargo.toml` with the current `origin/main`, also for a pull request into `dev`. A push to `main` is compared with what `main` was before it. A `src/` change must carry the patch version one above `main` (`x.x.Z+1`). If `dev` already has that version, keep it. `Cargo.lock` must match. If `main` already has that version, set the next patch. Any other bump fails unless the PR has the `semver:minor` or `semver:major` label. Matthew applies that label. In a batch with such a bump, every later pull request needs the label too, also a docs-only one. CI reads the label. A local bigger bump sets `RECALL_SEMVER_LABEL` to the same label; CI ignores the variable. Do not add a public changelog unless the user asks.

For docs-only changes, run:

```sh
git diff --check
```

For Swift helper changes, run from `capture-helper/`:

```sh
swift build
swift run recall-capture list-sources
```

In sandboxed Codex sessions, SwiftPM may need elevated execution because it uses normal macOS sandbox/cache paths.

## Pull requests

Open a pull request when the user asks, with `gh pr create --base dev`. "Branches and releases" above says when and how it lands. Never merge one into `main`. Do not create a tag unless the user asks. `recall update` still installs from `origin/main`.

The body check is `scripts/pr_body_check <file> --head <sha>`. `--fix` drops a Cursor wrapper. Commit trailers are `scripts/check_identity.py --commit-msg`. The version rule is `scripts/check_version_bump.py`. CI calls those scripts.

## Installed Command

Source edits do not automatically replace the user's installed `~/.cargo/bin/recall` command. Do not install, commit, push, or run the networked updater unless the user requests it.

For a clean end-user checkout after a release has moved `main`, `recall update` verifies and updates `origin/main`, runs tests, builds the Swift helper, and reinstalls the command. During active development in a dirty checkout, verify normally and use `cargo install --path . --locked` only when the user asks to refresh the installed binary.

## Skills

Codex skills are reusable capabilities installed outside this repo, commonly under the user's Codex skills directory. They are not the same thing as `AGENTS.md` and do not belong in `.agents/` by default.

Use relevant installed skills only when the task matches them. If this project later needs a custom reusable skill, create it intentionally as a Codex skill and keep project-specific continuity in `memory-bank/`.
