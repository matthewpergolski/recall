# Start a session folder

Start a session folder lets a user create a Recall session directory, with a title and consent, without opening the TUI or starting the capture helper.

## Sub-features

- `start-create` writes a session directory for a title and consent mode.
- `start-show` shows that directory as the latest session.
- `start-empty-audio` leaves `audio/` with no recording.

## How to get to it (user POV)

- Run `recall start --title "Design Sync" --consent provided`.
- Run `recall list` and `recall show latest` in the same storage directory.

## Driving it with verify-recall

Preconditions:

- `verify-recall doctor` exits 0.
- The run storage directory has no session titled `Design Sync`.

- **Create.** Run `verify-recall recall -- start --title "Design Sync" --consent provided`. Exit code is 0. Stdout contains `Recall session initialized`, `Title: Design Sync`, and `Consent: noted`, plus a `Path:` under the run storage.
- **Files.** The path's `meeting.md` first line is `# Design Sync`. `.recall/metadata.json` has title `Design Sync` and consent mode `noted`. `audio/` contains no m4a file.
- **Second view.** Run `verify-recall recall -- list` and `verify-recall recall -- show latest`. List stdout contains `Recall sessions in` and the `Path:`. Show stdout is that same path.

## Gotchas

- This command does not record. A missing m4a is the expected end state. Do not report it as a recorded take.
- `--consent provided` is stored and printed as `noted`.
- Without the helper, `recall start` writes `sessions/` in the current directory and may read the user's config. Use `verify-recall recall` so storage and config stay on the run.
- The run's places file stays empty because the storage path is under temp.
