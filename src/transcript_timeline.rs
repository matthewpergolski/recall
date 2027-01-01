//! Where the takes and audio files of a transcript start, in transcript time.
//!
//! Each transcription saves this beside the recorders' start times. Once the
//! audio of a take is deleted, its place cannot be worked out again.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::replace_file::replace_file;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranscriptTimeline {
    /// The last finished take when the transcript was written.
    pub through_take: u32,
    /// Where the last take ends.
    pub end_ms: u64,
    /// In order. A take stays listed after its audio is deleted.
    pub takes: Vec<TakeStart>,
    /// The audio files this transcript was last made from.
    pub files: Vec<FileStart>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TakeStart {
    pub take: u32,
    pub start_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileStart {
    /// The file's name in `audio/`.
    pub file: String,
    pub start_ms: u64,
}

fn timeline_path(session_path: &Path) -> PathBuf {
    session_path
        .join(".recall")
        .join("timeline")
        .join("transcript.json")
}

impl TranscriptTimeline {
    /// None when the session was last transcribed by a version that saved none.
    pub fn read(session_path: &Path) -> io::Result<Option<Self>> {
        let path = timeline_path(session_path);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(unreadable(&path, error)),
        };
        serde_json::from_str(&text)
            .map(Some)
            .map_err(|error| unreadable(&path, error.into()))
    }

    pub fn write(&self, session_path: &Path) -> io::Result<()> {
        let path = timeline_path(session_path);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        replace_file(&path, &serde_json::to_string_pretty(self)?)
    }
}

/// Going on without the file could drop lines whose audio is gone, so this
/// stops the transcription.
fn unreadable(path: &Path, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        format!(
            "could not read {}: {error}. The transcript was not changed",
            path.display()
        ),
    )
}
