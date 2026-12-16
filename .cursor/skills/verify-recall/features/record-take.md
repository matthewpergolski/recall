# Record a take

Record a take lets a user open Recall, press Enter to record microphone and system audio into a new session, press Enter to end that take, and quit, then find the same session from the CLI.

## Sub-features

- `record-open` opens the TUI ready to record, with consent already provided.
- `record-start` creates a session and starts the capture helper when Enter is pressed.
- `record-end` stops the take when Enter is pressed again and leaves a non-empty audio file.
- `record-quit` leaves the session folder in place after `q`.
- `record-show` lists and shows that session from the CLI.

## How to get to it (user POV)

- Run `recall --consent provided --title "Verify take"` in Ghostty and press Enter.
- The same Enter key ends the take. `q` quits.
- After quit, `recall list` and `recall show latest` show the folder that was just recorded.

## Driving it with verify-recall

Preconditions:

- `verify-recall doctor` exits 0 before launch.
- The run storage directory is empty.
- Ghostty.app is installed.
- No session titled `Verify take` is already in that storage.

- **Open the TUI.** Launch the visible window. Run `verify-recall launch-tui --title "Verify take"`. Stdout contains `window` and `pid`. That pid's command is `target/debug/recall` with this run's `--storage`. Ghostty's own foreground pid may be `login` running `launch.sh`; the printed pid is Recall. A second `verify-recall doctor` exits 0 and prints that same pid. The window title override is `Recall verify`.
- **Start the take.** After the second doctor passes, pause one second so the TUI event loop is up, then press Enter. Run `verify-recall send-key enter`, then `verify-recall wait session`. The printed directory contains `.recall/metadata.json` with title `Verify take` and consent mode `noted`.
- **Keep it visible.** Leave that Ghostty window in front for about 3 seconds while the pid is still running. Do not hide the window.
- **End the take.** Press Enter. Run `verify-recall send-key enter`, then `verify-recall wait audio`. The printed path is a non-empty `audio/*.m4a`.
- **Quit.** Press `q`. Run `verify-recall send-key q`, then `verify-recall wait exit`. Stdout contains `exited` and the recall pid.
- **Second view.** Run `verify-recall recall -- list` and `verify-recall recall -- show latest`. Both exit 0. List stdout contains `Recall sessions in` and the session directory. Show stdout is that same directory.
- **Proof.** Run `verify-recall capture record-take`. The new `proof/record-take/<run-id>/` directory contains `list.txt`, `show.txt`, `metadata.txt`, and `files.txt`. `metadata.txt` has `title=Verify take` and `consent=noted`. `files.txt` has a non-zero `*.m4a` size.

## Gotchas

- Pressing `n` opens a note draft. Enter then saves the note instead of starting or ending a take. This journey never presses `n`.
- Space mutes the mic track. It does not start or end a take.
- `--consent provided` is stored as `noted`. Assert the stored mode, not the flag spelling.
- `--no-auto-analyze` does not skip transcription after the take ends. Cleanup stops a detached postprocess whose path is under the temp session. The proof is the session and the audio file, not a finished transcript.
- `--no-live-transcript` is part of this journey. The live speech pane is not verified here.
- Microphone permission belongs to Ghostty. A session folder with no audio is a failed proof. Do not switch to `recall start` or the Swift helper alone and call this feature passed.
- System-audio permission also belongs to Ghostty. One non-empty track is enough for `record-end`. A silent `call` file does not by itself fail the take when `mic` has bytes.
- Temp storage is not added to the user's places list. The run's places file must still be empty after the take.
- Close only the window id `launch-tui` printed.
