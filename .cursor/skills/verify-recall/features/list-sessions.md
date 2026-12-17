# List sessions

List sessions lets a user see the session folders in one storage directory, including the empty state, and print the latest folder.

## Sub-features

- `list-empty` reports when the storage directory has no sessions.
- `list-one` prints a session created in that same directory.
- `list-latest` prints the newest session path from `show latest`.

## How to get to it (user POV)

- Run `recall list`.
- Run `recall show latest`.
- Run `recall list --all` to include every sessions folder Recall has used.

## Driving it with verify-recall

Preconditions:

- `verify-recall doctor` exits 0.
- The run storage directory starts empty.
- The run's places file is empty.

- **Empty.** Run `verify-recall recall -- list`. Exit code is 0. Stdout is `No Recall sessions found in` plus the run storage path.
- **Missing latest.** Run `verify-recall recall -- show latest` on that empty storage. Exit code is 0. Stdout is `No Recall sessions found in` plus the same path.
- **One session.** Run `verify-recall recall -- start --title "Design Sync" --consent provided`. Then run `verify-recall recall -- list`. Stdout contains `Recall sessions in` and exactly one session path. `verify-recall recall -- show latest` prints that same path.
- **All places.** Run `verify-recall recall -- list --all`. Stdout contains that same session path and does not contain a path outside the run storage. The places file is still empty.

## Gotchas

- `recall show` without `latest` exits 2. The user entry is `recall show latest`.
- `recall list --all` reads the places list. Without `RECALL_SESSION_PLACES` pointed at the run file, it prints the user's real session folders. That is not this proof.
- A temp storage path is omitted from the places list. `--all` still includes the current `--storage` directory.
- `verify-recall recall` rejects a second `--storage` flag.
