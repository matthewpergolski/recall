//! Where the audio files of a transcript start, in transcript time.
//!
//! Each transcription saves this beside the recorders' start times. Once an
//! audio file is deleted, its place cannot be worked out again.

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
    /// Every audio file the transcript has lines from. A file stays listed
    /// after it is deleted.
    pub files: Vec<FileRecord>,
    /// Tells whether `transcript.md` is still as Recall wrote it.
    pub transcript_fingerprint: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRecord {
    /// The file's name in `audio/`.
    pub file: String,
    /// A new recording can get the name of a deleted one. Its size differs.
    pub bytes: u64,
    /// None when ffmpeg gave no length for a file before this one.
    pub start_ms: Option<u64>,
    /// True when nothing is left to transcribe in the file. Only then may
    /// Recall delete it.
    pub in_transcript: bool,
}

impl FileRecord {
    pub fn is(&self, file: &str, bytes: u64) -> bool {
        self.file == file && self.bytes == bytes
    }

    pub fn is_on_track(&self, track: &str) -> bool {
        self.file.starts_with(track)
    }
}

fn timeline_path(session_path: &Path) -> PathBuf {
    session_path
        .join(".recall")
        .join("timeline")
        .join("transcript.json")
}

impl TranscriptTimeline {
    /// None when the session was last transcribed by a version that saved
    /// none, or when the file is damaged.
    pub fn read(session_path: &Path) -> io::Result<Option<Self>> {
        let path = timeline_path(session_path);
        match fs::read(&path) {
            Ok(text) => Ok(serde_json::from_slice(&text).ok()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(io::Error::new(
                error.kind(),
                format!(
                    "could not read {}: {error}. The transcript was not changed",
                    path.display()
                ),
            )),
        }
    }

    /// What is true while `transcript.md` is still the old one: a file is in
    /// the transcript only when it was before.
    pub fn before_transcript(&self, session_path: &Path) -> io::Result<Self> {
        let saved = Self::read(session_path)?.map_or(Vec::new(), |saved| saved.files);
        let mut timeline = self.clone();
        for record in &mut timeline.files {
            record.in_transcript &= saved
                .iter()
                .any(|old| old.in_transcript && old.is(&record.file, record.bytes));
        }
        Ok(timeline)
    }

    pub fn write(&self, session_path: &Path) -> io::Result<()> {
        let path = timeline_path(session_path);
        if let Some(folder) = path.parent() {
            fs::create_dir_all(folder)?;
        }
        replace_file(&path, &serde_json::to_string_pretty(self)?)
    }
}

/// FNV-1a: the same text gives the same value in every build of Recall.
pub fn fingerprint(text: &str) -> String {
    let hash = text.bytes().fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
        (hash ^ u64::from(byte)).wrapping_mul(0x0100_0000_01b3)
    });
    format!("{hash:016x}")
}

/// Saves a timeline that has every audio file of the session in the transcript.
#[cfg(test)]
pub fn record_as_transcribed(session_path: &Path, through_take: u32) {
    let files = fs::read_dir(session_path.join("audio"))
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            FileRecord {
                file: entry.file_name().into_string().unwrap(),
                bytes: entry.metadata().unwrap().len(),
                start_ms: Some(0),
                in_transcript: true,
            }
        })
        .collect();
    TranscriptTimeline {
        through_take,
        end_ms: 0,
        files,
        transcript_fingerprint: String::new(),
    }
    .write(session_path)
    .unwrap();
}
