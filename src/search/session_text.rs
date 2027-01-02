//! Reads the lines of one session that search looks at.

use std::fs;
use std::io;
use std::path::Path;

use serde_json::Value;

use super::filler::{written_lines, FileKind, PENDING_TRANSCRIPT};
use super::{warn_unreadable, Hit, Label};
use crate::citations::parse_time;
use crate::session::{metadata_path, UNTITLED_SESSION};
use crate::transcription::LEFT_OUT_NOTE_START;

/// Files of older sessions, read only when there is no `meeting.md`.
const OLDER_NOTE_FILES: &[&str] = &[
    "summary.md",
    "actions.md",
    "decisions.md",
    "questions.md",
    "followups.md",
    "notes.md",
    "markers.md",
];

pub struct SessionText {
    pub title: String,
    /// The title, then the transcript, then the notes.
    pub lines: Vec<Hit>,
    pub has_transcript: bool,
}

/// A file that cannot be read is reported and left out; the rest still counts.
pub fn read(session: &Path) -> SessionText {
    let mut lines = Vec::new();

    let title = read_title(session).unwrap_or_else(|| UNTITLED_SESSION.to_string());
    if title != UNTITLED_SESSION {
        lines.push(Hit {
            label: Label::Title,
            text: title.clone(),
        });
    }

    let has_transcript = match read_optional(&session.join("transcript.md")) {
        Ok(Some(transcript)) if !is_pending(&transcript) => {
            lines.extend(transcript_lines(&transcript));
            true
        }
        Ok(_) => false,
        // It may well be transcribed; the warning already names it.
        Err(()) => true,
    };

    let meeting = session.join("meeting.md");
    if meeting.exists() {
        add_notes(&mut lines, &meeting, "meeting.md");
    } else {
        for name in OLDER_NOTE_FILES {
            add_notes(&mut lines, &session.join(name), name);
        }
    }

    SessionText {
        title,
        lines,
        has_transcript,
    }
}

fn read_title(session: &Path) -> Option<String> {
    let path = metadata_path(session);
    let metadata = read_optional(&path).ok()??;
    match serde_json::from_str::<Value>(&metadata) {
        Ok(value) => value
            .get("title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|title| !title.is_empty())
            .map(str::to_string),
        Err(error) => {
            warn_unreadable(&path, &error);
            None
        }
    }
}

/// `Ok(None)` for a missing file; `Err` after a warning for an unreadable one.
fn read_optional(path: &Path) -> Result<Option<String>, ()> {
    match fs::read_to_string(path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => {
            warn_unreadable(path, &error);
            Err(())
        }
    }
}

fn is_pending(transcript: &str) -> bool {
    transcript
        .lines()
        .any(|line| line.trim() == PENDING_TRANSCRIPT)
}

/// The spoken and left-out lines. A transcript with no timed lines is read as
/// plain text, and its lines show no time.
fn transcript_lines(transcript: &str) -> Vec<Hit> {
    let mut left_out = false;
    let timed: Vec<Hit> = transcript
        .lines()
        .filter_map(|line| {
            left_out |= line.starts_with(LEFT_OUT_NOTE_START);
            timed_line(line, left_out)
        })
        .collect();
    if !timed.is_empty() {
        return timed;
    }
    written_lines(transcript, FileKind::Transcript)
        .map(|line| file_line("transcript.md", line))
        .collect()
}

/// `- [00:01.000 - 00:02.000] **mic:** text`. A left-out line has no speaker.
fn timed_line(line: &str, left_out: bool) -> Option<Hit> {
    let (range, rest) = line.trim().strip_prefix("- [")?.split_once("] ")?;
    let (start, end) = range.split_once(" - ")?;
    parse_time(start)?;
    parse_time(end)?;
    let spoken = rest
        .strip_prefix("**")
        .and_then(|rest| rest.split_once(":**"));
    let (speaker, text) = match spoken {
        Some((speaker, text)) => (speaker, text),
        None if left_out => ("left out", rest),
        None => return None,
    };
    Some(Hit {
        label: Label::Timed {
            time: start.to_string(),
            speaker: speaker.trim().to_string(),
        },
        text: text.trim().to_string(),
    })
}

fn add_notes(lines: &mut Vec<Hit>, path: &Path, name: &'static str) {
    if let Ok(Some(text)) = read_optional(path) {
        lines.extend(written_lines(&text, FileKind::Notes).map(|line| file_line(name, line)));
    }
}

/// A line of a file, without its list or checkbox marker.
fn file_line(name: &'static str, line: &str) -> Hit {
    let text = ["- [ ] ", "- [x] ", "- "]
        .iter()
        .find_map(|marker| line.strip_prefix(marker))
        .unwrap_or(line);
    Hit {
        label: Label::File(name),
        text: text.to_string(),
    }
}
