# Recall verification map

This directory is the maintained source for verifying Recall's user-facing behavior. Read this index, then drive one feature file. The harness is `verify-recall` (see [../SKILL.md](../SKILL.md)).

## Baseline preconditions

- Build `target/debug/recall` with `verify-recall build`.
- `eval "$(verify-recall init)"` so `RECALL_VERIFY_RUN` points at a temp run.
- `verify-recall doctor` exits 0 and prints that temp storage path.
- `XDG_CONFIG_HOME` is the run's empty config directory. `RECALL_SESSION_PLACES` is the run's empty places file.
- Ghostty.app is installed for TUI features. CLI features do not open a window.
- Never drive `~/.cargo/bin/recall` or a checkout `sessions/` directory.

## Driving conventions

- Start every recipe from the baseline unless it names a session that an earlier step in that same recipe created.
- Treat every command as literal. Keep quoted titles and flags unchanged.
- TUI keys go through `verify-recall send-key`. CLI argv goes through `verify-recall recall --`.
- `--consent provided` is stored as consent mode `noted`. Assert `noted`.
- Restore nothing in the user's config. Delete the temp run with `verify-recall cleanup`. Do not remove `proof/`.

## Proof and skip reporting

- Capture the user action and the resulting files, not only a running process.
- TUI proof includes the key sequence, a non-empty audio file size, and `recall list` plus `recall show latest`.
- CLI proof includes the command, stdout, and exit code.
- Record the feature id and the entry point with the artifacts.
- Report an unreachable entry point with the command you ran and the unmet precondition.
- Do not report a skipped entry point as verified through a different path.

## Feature entry contract

Each feature file starts with an H1 and one paragraph, then exactly four H2 sections: `Sub-features`, `How to get to it (user POV)`, `Driving it with verify-recall`, and `Gotchas`.

## Features

- [Record a take](./record-take.md) covers the TUI Enter start, Enter end, and quit path.
- [Start a session folder](./start-session.md) covers `recall start` without opening the TUI.
- [List sessions](./list-sessions.md) covers `recall list` and `recall show latest`.
- [Export a meeting](./export-meeting.md) covers `recall export` to one Markdown file.
- [Capture sources](./capture-sources.md) covers `recall sources` and the Swift helper source list.
