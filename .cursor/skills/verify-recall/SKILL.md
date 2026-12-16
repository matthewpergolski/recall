---
name: verify-recall
description: Drive Recall's macOS terminal UI and CLI the way a user does, on a disposable temp storage directory. Use to launch the TUI in Ghostty, run doctor, prove a mapped feature, capture evidence, and clean up without touching real sessions.
---

# Verify Recall

Recall's primary surface is the macOS terminal UI (`recall` with no subcommand). The same binary also has short CLI commands (`start`, `list`, `show`, `export`, `sources`, `doctor`). Verification drives the checkout's `target/debug/recall`, never `~/.cargo/bin/recall`.

Two runs must not share storage. Each run gets its own temp directory. Recall skips temp paths when it updates the session-places list, and the helper still points `RECALL_SESSION_PLACES` and `XDG_CONFIG_HOME` at that run so a mistake cannot read the user's config or append to their places list. A config file may set `storage_dir`, `keep_audio = false`, and `auto_analyze`. The helper does not load that file.

Do not point `--storage` at a checkout's `sessions/` directory. That tree is real meeting data. Do not quit Ghostty. Close only the window id this run created.

The feature map is [features/README.md](features/README.md). Keep it honest with `/maintain-verification-skill` when the app's user paths change.

## Launch

Build once from the repo root:

```sh
.cursor/skills/verify-recall/scripts/verify-recall build
```

That runs `cargo build` and, when `capture-helper/.build/.../recall-capture` is missing, `swift build --package-path capture-helper`.

Start a run:

```sh
eval "$(.cursor/skills/verify-recall/scripts/verify-recall init)"
```

`init` creates a directory under `$TMPDIR` named `recall-verify.*` with `storage/`, an empty `config/`, and an empty `session-places.txt`. It prints `export RECALL_VERIFY_RUN=...`. Later commands in that shell read the variable.

The TUI launch is a visible Ghostty window titled `Recall verify`. There is no long-lived server. Ready means a live pid is `target/debug/recall` and its command contains this run's `--storage` path. Ghostty reports the foreground pid as `login` running `launch.sh`; Recall is that process or its child. `launch-tui` waits for the Recall pid, then returns it. The window runs:

```sh
target/debug/recall --storage <run>/storage --consent provided --no-auto-analyze --no-live-transcript --title "<title>"
```

with `XDG_CONFIG_HOME=<run>/config` and `RECALL_SESSION_PLACES=<run>/session-places.txt`.

```sh
.cursor/skills/verify-recall/scripts/verify-recall launch-tui --title "Verify take"
```

Ghostty's command is `<run>/launch.sh`, which execs that argv. The window stays open after the process exits (`wait after command`). Teardown is `verify-recall close` or `verify-recall cleanup`.

CLI commands are not a window. `verify-recall recall -- <args>` runs the same binary with the same env and prepends `--storage <run>/storage`. Do not pass `--storage` yourself.

## Doctor

Run this before driving, and again after launch when the TUI looks wrong:

```sh
.cursor/skills/verify-recall/scripts/verify-recall doctor
```

It is read-only. It passes only when all of these are true:

- `RECALL_VERIFY_RUN/state.env` exists.
- The storage path canonicalizes under `/tmp`, `/private/tmp`, `/var/folders`, or `$TMPDIR`, and not under the repo.
- `target/debug/recall` is executable and `recall --version` equals `recall <version>` from `Cargo.toml`.
- The places file and config home are inside the run directory, and `config/recall/config.toml` does not exist.
- `recall doctor` exits 0 and its stdout contains `Recall doctor` and `Core tools:`.
- If a window id is already recorded: Ghostty still has that window, and `target/debug/recall` is that foreground pid or its child, with this storage path on its command line.

`recall doctor` prints the cwd `sessions/` path (or the config path, which this run leaves unset). That line is not the drive storage. The drive storage is the temp path `doctor` prints as `storage`.

Doctor does not start a recording and does not launch Ghostty when no window id is stored.

## Drive

The harness is Ghostty's own AppleScript (`new window`, `send key` press then release, `close window`) plus the debug binary. Keys are names Ghostty accepts: `enter`, `q`. Space does not start or end a take. Send keys only to the window id `launch-tui` printed.

```sh
.cursor/skills/verify-recall/scripts/verify-recall send-key enter
.cursor/skills/verify-recall/scripts/verify-recall wait session
.cursor/skills/verify-recall/scripts/verify-recall wait audio
.cursor/skills/verify-recall/scripts/verify-recall send-key q
.cursor/skills/verify-recall/scripts/verify-recall wait exit
.cursor/skills/verify-recall/scripts/verify-recall recall -- list
.cursor/skills/verify-recall/scripts/verify-recall recall -- show latest
```

`wait session` prints the session directory once `.recall/metadata.json` exists. `wait audio` prints one non-empty `audio/*.m4a`. `wait exit` returns when the recorded recall pid is gone.

Stable handles are the CLI phrases, not cursor positions:

- `Recall session initialized` and `Consent: noted` from `recall start` (`--consent provided` is stored as `noted`).
- `Recall sessions in <storage>` or `No Recall sessions found in <storage>` from `recall list`.
- The session path alone from `recall show latest`.
- `Recall export written to` from `recall export`.
- `Recall sources` and a `Microphones:` section from `recall sources`.
- Helper stdout JSON with `"type": "source_list"` from `recall-capture list-sources`.

Recipes live in [features/](features/). A path that is not in the feature file is not a pass for that feature.

## Evidence

Proof is the user action and the stored result. For a TUI take that means the key that started it, the key that ended it, a non-empty audio file, and a second view from `recall list` and `recall show latest`. A toast or a process that is merely alive is not enough. Do not copy audio, `transcript.md` body, or model files into the proof.

`verify-recall capture record-take` writes:

`.cursor/skills/verify-recall/proof/record-take/<run-id>/`

- `command.txt` — feature, run id, title
- `doctor.txt` — `recall doctor` stdout when doctor already ran
- `list.txt`, `show.txt` — CLI stdout
- `metadata.txt` — title, consent mode, status only
- `meeting.txt` — first line of `meeting.md`
- `files.txt` — paths and byte sizes, no file bodies
- `isolation.txt` — places file still empty, checkout `sessions/` unchanged

The command fails unless the title is `Verify take`, consent is `noted`, the meeting heading is `# Verify take`, and some `audio/*.m4a` size is greater than zero. Home-directory prefixes are rewritten to `$HOME`.

That directory is outside the temp storage tree. Cleanup must leave it in place. Do not commit audio. Text proof from a run may be committed when it has no transcript body.

Screen Recording is optional. When it is missing, infer state from the session folder and the foreground pid, as `AGENTS.md` describes. Do not take a full-desktop screenshot.

Mocks: none. The TUI starts the Swift capture helper the same way a user session does. `--no-auto-analyze` skips the headless agent. It does not skip transcription after Enter ends the take. `--no-live-transcript` turns off the live speech pane for this journey. Do not report that pane as verified.

## Cleanup

```sh
.cursor/skills/verify-recall/scripts/verify-recall cleanup
```

Cleanup closes the recorded Ghostty window id only, then signals processes whose command line contains this run's storage path (the recall process, `recall-capture`, and a detached `.recall/work/postprocess.sh`). It does not `pkill` by the name `recall` or `Ghostty`, and it does not quit Ghostty. It then deletes the temp run directory, including storage.

If `capture` set an evidence directory, cleanup fails when that directory is missing or when storage still exists. Evidence is never inside the deleted tree.

Run cleanup after a failed attempt too, so a window and recorder are not left up. `verify-recall close` closes the window and leaves storage in place for inspection.

## Helpers

| Script | Role |
| --- | --- |
| `scripts/verify-recall` | Entry point. `init`, `build`, `doctor`, `launch-tui`, `send-key`, `wait`, `recall`. |
| `scripts/ghostty.applescript` | One Ghostty window: `new-window`, `send-key`, `pid`, `exists`, `label`, `close`. |
| `scripts/proof.sh` | `sources`, `capture`, `close`, `cleanup`. `verify-recall` execs this. |
| `scripts/common.sh` | Shared run state. Sourced, not executed. |

```sh
.cursor/skills/verify-recall/scripts/verify-recall help
osascript .cursor/skills/verify-recall/scripts/ghostty.applescript exists "<window-id>"
```

`common.sh` has no CLI. The state file is `$RECALL_VERIFY_RUN/state.env`.
