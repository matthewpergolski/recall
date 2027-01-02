//! The part of a transcript that cannot be made again.
//!
//! An audio file can be gone: with `keep_audio = false` Recall deletes it once
//! it is transcribed, and the user can delete it too. Its lines are then
//! carried over at the times they had. New audio is placed after everything
//! the transcript covers. When the saved timeline cannot tell which lines
//! belong to which file, the whole earlier transcript is saved beside the new
//! one.

use std::collections::BTreeSet;
use std::fs;
use std::io;
use std::path::Path;

use crate::audio::{audio_dir, read_capture_progress, transcript_is_successful};
use crate::old_transcript::{leaves_text_out, OldLine, OldTranscript, EARLIER_NOTE_START};
use crate::replace_file::replace_file;
use crate::transcript_timeline::{fingerprint, FileRecord, TranscriptTimeline};

/// The pause between old lines and new ones when nothing says how long the
/// earlier takes were.
const PAUSE_AFTER_LAST_LINE_MS: u64 = 1_000;

/// A readable audio file of the session, as one transcription found it.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFile {
    pub name: String,
    pub track: &'static str,
    pub take: u32,
    pub bytes: u64,
    /// On the clock of this run, where the audio that is left starts at zero.
    /// None after a file of unknown length.
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
    /// This run has lines from the file's track in the file's take.
    pub has_lines: bool,
    /// Nothing in the file stands out from the room: there are no words to find.
    pub is_quiet: bool,
}

/// Where the lines of an audio file go in the transcript.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Place {
    /// This much later than on the clock of this run.
    Later(i64),
    /// Nowhere: the transcript has them. The file is a copy of files that were
    /// transcribed, or another transcription wrote them and deleted it.
    AlreadyThere,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct KeptTranscript {
    /// Lines of the conversation, unchanged.
    pub lines: Vec<OldLine>,
    /// Mic lines the transcript lists as left out, unchanged.
    pub left_out: Vec<OldLine>,
    /// Files with text that was saved because it could not be placed.
    pub earlier_files: Vec<String>,
    /// Lines that give way to the ones made from the same audio now.
    replaced: Vec<OldLine>,
    /// The files the kept lines came from.
    gone: Vec<FileRecord>,
    /// One for each audio file of this run.
    places: Vec<Place>,
    /// The time up to which the kept part goes.
    end_ms: u64,
    old_text: String,
    /// Every line that is not kept is one Recall wrote, from audio that is
    /// still there.
    rest_comes_back: bool,
}

impl KeptTranscript {
    /// Finds the lines that transcribing `files` does not bring back. The
    /// caller holds the publish lock, so the answer stays true until it writes.
    pub fn find(session_path: &Path, files: &[AudioFile], keep_audio: bool) -> io::Result<Self> {
        let mut kept = Self {
            places: vec![Place::Later(0); files.len()],
            ..Self::default()
        };
        let Some(old_text) = read_transcript(session_path)? else {
            return Ok(kept);
        };
        kept.old_text = old_text;
        if !transcript_is_successful(&kept.old_text) {
            return Ok(kept);
        }

        let on_disk: Vec<bool> = files
            .iter()
            .map(|file| {
                fs::metadata(audio_dir(session_path).join(&file.name))
                    .is_ok_and(|now| now.len() == file.bytes)
            })
            .collect();
        // Audio that is about to be deleted has to give its lines now.
        let comes_back = |index: usize| on_disk[index] && (keep_audio || files[index].has_lines);
        let record_comes_back = |record: &FileRecord| {
            (0..files.len())
                .any(|index| record.is(&files[index].name, files[index].bytes) && comes_back(index))
        };
        let transcribed = transcribed_takes(session_path);
        // An older Recall writes the transcript and not the timeline.
        let saved = TranscriptTimeline::read(session_path)?
            .filter(|saved| saved.through_take >= transcribed);
        let as_written = saved
            .as_ref()
            .is_some_and(|saved| saved.transcript_fingerprint == fingerprint(&kept.old_text));

        let (all_come_back, none_comes_back) = match &saved {
            Some(saved) => (
                saved.files.iter().all(record_comes_back),
                !saved.files.iter().any(record_comes_back),
            ),
            None => {
                let back = |take: u32| {
                    (0..files.len()).any(|index| files[index].take == take && comes_back(index))
                };
                ((1..=transcribed).all(back), !(1..=transcribed).any(back))
            }
        };
        if all_come_back {
            kept.rest_comes_back = as_written;
            kept.replaced = OldTranscript::parse(&kept.old_text).conversation;
            return Ok(kept);
        }

        let old = OldTranscript::parse(&kept.old_text);
        match saved {
            Some(saved) if saved.files.iter().all(|file| file.start_ms.is_some()) => {
                kept.rest_comes_back = as_written;
                kept.gone = saved
                    .files
                    .iter()
                    .filter(|record| !record_comes_back(record))
                    .cloned()
                    .collect();
                kept.keep_lines(old, &saved.files);
                kept.end_ms = kept.last_line_end().unwrap_or(0).max(saved.end_ms);
                kept.place(files, &on_disk, &saved.files);
            }
            saved if none_comes_back => {
                let after_lines = old
                    .last_line_end()
                    .map_or(0, |end| end + PAUSE_AFTER_LAST_LINE_MS);
                kept.lines = old.conversation;
                kept.left_out = old.left_out;
                let saved_files = saved.map_or(Vec::new(), |saved| {
                    kept.end_ms = saved.end_ms;
                    saved.files
                });
                kept.end_ms = kept.end_ms.max(after_lines);
                kept.place(files, &on_disk, &saved_files);
                kept.gone = saved_files;
            }
            // Some lines come back, and nothing says which.
            _ => {}
        }
        Ok(kept)
    }

    /// Keeps each line that a file in `self.gone` may have a part in.
    fn keep_lines(&mut self, old: OldTranscript, records: &[FileRecord]) {
        // A file's lines go up to the start of the next file on its track.
        let spans = |track: &str| -> Vec<(u64, u64, bool)> {
            let on_track = || records.iter().filter(|record| record.is_on_track(track));
            on_track()
                .filter_map(|record| {
                    let start = record.start_ms?;
                    let end = on_track()
                        .filter_map(|next| next.start_ms)
                        .filter(|next| *next > start)
                        .min()
                        .unwrap_or(u64::MAX);
                    Some((start, end, self.gone.contains(record)))
                })
                .collect()
        };
        let [call, mic] = ["call", "mic"].map(spans);
        let comes_back = |line: &OldLine, track: Option<&str>| {
            let Some((start, end)) = line.span_ms else {
                return false;
            };
            let on = |spans: &[(u64, u64, bool)]| {
                let mut touched = spans
                    .iter()
                    .filter(|(from, to, _)| start < *to && end.max(start + 1) > *from)
                    .peekable();
                touched.peek().is_some() && touched.all(|(_, _, is_gone)| !is_gone)
            };
            match track {
                Some("call") => on(&call),
                Some(_) => on(&mic),
                None => on(&call) && on(&mic),
            }
        };
        let mut replaced = Vec::new();
        let mut split = |lines: Vec<OldLine>, is_left_out: bool| {
            let mut kept = Vec::new();
            let mut line_above_is_kept = true;
            for line in lines {
                if line.span_ms.is_some() {
                    let track = if is_left_out {
                        Some("mic")
                    } else {
                        line.track()
                    };
                    line_above_is_kept = !comes_back(&line, track);
                }
                if line_above_is_kept {
                    kept.push(line);
                } else {
                    replaced.push(line);
                }
            }
            kept
        };
        let lines = split(old.conversation, false);
        let left_out = split(old.left_out, true);
        self.lines = lines;
        self.left_out = left_out;
        self.replaced = replaced;
    }

    fn last_line_end(&self) -> Option<u64> {
        self.lines
            .iter()
            .chain(&self.left_out)
            .filter_map(|line| line.span_ms)
            .map(|(_, end)| end)
            .max()
    }

    /// A file the transcript knows stays where it was. The others follow
    /// after the kept part, as far apart as they are on the clock of this run.
    fn place(&mut self, files: &[AudioFile], on_disk: &[bool], records: &[FileRecord]) {
        let record_of = |file: &AudioFile| {
            records
                .iter()
                .find(|record| record.is(&file.name, file.bytes))
        };
        let known = |file: &AudioFile| -> Option<i64> {
            let was = record_of(file)?.start_ms?;
            Some(was as i64 - file.start_ms? as i64)
        };
        let shifts: Vec<Option<i64>> = files
            .iter()
            .map(|file| {
                known(file).or_else(|| {
                    // The other track of the same take tells where this one goes.
                    // A file with a known name is a new recording.
                    let is_new = records.iter().all(|record| record.file != file.name);
                    files
                        .iter()
                        .filter(|other| is_new && other.take == file.take)
                        .find_map(known)
                })
            })
            .collect();
        let first_new = files
            .iter()
            .zip(&shifts)
            .filter(|(_, shift)| shift.is_none())
            .filter_map(|(file, _)| file.start_ms)
            .min()
            .unwrap_or(0);
        let after_kept = self.end_ms as i64 - first_new as i64;
        self.places = files
            .iter()
            .zip(shifts)
            .zip(on_disk)
            .map(|((file, shift), on_disk)| {
                // `mic.m4a` left without the numbered files is a copy of them.
                let is_copy = file.name == format!("{}.m4a", file.track)
                    && record_of(file).is_none()
                    && records.iter().any(|record| record.is_on_track(file.track));
                let was_deleted =
                    !on_disk && record_of(file).is_some_and(|record| record.in_transcript);
                if is_copy || was_deleted {
                    Place::AlreadyThere
                } else {
                    Place::Later(shift.unwrap_or(after_kept))
                }
            })
            .collect();
    }

    /// The time in the transcript of a moment in an audio file. None when the
    /// transcript already has the file's lines.
    pub fn in_transcript_ms(&self, file: usize, ms: u64) -> Option<u64> {
        match self.places.get(file) {
            Some(Place::Later(by)) => Some(ms.saturating_add_signed(*by)),
            Some(Place::AlreadyThere) => None,
            None => Some(ms),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.left_out.is_empty()
    }

    /// What is saved for later runs: the files whose lines were kept, then
    /// the files of this run.
    pub fn timeline(
        &self,
        files: &[AudioFile],
        through_take: u32,
        new_transcript: &str,
    ) -> TranscriptTimeline {
        let mut records: Vec<FileRecord> = Vec::new();
        let mut end_ms = self.end_ms;
        for (index, file) in files.iter().enumerate() {
            if self.places.get(index) == Some(&Place::AlreadyThere) {
                continue;
            }
            let lines_were_kept = self
                .gone
                .iter()
                .any(|record| record.is(&file.name, file.bytes) && record.in_transcript);
            let at = |ms: Option<u64>| ms.and_then(|ms| self.in_transcript_ms(index, ms));
            end_ms = end_ms.max(at(file.end_ms).unwrap_or(0));
            records.push(FileRecord {
                file: file.name.clone(),
                bytes: file.bytes,
                start_ms: at(file.start_ms),
                in_transcript: file.has_lines || file.is_quiet || lines_were_kept,
            });
        }
        let gone = self
            .gone
            .iter()
            .filter(|gone| !records.iter().any(|now| now.is(&gone.file, gone.bytes)));
        TranscriptTimeline {
            through_take,
            end_ms,
            files: gone.cloned().chain(records.iter().cloned()).collect(),
            transcript_fingerprint: fingerprint(new_transcript),
        }
    }

    /// Saves the earlier transcript beside the new one when the new one lacks
    /// text that may not come back. `heard` holds the times of this run's lines.
    pub fn save_what_is_left_out(
        &mut self,
        session_path: &Path,
        new_transcript: &str,
        heard: &[(u64, u64)],
        keep_audio: bool,
    ) -> io::Result<Option<String>> {
        let is_heard_again = |line: &OldLine| {
            line.span_ms.is_none_or(|(start, end)| {
                heard
                    .iter()
                    .any(|(from, to)| *from < end.max(start + 1) && *to > start)
            })
        };
        let is_lost = if self.rest_comes_back {
            !keep_audio && !self.replaced.iter().all(is_heard_again)
        } else {
            leaves_text_out(&self.old_text, new_transcript)
        };
        let mut saved = None;
        for number in 1.. {
            let name = format!("transcript-earlier-{number}.md");
            let path = session_path.join(&name);
            if path.try_exists()? {
                if saved.is_none() && is_lost && fs::read(&path)? == self.old_text.as_bytes() {
                    saved = Some(name.clone());
                }
                self.earlier_files.push(name);
            } else {
                if is_lost && saved.is_none() {
                    replace_file(&path, &self.old_text)?;
                    self.earlier_files.push(name.clone());
                    saved = Some(name);
                }
                break;
            }
        }
        Ok(saved)
    }

    /// The line in `transcript.md` that names the files with earlier text.
    pub fn earlier_note(&self) -> String {
        if self.earlier_files.is_empty() {
            return String::new();
        }
        let names: Vec<String> = self
            .earlier_files
            .iter()
            .map(|name| format!("`{name}`"))
            .collect();
        format!("{EARLIER_NOTE_START}{}._\n\n", names.join(", "))
    }
}

fn read_transcript(session_path: &Path) -> io::Result<Option<String>> {
    let path = session_path.join("transcript.md");
    match fs::read_to_string(&path) {
        Ok(text) => Ok(Some(text)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!(
                "could not read the earlier lines in {}: {error}. The transcript was not changed",
                path.display()
            ),
        )),
    }
}

/// How many takes the transcript covers. Sessions from before transcribed
/// takes were counted have one.
fn transcribed_takes(session_path: &Path) -> u32 {
    read_capture_progress(session_path).transcribed_take.max(1)
}

/// A line of this run, as it is written in the transcript.
pub struct NewLine {
    pub span_ms: (u64, u64),
    pub track: &'static str,
    pub text: String,
}

/// Puts the new lines between the kept ones, by time. A kept line that the
/// new lines hold word for word is not repeated.
pub fn merge(kept: &[OldLine], new: Vec<NewLine>) -> Vec<String> {
    let texts: BTreeSet<String> = new.iter().map(|line| line.text.clone()).collect();
    let mut new = new.into_iter().peekable();
    let mut merged = Vec::new();
    let mut index = 0;
    while let Some(line) = kept.get(index) {
        // Text with no time belongs to the line above it.
        let block = 1 + kept[index + 1..]
            .iter()
            .take_while(|below| below.span_ms.is_none())
            .count();
        if let Some(span) = line.span_ms {
            let place = (span, line.track().unwrap_or("mic"));
            while let Some(earlier) = new.next_if(|new| (new.span_ms, new.track) < place) {
                merged.push(earlier.text);
            }
        }
        if block > 1 || !texts.contains(&line.text) {
            merged.extend(
                kept[index..index + block]
                    .iter()
                    .map(|line| line.text.clone()),
            );
        }
        index += block;
    }
    merged.extend(new.map(|line| line.text));
    merged
}

#[cfg(test)]
mod tests {
    use super::{AudioFile, KeptTranscript};
    use crate::audio::{write_capture_progress, CaptureProgress};
    use crate::transcript_timeline::{fingerprint, FileRecord, TranscriptTimeline};
    use std::fs;
    use std::path::PathBuf;

    const TRANSCRIPT: &str = "# Transcript: Sync\n\nGenerated by local Apple transcription at Unix time 1.\n\nEngine: `apple`\nModel: `SpeechAnalyzer`\n\n## Clean Conversation\n\n\
        - [00:01.000 - 00:03.000] **call:** First.\n\
        a note typed under it\n\
        - [00:09.000 - 00:12.000] **call:** Second.\n\
        - [00:10.200 - 00:10.400] **mic:** Third.\n\
        \n_Suppressed 2 likely duplicate mic segments caused by speaker bleed._\n\
        \n_Left out 2 mic lines with no speech under them. Most likely made up:_\n\n\
        - [00:04.000 - 00:05.000] you.\n\
        - [00:11.000 - 00:14.000] bye.\n\n";

    struct Session(PathBuf);

    impl Session {
        fn new(label: &str, transcript: &str, transcribed_take: u32) -> Self {
            let path =
                std::env::temp_dir().join(format!("recall-kept-{label}-{}", std::process::id()));
            let _ = fs::remove_dir_all(&path);
            fs::create_dir_all(path.join("audio")).unwrap();
            fs::write(path.join("transcript.md"), transcript).unwrap();
            let progress = CaptureProgress {
                take_count: 3,
                completed_take: 3,
                elapsed_ms: 0,
                transcribed_take,
            };
            write_capture_progress(&path, progress).unwrap();
            Self(path)
        }

        fn save_timeline(&self, through_take: u32) {
            let file = |file: &str, start_ms| FileRecord {
                file: file.to_string(),
                bytes: 5,
                start_ms: Some(start_ms),
                in_transcript: true,
            };
            TranscriptTimeline {
                through_take,
                end_ms: 20_000,
                files: vec![
                    file("call-001.m4a", 0),
                    file("mic-001.m4a", 0),
                    file("call-002.m4a", 9_000),
                    file("mic-002.m4a", 10_500),
                ],
                transcript_fingerprint: fingerprint(TRANSCRIPT),
            }
            .write(&self.0)
            .unwrap();
        }

        /// What is kept when these files are there, each five seconds long.
        fn find(&self, names: &[&str]) -> KeptTranscript {
            let mut files = Vec::new();
            for name in names {
                fs::write(self.0.join("audio").join(name), "audio").unwrap();
                let take: u32 = name[name.len() - 7..name.len() - 4].parse().unwrap();
                let start_ms = files.len() as u64 * 5_000;
                files.push(AudioFile {
                    name: name.to_string(),
                    track: if name.starts_with("mic") {
                        "mic"
                    } else {
                        "call"
                    },
                    take,
                    bytes: 5,
                    start_ms: Some(start_ms),
                    end_ms: Some(start_ms + 5_000),
                    has_lines: true,
                    is_quiet: false,
                });
            }
            KeptTranscript::find(&self.0, &files, true).unwrap()
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn texts(lines: &[super::OldLine]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    #[test]
    fn all_lines_stay_when_no_transcribed_file_is_left() {
        let session = Session::new("all", TRANSCRIPT, 2);
        session.save_timeline(2);
        let kept = session.find(&["mic-003.m4a"]);
        assert_eq!(
            texts(&kept.lines),
            [
                "- [00:01.000 - 00:03.000] **call:** First.",
                "a note typed under it",
                "- [00:09.000 - 00:12.000] **call:** Second.",
                "- [00:10.200 - 00:10.400] **mic:** Third.",
            ]
        );
        assert_eq!(
            texts(&kept.left_out),
            [
                "- [00:04.000 - 00:05.000] you.",
                "- [00:11.000 - 00:14.000] bye.",
            ]
        );
        assert_eq!(kept.in_transcript_ms(0, 0), Some(20_000));
    }

    #[test]
    fn each_track_keeps_the_lines_of_its_own_deleted_files() {
        let session = Session::new("cut", TRANSCRIPT, 2);
        session.save_timeline(2);
        let kept = session.find(&["call-002.m4a", "mic-002.m4a", "mic-003.m4a"]);
        // The mic file of take 2 starts at 10.5 s, the call file at 9 s.
        assert_eq!(
            texts(&kept.lines),
            [
                "- [00:01.000 - 00:03.000] **call:** First.",
                "a note typed under it",
                "- [00:10.200 - 00:10.400] **mic:** Third.",
            ]
        );
        assert_eq!(texts(&kept.left_out), ["- [00:04.000 - 00:05.000] you."]);
        // Known files go back to their places, and the new one after the end.
        let starts: Vec<_> = (0..3)
            .map(|file| kept.in_transcript_ms(file, file as u64 * 5_000))
            .collect();
        assert_eq!(starts, [Some(9_000), Some(10_500), Some(20_000)]);
    }

    #[test]
    fn nothing_is_kept_when_every_transcribed_file_is_left() {
        let session = Session::new("none", TRANSCRIPT, 2);
        session.save_timeline(2);
        let kept = session.find(&[
            "call-001.m4a",
            "mic-001.m4a",
            "call-002.m4a",
            "mic-002.m4a",
            "mic-003.m4a",
        ]);
        assert!(kept.is_empty());
        assert_eq!(kept.in_transcript_ms(4, 20_000), Some(20_000));
    }

    #[test]
    fn a_timeline_older_than_the_transcript_is_not_used() {
        // An older Recall transcribed take 2 and left the timeline of take 1.
        let session = Session::new("older", TRANSCRIPT, 2);
        session.save_timeline(1);
        // One second after the last line, which is a left-out one.
        let mut kept = session.find(&["mic-003.m4a"]);
        assert_eq!(kept.in_transcript_ms(0, 0), Some(15_000));
        let all = "- [00:01.000 - 00:03.000] **call:** First.\n";
        assert!(kept
            .save_what_is_left_out(&session.0, TRANSCRIPT, &[], true)
            .unwrap()
            .is_none());
        // Take 2 would come back from its audio, and its place is not known.
        let mut kept = session.find(&["mic-002.m4a", "mic-003.m4a"]);
        assert!(kept.is_empty());
        let name = kept
            .save_what_is_left_out(&session.0, all, &[], true)
            .unwrap()
            .unwrap();
        assert_eq!(
            fs::read_to_string(session.0.join(name)).unwrap(),
            TRANSCRIPT
        );
    }

    #[test]
    fn a_transcript_from_before_these_headings_is_kept_whole() {
        let session = Session::new("plain", "# Transcript: Sync\n\nTyped by hand.\n", 0);
        assert_eq!(
            texts(&session.find(&["mic-002.m4a"]).lines),
            ["Typed by hand."]
        );
    }
}
