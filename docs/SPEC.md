# Recall v0 Spec

## Goal

Build a macOS terminal app that captures meeting audio locally and produces useful meeting notes.

Recall should feel polished and calm, with a Claude Code-style terminal interface. It should be useful for general meetings, not only software engineering meetings.

## Primary User Flow

1. User joins a call in Teams, Zoom, Slack, FaceTime, or a browser.
2. User gets consent to record locally for note-taking.
3. User runs `recall`.
4. Recall detects likely call sources and microphone input.
5. User confirms sources and marks consent as obtained.
6. Recall records microphone and call audio locally.
7. User ends the session.
8. Recall saves audio, a clean transcript, one complete meeting document, and internal supporting artifacts.

## v0 Features

- Interactive terminal dashboard
- TUI startup flag: `--consent provided`
- TUI resume: `--resume`, `--resume <session-id>`, and `recall resume latest`
- Start session command
- List sessions command
- Show latest session command
- Open latest meeting command
- Portable single-file Markdown export command
- Safe source-checkout update and reinstall command
- Visible recording state
- Consent metadata field
- Source picker shell
- Local session folder creation
- Session metadata JSON
- Markdown note output
- Real audio level meters when capture is active
- macOS capture helper

## v1 Features

- Real microphone capture: TUI-driven default mic recording exists
- Real app/system audio capture with CoreAudio process taps: initial helper/TUI path exists
- ScreenCaptureKit fallback path remains available
- Audio level meters: mic real, call real through CoreAudio tap events
- Separate local/user track and call/system track where possible: `mic.m4a` and `call.m4a`
- Manual transcription pipeline: `recall transcribe latest` (default Apple SpeechAnalyzer on Apple Silicon macOS 26+; `--engine parakeet` and `--engine whisper` remain)
- Combined timestamped transcript timeline
- TL;DR and summary generation
- Decisions
- Insights
- Action items
- Questions and follow-ups

## Later Features

- Live transcription
- Optional TUI side panel for the live conversation, expandable to the full terminal
- Speaker diarization
- Search across meetings
- Obsidian/Apple Notes export
- Calendar integration
- Optional project/repo-aware action extraction
- Linux and Windows capture backends

## Explicit Non-Goals

- Stealth recording
- Hiding recording state
- Bypassing macOS permission prompts or indicators
- Cloud sync by default
- Windows/Linux support in the initial macOS implementation

## Session Folder Shape

```text
sessions/
  797394737678-2026-05-26_1921-et-design-sync/
    meeting.md
    transcript.md
    audio/
      mic.m4a
      call.m4a
      mic-001.m4a
      call-001.m4a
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

`meeting.md` is the primary human-facing artifact. `transcript.md` remains separate because it may be very large. `.recall/` retains metadata, capture notes, structured agent results, and diagnostics. Older expanded session layouts remain readable for compatibility.

## Metadata Sketch

```json
{
  "id": "797394737678-2026-05-26_1921-et-design-sync",
  "title": "Design sync",
  "created_at_unix": 1778281380,
  "status": "initialized",
  "consent": { "mode": "verbal" },
  "sources": {
    "microphone": null,
    "call_audio": null
  }
}
```

New folder names use a 12-digit inverted UTC key plus a local `YYYY-MM-DD_HHMM` stamp plus a zone token plus slug, for example `797390917984-2026-09-08_1515-ct-mute-check` in Chicago or `797394737678-2026-05-26_1921-et-design-sync` in Eastern. The key is `999999999999` minus the UTC `YYYYMMDDHHMM`, so VS Code Explorer, Finder, and `ls` A-Z list newest first. The zone comes from `timezone` in `~/.config/recall/config.toml` when that IANA name is valid, otherwise the Mac IANA zone, otherwise US Eastern (`et`). Older ISO `YYYY-MM-DD_HHMM-et-…` and `MM-DD-YYYY_H-MMapm` folders remain valid session IDs. `recall show latest`, `recall transcribe latest`, `recall analyze latest`, and `recall --resume latest` still sort by `created_at_unix` so mixed old and new names stay in true time order.

`keep_audio` defaults to true. Set `keep_audio = false` to unlink `audio/*.m4a` after a successful transcript once the session is no longer the open TUI folder (quit from ENDED, start a new folder, or detached/CLI transcribe). Recording, missing/failed transcripts, and in-TUI transcribe completion keep the files. So does a file that Recall did not fully read and turn into saved text. Deleted audio cannot be brought back, and a sentence that the recognizer skipped without a sign goes with it. The `audio/` directory remains. A take added later does not erase the transcript of the deleted ones; see `docs/TRANSCRIPTION.md`.

After a TUI session that created or resumed a folder, quitting restores the terminal and prints the hint below. In a terminal it is dimmed, so it sits back from the next prompt. Piped output and `NO_COLOR` stay plain.

```text
Resume this session with:
recall --resume 2026-05-26_1921-et-design-sync
Or: recall --resume latest
```

The hint drops the 12-digit key when the rest of the name still means one session, and prints the full folder name otherwise. `--resume` takes the folder name, the name without its key, or any part of the name, ignoring case. A part that matches several sessions lists them and resumes none. `recall transcribe`, `analyze`, `open`, and `export` accept the same names; an existing path is always used as given.

`--resume` reopens that folder in the ENDED TUI state. Enter records the next numbered take (`mic-002.m4a` / `call-002.m4a`). Plain `recall` still starts a new session. Resume refuses if another Recall process is already recording into that folder, or if `capture.json` shows an unfinished take.
