# Recall

Recall is a local-first macOS terminal app for recording meeting audio and turning it into transcripts and useful notes.

It records two local tracks:

- microphone audio: `audio/mic.m4a`
- meeting/system audio: `audio/call.m4a`

Transcription is local. The default engine on Apple Silicon macOS 26+ is on-device Apple SpeechAnalyzer. Parakeet (`parakeet-mlx`) and Whisper/`whisper-cli` remain full fallbacks. Cloud transcription and hosted LLM services are not required.

## Status

Recall is usable as a macOS prototype:

- interactive Rust TUI
- consent-aware session start
- microphone recording, including AirPods when that is the input at start
- CoreAudio system/call audio recording when the launching terminal has system-audio permission
- local session folders
- local Apple SpeechAnalyzer transcription (default on Apple Silicon macOS 26+)
- Apple live transcript pane while recording (`t` toggles; `--no-live-transcript` disables)
- Parakeet transcription command (`parakeet-mlx`) with `--engine parakeet`
- Whisper/`whisper-cli` fallback with `--engine whisper`
- chunked local transcription
- automatic transcription after ending a TUI session
- clean timestamped transcript for summary input
- debug transcript artifacts for raw timelines and per-track text
- optional headless agent analysis that produces one complete `meeting.md`
- typed TUI notes and timestamped markers retained with session internals
- one-command meeting opening and portable Markdown export
- word search across past meetings (`recall search`)
- configurable storage and transcription binary/model paths

Capture has been verified on real calls and on AirPods. Known limits, not missing tests:

- macOS permission belongs to the app that launched Recall. Apple Terminal, Ghostty, VS Code, and Codex are separate. A working session in Terminal does not imply Ghostty is granted.
- Watch the **Call** meter. A full-length `call.m4a` can still be digital silence if the launcher lacks system-audio access.
- Starting on AirPods records the mic for the whole session. Switching *to* AirPods mid-call is detected in the TUI. The mic file sometimes continues for the rest of the session and sometimes ends at the switch. Recall does not yet restart and stitch mic segments.
- Speaker-mode meetings can still duplicate remote speech on the mic track; clean-transcript dedupe is conservative.

Still in progress: packaging/distribution, and further transcript-merge tuning for speaker bleed.

## Requirements

Required for the app:

- macOS
- Rust + Cargo
- Swift toolchain / Xcode Command Line Tools

Required for transcription:

- `ffmpeg` for now, used to convert `.m4a` to 16 kHz mono `.wav`
- Apple SpeechAnalyzer on Apple Silicon macOS 26+ (default; on-device speech model, no NVIDIA download)

Parakeet fallback (`--engine parakeet`):

- `parakeet-mlx` (`uv tool install parakeet-mlx`; not Homebrew)
- NVIDIA Parakeet TDT 0.6B v3 MLX weights (`mlx-community/parakeet-tdt-0.6b-v3`, CC-BY-4.0), downloaded on first Parakeet run

Whisper fallback (`--engine whisper`):

- `whisper-cli` from `whisper.cpp`
- a `ggml` Whisper model file

Optional for agent analysis:

- one supported headless CLI agent installed and authenticated, such as `grok`, `cline`, `codex`, `claude`, `opencode`, or `pi`

See [docs/DEPENDENCIES.md](docs/DEPENDENCIES.md) for Homebrew and no-Brew setup paths.

## Install and update

One command installs Recall on a fresh Mac and updates an older install (including a `0.7.2` binary that only fast-forwards):

```sh
curl -fsSL https://raw.githubusercontent.com/matthewpergolski/recall/main/scripts/install.sh | sh
```

The script reads prompts from the controlling terminal (`/dev/tty`), so `curl | sh` can still ask once when a TTY is attached. Without a TTY, pass `--yes`:

```sh
curl -fsSL https://raw.githubusercontent.com/matthewpergolski/recall/main/scripts/install.sh | sh -s -- --yes
```

The script installs missing tools after one prompt when needed, finds or clones the checkout, repairs unrelated history with one aside-and-clone prompt, builds the Swift helper, and runs `cargo install --path <checkout> --locked --force`. A stale top-level `source_dir` in `~/.config/recall/config.toml` is rewritten. Other config keys and `session-places.txt` stay untouched.

After that binary is installed, `recall update` runs the same checkout repair. It does not install tools and does not clone when no checkout exists. Use `--yes` to answer prompts without a TTY. Use `--repo /path/to/recall` to pick a checkout; that path is written to `source_dir`.

```sh
recall update
recall update --verbose
```

Before the first recording, grant **Microphone** and **System Audio Recording Only** access to the terminal application that will launch Recall. macOS scopes these permissions to the launcher: Apple Terminal, Ghostty, VS Code, and Codex are separate applications. Permission granted to one does not apply to the others. Fully quit and reopen the launcher after changing its permission.

During a short test, play system audio and confirm that Recall's **Call** meter moves. A created `call.m4a` file does not by itself prove that macOS supplied audible system audio.

Check the local setup:

```sh
recall doctor
recall sources
recall audio-tap-probe
```

`recall update --verbose` drops the meter and shows each step's command, its full output, and how long it took, with the total at the end. Use it to see why an update is slow.

To list earlier versions and get the commands that go back to one, run `uv run scripts/versions.py` in the checkout. See `docs/ROLLBACK.md`.

## Transcription Setup

Fast personal Mac setup:

```sh
brew install whisper-cpp
mkdir -p models
curl -L -o models/ggml-base.en.bin https://huggingface.co/ggerganov/whisper.cpp/resolve/main/ggml-base.en.bin
```

Corporate/no-Brew setup:

```text
tools/
  ffmpeg/
    bin/
      ffmpeg
  whisper/
    bin/
      whisper-cli
models/
  ggml-base.en.bin
```

Then:

```sh
export RECALL_FFMPEG_BIN="$PWD/tools/ffmpeg/bin/ffmpeg"
export RECALL_WHISPER_BIN="$PWD/tools/whisper/bin/whisper-cli"
export RECALL_WHISPER_MODEL="$PWD/models/ggml-base.en.bin"
```

The model can come from Hugging Face. The `whisper-cli` and `ffmpeg` binaries should come from source builds, release artifacts, or internal binaries approved by your organization.

Default Apple SpeechAnalyzer uses the on-device macOS speech model. If SpeechAnalyzer is unavailable, or fails while transcribing, Recall falls back to Parakeet unless you passed `--engine apple`. The fallback note gives the reason. Parakeet install (does not happen during `recall update`):

```sh
uv tool install parakeet-mlx
recall transcribe latest --engine parakeet
```

First Parakeet run downloads `mlx-community/parakeet-tdt-0.6b-v3` (~1.2 GB) into the local Hugging Face cache. Recall shows that as a one-time download phase with size, rate, and cache path, then starts transcription. NVIDIA Parakeet TDT 0.6B v3 is CC-BY-4.0; credit NVIDIA / the model only when that engine ran. `recall doctor` checks Apple SpeechAnalyzer and warns if `parakeet-mlx` is missing. Use `--engine whisper` for the Whisper fallback.

## Usage

Start the TUI:

```sh
recall
```

Start with consent already marked:

```sh
recall --consent provided
```

Start with a session title:

```sh
recall --title "Project sync"
```

When you press Enter to end a recording, Recall finalizes audio and starts local transcription automatically. The TUI shows transcript progress and the output path when ready. After the take, the status line says whether the next take appends, and `s` toggles that. The footer shows `s` for append versus new. Append records another numbered take in this folder. New starts a new session folder.

Quitting (`q` / Ctrl+C) leaves transcription and analysis running in the background, then prints a copy-paste resume command. Plain `recall` starts a new session; `recall --resume` reopens the latest folder, and `recall --resume <session-id>` reopens that meeting so Enter can append another take. The session id can be the folder name, the name without its leading 12-digit key, or any part of the name that matches one session. `recall transcribe`, `analyze`, `open`, and `export` take the same ids in place of `latest`.

```sh
recall --resume
recall --resume latest
recall --resume 2026-05-26_1921-et-design-sync
recall --resume design-sync
recall resume latest
```

You can also transcribe manually:

```sh
recall transcribe latest
```

## Agent Analysis

Recall can hand the clean `transcript.md` to a headless coding agent and write one complete `meeting.md` containing a TL;DR, the summary, decisions, insights, action items, questions, follow-ups, notes, and markers.

See [docs/AGENT_ANALYSIS.md](docs/AGENT_ANALYSIS.md) for all setup modes: CLI flags, alias, and config defaults.

When the agent returns a useful title, Recall updates generic session headings such as `Quick Capture` in the generated Markdown/session metadata and renames the session folder with a topic-based slug.

Supported built-in agent profiles:

- `grok`
- `cline`
- `codex`
- `claude`
- `opencode`
- `pi`

Analysis needs no tools, so Recall starts every agent with them off: words said on a call cannot make it run a command or read or change your files. [Tools During Analysis](docs/AGENT_ANALYSIS.md#tools-during-analysis) says how, what stays possible, and which flags of your own turn tools back on.

Run analysis manually:

```sh
recall analyze latest --agent grok
recall analyze latest --agent cline
recall analyze latest --agent claude --preset work
recall analyze latest --agent opencode
recall analyze latest --agent pi
```

Preview the generated prompt without running an agent:

```sh
recall analyze latest --agent grok --dry-run
```

Enable automatic analysis after transcription:

```sh
recall --agent grok
```

Outputs:

```text
meeting.md
.recall/analysis/
  prompt.md
  agent-raw-output.json or agent-raw-output.jsonl
  agent-result.json
  overview.json
```

Optional personal alias:

```sh
alias recall='command recall --consent provided --agent grok --auto-analyze'
```

Optional config file:

```toml
# ~/.config/recall/config.toml
consent_default = "provided"
storage_dir = "~/Documents/Recall/sessions"
source_dir = "~/Projects/recall"
editor = "code"
timezone = "America/Chicago"   # IANA; optional. Omit to use the Mac zone.
keep_audio = true              # false deletes m4as after a successful transcript, once you leave the session.

[analysis]
default_agent = "grok"
auto_analyze = true
preset = "general"

# Optional. One built-in id: grok, cline, codex, claude, opencode, or pi.
# [analysis.claude]
# command = "claude-bedrock"
# arg = "--model"
# arg = "us.anthropic.claude-sonnet-4-5"
# env.AWS_REGION = "$AWS_REGION"

[transcription]
engine = "apple"          # default on Apple Silicon macOS 26+; "parakeet" or "whisper" to pin
ffmpeg_bin = "~/Documents/Recall/tools/ffmpeg/bin/ffmpeg"
whisper_bin = "~/Documents/Recall/tools/whisper/bin/whisper-cli"
model_path = "~/Documents/Recall/models/ggml-base.en.bin"
parakeet_bin = "parakeet-mlx"
parakeet_model = "mlx-community/parakeet-tdt-0.6b-v3"
chunk_seconds = 600

[live_transcription]
enabled = true
```

`default_agent` stays a bare built-in name. Extra arguments, a wrapper command, and environment variables for that agent go under `[analysis.<id>]`. Details are in `docs/AGENT_ANALYSIS.md`.

For long recordings, Recall chunks each audio track before transcription. The default chunk size is 10 minutes:

```sh
recall transcribe latest --chunk-seconds 600
```

Open the latest meeting document:

```sh
recall open latest
recall open latest --dir
recall open latest --dir --editor code
```

`recall open latest` opens `meeting.md` in the default macOS handler. `--dir` opens the session folder. Set `editor = "code"` in `~/.config/recall/config.toml`, or `RECALL_EDITOR=code`, to open that folder in VS Code (or `cursor`, `zed`, or an app name such as `"Visual Studio Code"`). Without an editor setting, macOS Finder opens the folder.

Create one portable Markdown file containing the meeting record and full transcript:

```sh
recall export latest
recall export latest --output ~/Desktop/project-sync.md
```

## TUI Keys

- `c`: toggle consent noted
- `C`: open post-call chat with the selected agent after a take ends (ignored while recording). Shows one toast that meeting text may leave this machine, then hands the TTY to the agent and restores the ended dashboard when the agent exits. Same session stays selected. Also available as `recall chat [latest|id]`.
- `Enter`: start recording when idle; end and finalize when recording; continue the same session after it ends
- `Space`: mute or unmute Recall's microphone track while recording. Zoom/Teams/Meet stay unmuted; call audio keeps recording. Space does not start or end a take.
- transcript progress starts after recording ends; a continued take re-transcribes all the audio, or only the new take once earlier audio is gone
- `r`: refresh detected sources
- `m`: add a timestamped marker to the session
- `n`: type a timestamped note, then `Enter` saves it with the session. Shift types capitals and symbols (`(`), not the unshifted key (`9`)
- While the note draft is open: click or arrow keys move the caret; drag with the mouse or trackpad to select text, then `Backspace` or `Delete` removes it and typing or pasting replaces it (an arrow key or one `Esc` lets go of the selection); Caps Lock types capital letters; pasted pictures show as `[Image #1]`, `[Image #2]`, … and the caret can sit after a chip (Backspace removes it). `Enter` saves; `Ctrl+J`, `Shift+Enter`, or `Alt+Enter` inserts a newline; `Cmd+V` / `Ctrl+V` pastes a clipboard image (or text); `Ctrl+I` / Tab is image-only. Recall enables the terminal keyboard protocol itself so those chords work in Ghostty without a separate setup command. Opening `n` does not read the clipboard. Bare `http(s)` / `www.` URLs become markdown links on save. Esc cancels and deletes unused pasted files.
- `o`: open the session folder in Finder or the configured editor
- `O`: open the meeting document
- `q` or `Ctrl+C`: quit

Pause/resume without ending the take is still disabled. Ending finalizes the current `m4a` files so transcription can start; continuing writes the next numbered take into the same session.

## Session Files

Recall writes sessions under `sessions/`:

```text
sessions/
  797394737678-2026-05-26_1921-et-project-sync/
    meeting.md
    transcript.md
    audio/
      mic.m4a
      call.m4a
      mic-001.m4a
      call-001.m4a
      mic-002.m4a   # present after a continued take
      call-002.m4a
    images/
      12-04-note.png
    .recall/
      metadata.json
      markers.md
      notes.md
      transcription/
        combined-timeline.md
        raw-tracks.md
        full-debug-transcript.md
      analysis/
        prompt.md
        agent-raw-output.json or agent-raw-output.jsonl
        agent-result.json
        overview.json
```

New folders are `{inverted-utc-key}-{YYYY-MM-DD_HHMM}-{zone}-{slug}`. The 12-digit key is `999999999999` minus the UTC `YYYYMMDDHHMM`, so VS Code Explorer, Finder, and `ls` A-Z list newest first. The readable stamp is 24-hour local time in `timezone` from config, the Mac IANA zone if that is omitted, or US Eastern as a last resort. The zone token comes from that instant's abbreviation (`CST`/`CDT` → `ct`, `EST`/`EDT` → `et`, `UTC` → `utc`). Older ISO `YYYY-MM-DD_HHMM-et-…` and am/pm `MM-DD-YYYY_H-MMapm-et-…` folders remain valid session IDs.

`keep_audio = false` still records into `audio/` during a take. After a successful transcript, Recall unlinks those m4as once you leave the session (new folder, quit, or detached CLI transcribe). It never deletes audio while you are still in that TUI session, while recording, or if transcription failed. It keeps and names a file when it knows that it did not read all of it, or when it found no words in it. A file of pure silence goes. Deleted audio cannot be brought back, and a sentence that the recognizer skipped without a sign goes with it. Resume can append a new take. The lines of takes whose audio is gone stay in `transcript.md`, and the new take is placed after them. In a session from version 0.7.19 or older, some of these lines can move to `transcript-earlier-1.md`. `.recall/history/` keeps every transcript that this version replaced. Words you remove from `transcript.md` stay there and in other files of the session; `docs/TRANSCRIPTION.md` lists them.

`meeting.md` is the normal reading view. `transcript.md` is the clean source record. Pasted note images are ordinary files under `images/`, linked from `.recall/notes.md` and `meeting.md`. Audio and internal/debug artifacts remain available without crowding the session root. Recall continues to recognize sessions created with the older expanded layout.

`sessions/` is ignored by Git because it contains private meeting data.

## Useful Commands

```sh
recall
recall --title "Project sync"
recall --resume
recall --resume latest
recall list
recall list --all
recall search budget friday
recall search budget --all
recall places
recall show latest
recall open latest
recall open latest --dir
recall export latest
recall sources
recall audio-tap-probe
recall transcribe latest
recall transcribe latest --engine apple
recall transcribe latest --engine whisper
recall transcribe latest --engine parakeet
recall transcribe latest --track call
recall transcribe latest --track mic
recall analyze latest --agent grok
recall analyze latest --agent opencode
recall agents list
recall agents doctor
recall update
recall doctor
```

A session stays in the `sessions/` folder of the directory where you ran Recall. Recall also keeps a list of every such folder it has used, in `~/.config/recall/session-places.txt`. `recall list --all` shows the sessions in all of them, and `recall places` shows the folders with a session count. `--resume <name>` and commands that take a session name look in this folder first, then in the others, and say where the session was found. The list holds folder paths only and never leaves the Mac.

Development commands:

```sh
cargo fmt
cargo check
cargo test
cargo clippy
```

Swift helper commands:

```sh
cd capture-helper
swift build
swift run recall-capture list-sources
swift run recall-capture record-mic --session-dir ../sessions/example --duration 5
swift run recall-capture record-audio-tap --session-dir ../sessions/example --duration 5
swift run recall-capture probe-audio-tap
```

## Search

`recall search <words>` finds what was said in past meetings and prints each matching line with its time, its meeting and the meeting's folder.

```sh
recall search budget friday                    # meetings in this folder
recall search budget --all                     # every folder Recall has used
recall search budget --storage ~/work/sessions # another folder
```

- Every word must be on the same line, in any order and any case. A word matches the start of a word, so `budget` finds "budgets" and `art` does not find "start".
- A hyphen you type also finds the words written apart: `follow-up` finds "follow up". It does not work the other way, so `followup` and `email` miss "follow-up" and "e-mail".
- Latin accents do not matter: `jose` finds "José" and `José` finds "Jose". This covers Western and Central European letters, including `ø`, `đ` and `ł`, and any Latin letter stored with a separate accent mark. Other accented letters, such as Vietnamese ones stored as one character, must be typed as written. Other alphabets keep their marks.
- A comma between thousands does not matter: `5000` finds "$5,000".
- It reads each session's title, the spoken and left-out lines of `transcript.md`, and `meeting.md`. Older sessions without `meeting.md` have their separate note files read. Headings, headers and placeholders never match. It does not read earlier versions of a transcript, in `.recall/history/` or in `transcript-earlier-1.md`.
- Meetings are listed newest first, with at most 5 lines per meeting and 20 meetings. With `--all`, this folder fills the 20 first. Each folder with meetings left over is then named with their count, so you can search it with `--storage`.
- The name after each title opens that meeting in other commands, such as `recall open <name>`, run from the same folder. It is the full path when a shorter name would not find it.
- Lines marked `left out` are mic lines that had no speech under them. They may be a quiet voice.
- Search only reads. It writes no file, starts no other program and sends nothing. It does not add the folder to `recall places`.

## Privacy

Do not commit generated meeting data, model files, or build output.

Ignored by default:

- `sessions/`
- `models/`
- `tools/`
- `target/`
- `capture-helper/.build/`
- `memory-bank/`

See [docs/GIT_PRIVACY_CHECKLIST.md](docs/GIT_PRIVACY_CHECKLIST.md).

## License

Copyright (c) 2026 Matthew Pergolski. All rights reserved.

This repository is public for portfolio and review purposes only. No license is granted for reuse, redistribution, or derivative works.

## Documentation

- [docs/DEPENDENCIES.md](docs/DEPENDENCIES.md): dependency sources and no-Brew setup
- [docs/AGENT_ANALYSIS.md](docs/AGENT_ANALYSIS.md): headless agent setup and config
- [docs/FIRST_SESSION_TEST.md](docs/FIRST_SESSION_TEST.md): first real-call validation
- [docs/TRANSCRIPTION.md](docs/TRANSCRIPTION.md): transcription behavior and limitations
- [docs/AUDIO_CAPTURE.md](docs/AUDIO_CAPTURE.md): macOS audio capture notes
- [docs/PORTABILITY.md](docs/PORTABILITY.md): moving the project directory
- [docs/ROADMAP.md](docs/ROADMAP.md): milestone plan
- [docs/SPEC.md](docs/SPEC.md): product scope

## Consent

Recall is intended for consent-aware local recording.
