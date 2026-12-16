# Export a meeting

Export a meeting lets a user write one portable Markdown file that contains the meeting document and the transcript body.

## Sub-features

- `export-default` writes `meeting-export.md` inside the session directory.
- `export-named` writes the same document to a path the user chooses.
- `export-text` includes the meeting title and the full transcript section.

## How to get to it (user POV)

- Run `recall export latest`.
- Run `recall export latest --output <path>` to choose the file.

## Driving it with verify-recall

Preconditions:

- `verify-recall doctor` exits 0.
- The run storage directory has one session from `verify-recall recall -- start --title "Design Sync" --consent provided`.
- That session has `meeting.md` and `transcript.md` ( `recall start` writes both ).

- **Default path.** Run `verify-recall recall -- export latest`. Exit code is 0. Stdout is `Recall export written to` plus `<session>/meeting-export.md`.
- **File body.** That file's text contains `# Design Sync`, `Exported by Recall`, and `# Full Transcript`.
- **Named path.** Run `verify-recall recall -- export latest --output <run>/design-sync.md`, using the run directory and not the storage directory's parent outside temp. Exit code is 0. The named file contains the same three strings.

## Gotchas

- `recall open` launches the macOS handler for `meeting.md` or a folder. It is a different action. Do not call export verified because a file opened.
- Export fails when `meeting.md` or `transcript.md` is missing. A folder that is not a session is not a pass.
- The default output sits inside the temp session. Copy the proof text out before `verify-recall cleanup` deletes storage. Do not copy audio.
- `--output` must be a path the run may write. Do not write into the user's `sessions/` or home Desktop as the proof.
