//! Adds to a transcript whose audio is partly gone.
//!
//! While every file behind the transcript is there, Recall reads all audio and
//! this module has nothing to do. Once one is gone, the old lines stay as they
//! are, and only files that the transcript does not cover are read.

use crate::history::{Record, Transcript};
use crate::old_transcript::{OldLine, OldTranscript};

/// The pause between old lines and new ones when nothing says how long the
/// earlier takes were.
const PAUSE_AFTER_LAST_LINE_MS: u64 = 1_000;

/// A readable audio file, as one transcription found it.
#[derive(Debug, Clone, PartialEq)]
pub struct AudioFile {
    pub name: String,
    pub track: &'static str,
    pub take: u32,
    pub check: String,
    /// On the clock of this run, where the audio it reads starts at zero.
    /// None after a file of unknown length.
    pub start_ms: Option<u64>,
    pub end_ms: Option<u64>,
}

/// The lines that stay, and what they were made from.
#[derive(Debug, Clone, Default)]
pub struct KeptTranscript {
    /// Lines of the conversation, unchanged.
    pub lines: Vec<OldLine>,
    /// Mic lines the transcript lists as left out, unchanged.
    pub left_out: Vec<OldLine>,
    /// None for lines that Recall cannot trace to a file.
    pub record: Option<Record>,
}

impl KeptTranscript {
    /// None when all audio is to be read. `there` holds the take and the check
    /// value of each file on disk.
    pub fn find(old: &Transcript, there: &[(u32, String)], transcribed_take: u32) -> Option<Self> {
        let text = old.old_text()?;
        // Version 0.7.19 writes the transcript and not the record.
        let record = old
            .record
            .clone()
            .filter(|record| old.is_as_written || record.through_take >= transcribed_take);
        let can_read_all = match &record {
            Some(record) => {
                !record.has_untraced_lines
                    && record
                        .files
                        .iter()
                        .filter(|file| file.has_words)
                        .all(|file| there.iter().any(|(_, check)| *check == file.check))
            }
            None => there
                .iter()
                .any(|(take, _)| *take <= transcribed_take.max(1)),
        };
        if can_read_all {
            return None;
        }
        let mut kept = Self {
            record,
            ..Self::default()
        };
        kept.set_lines(text);
        Some(kept)
    }

    pub fn set_lines(&mut self, text: &str) {
        let old = OldTranscript::parse(text);
        self.lines = old.conversation;
        self.left_out = old.left_out;
    }

    pub fn covers(&self, check: &str) -> bool {
        self.record
            .as_ref()
            .is_some_and(|record| record.covers(check))
    }

    /// The time up to which the kept part goes.
    pub fn end_ms(&self) -> u64 {
        let last_line = self
            .lines
            .iter()
            .chain(&self.left_out)
            .filter_map(|line| line.span_ms)
            .map(|(_, end)| end)
            .max()
            .unwrap_or(0);
        match &self.record {
            Some(record) => record.end_ms.max(last_line),
            None => last_line + PAUSE_AFTER_LAST_LINE_MS,
        }
    }

    /// How much later each file is in the transcript than on the clock of this
    /// run. A file that an earlier run found goes where that run put it. The
    /// others follow after the kept part, as far apart as they are now. Without
    /// a clock that both tracks share, each track follows for itself.
    pub fn shifts_ms(&self, files: &[AudioFile], share_a_clock: bool) -> Vec<i64> {
        let known: Vec<Option<i64>> = files
            .iter()
            .map(|file| Some(self.recorded_start_ms(file)? as i64 - file.start_ms? as i64))
            .collect();
        let first_new = |track: &str| {
            let new = files
                .iter()
                .zip(&known)
                .filter(|(file, known)| known.is_none() && (share_a_clock || file.track == track));
            new.filter_map(|(file, _)| file.start_ms).min().unwrap_or(0)
        };
        let after_kept = |track| self.end_ms() as i64 - first_new(track) as i64;
        files
            .iter()
            .zip(&known)
            .map(|(file, known)| known.unwrap_or_else(|| after_kept(file.track)))
            .collect()
    }

    fn recorded_start_ms(&self, file: &AudioFile) -> Option<u64> {
        let files = &self.record.as_ref()?.files;
        files.iter().find(|old| old.check == file.check)?.start_ms
    }

    /// Adds what is known about the kept lines to the record of this run.
    pub fn add_to(&self, record: &mut Record) {
        record.end_ms = record.end_ms.max(self.end_ms());
        record.has_untraced_lines = self.record.is_none();
        let Some(old) = &self.record else {
            return;
        };
        record.has_untraced_lines = old.has_untraced_lines;
        record.through_take = record.through_take.max(old.through_take);
        for file in &old.files {
            match record.files.iter_mut().find(|new| new.check == file.check) {
                None => record.files.push(file.clone()),
                // This run did not read it, so the earlier finding stands.
                Some(new) if new.heard.is_none() => *new = file.clone(),
                Some(_) => {}
            }
        }
        record
            .files
            .sort_by(|a, b| (a.take, &a.file).cmp(&(b.take, &b.file)));
    }

    /// Files of takes the transcript goes past, whose place in it is not known.
    pub fn out_of_order<'a>(&self, files: &'a [AudioFile]) -> Vec<&'a str> {
        let through_take = self.record.as_ref().map_or(0, |record| record.through_take);
        files
            .iter()
            .filter(|file| file.take <= through_take && self.recorded_start_ms(file).is_none())
            .map(|file| file.name.as_str())
            .collect()
    }
}

/// A line of this run, as it is written in the transcript.
pub struct NewLine {
    pub span_ms: (u64, u64),
    pub track: &'static str,
    pub text: String,
}

/// Puts the new lines between the kept ones, by time.
pub fn merge(kept: &[OldLine], new: Vec<NewLine>) -> Vec<String> {
    let mut new = new.into_iter().peekable();
    let mut merged = Vec::new();
    for line in kept {
        // Text with no time belongs to the line above it.
        if let Some(span) = line.span_ms {
            let place = (span, line.track().unwrap_or("mic"));
            while let Some(earlier) = new.next_if(|new| (new.span_ms, new.track) < place) {
                merged.push(earlier.text);
            }
        }
        merged.push(line.text.clone());
    }
    merged.extend(new.map(|line| line.text));
    merged
}

#[cfg(test)]
mod tests {
    use super::{merge, AudioFile, KeptTranscript, NewLine};
    use crate::history::{FileRecord, Record, Transcript};

    const TEXT: &str = "# Transcript: Sync\n\nGenerated by local Apple transcription at Unix time 1.\n\nEngine: `apple`\nModel: `SpeechAnalyzer`\n\n## Clean Conversation\n\n\
        - [00:01.000 - 00:03.000] **call:** First.\n\
        a note typed under it\n\
        - [00:09.000 - 00:12.000] **call:** Second.\n\
        \n_Suppressed 2 likely duplicate mic segments caused by speaker bleed._\n\
        \n_Left out 1 mic line with no speech under them. Most likely made up:_\n\n\
        - [00:11.000 - 00:14.000] bye.\n\n";

    fn record(has_untraced_lines: bool) -> Record {
        let file = |name: &str, start_ms, has_words| FileRecord {
            file: format!("{name}.m4a"),
            take: 1,
            check: name.to_string(),
            start_ms: Some(start_ms),
            heard: None,
            has_words,
            is_silent: false,
            is_whole: true,
        };
        Record {
            transcript: String::new(),
            through_take: 2,
            end_ms: 20_000,
            has_untraced_lines,
            files: vec![file("first", 0, true), file("unheard", 9_000, false)],
            joined: Vec::new(),
        }
    }

    fn find(record: Option<Record>, there: &[(u32, &str)]) -> Option<KeptTranscript> {
        let old = Transcript {
            text: Some(TEXT.to_string()),
            record,
            ..Transcript::default()
        };
        let there: Vec<_> = there
            .iter()
            .map(|(take, check)| (*take, check.to_string()))
            .collect();
        KeptTranscript::find(&old, &there, 2)
    }

    fn found(check: &str, take: u32, start_ms: u64) -> AudioFile {
        AudioFile {
            name: format!("{check}.m4a"),
            track: "mic",
            take,
            check: check.to_string(),
            start_ms: Some(start_ms),
            end_ms: Some(start_ms + 5_000),
        }
    }

    #[test]
    fn all_audio_is_read_while_the_files_with_words_are_there() {
        assert!(find(Some(record(false)), &[(1, "first"), (3, "new")]).is_none());
        let kept = find(Some(record(false)), &[(1, "unheard"), (3, "new")]).unwrap();
        assert_eq!(kept.lines.len(), 3);
        assert_eq!(kept.left_out.len(), 1);
        assert!(kept.covers("first") && !kept.covers("unheard"));
        // Lines from before there were records have no file that brings them back.
        assert!(find(Some(record(true)), &[(1, "first")]).is_some());
    }

    #[test]
    fn without_a_record_the_takes_decide() {
        assert!(find(None, &[(2, "second")]).is_none());
        let kept = find(None, &[(3, "new")]).unwrap();
        assert_eq!(kept.end_ms(), 15_000);
        // An older version transcribed another take since the record was made.
        let older = Record {
            through_take: 1,
            ..record(false)
        };
        assert!(find(Some(older), &[(3, "new")]).unwrap().record.is_none());
    }

    #[test]
    fn a_known_file_goes_to_its_place_and_others_follow() {
        let kept = find(Some(record(false)), &[]).unwrap();
        let files = [
            found("unheard", 1, 0),
            found("late", 2, 5_000),
            found("new", 3, 10_000),
        ];
        assert_eq!(kept.shifts_ms(&files, true), [9_000, 15_000, 15_000]);
        assert_eq!(kept.out_of_order(&files), ["late.m4a"]);
        // The call starts at zero and the mic after its older file.
        let call = AudioFile {
            track: "call",
            ..found("new call", 3, 0)
        };
        let files = [call, found("unheard", 1, 0), found("new", 3, 5_000)];
        assert_eq!(kept.shifts_ms(&files, false), [20_000, 9_000, 15_000]);
    }

    #[test]
    fn new_lines_go_between_old_ones_and_typed_text_stays_under_its_line() {
        let kept = find(Some(record(false)), &[]).unwrap();
        let new = |start, text: &str| NewLine {
            span_ms: (start, start + 1_000),
            track: "mic",
            text: text.to_string(),
        };
        assert_eq!(
            merge(
                &kept.lines,
                vec![new(4_000, "between"), new(30_000, "after")]
            ),
            [
                "- [00:01.000 - 00:03.000] **call:** First.",
                "a note typed under it",
                "between",
                "- [00:09.000 - 00:12.000] **call:** Second.",
                "after",
            ]
        );
    }
}
