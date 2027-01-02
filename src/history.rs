//! What each transcription heard, and the transcript it replaced.
//!
//! ```text
//! .recall/history/0007/heard/       what the recognizer gave, as it wrote it
//! .recall/history/0007/record.json  what transcript.md was made from
//! .recall/history/0007/replaced.md  the transcript.md before that
//! .recall/history/0007/older-*/     other text of earlier runs that it moved aside
//! .recall/history/current           the number of the run that is in place
//! ```
//!
//! Recall changes nothing in the folder of a run once the run is done.

use std::fs::{self, File};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::replace_file::{
    is_side_file, move_to_free_name, replace_file, step, swap_files, sync, sync_folder, write_new,
};
use crate::session::{
    history_dir, read_session_title, starting_transcript, transcription_work_dir,
};

/// What a transcript was made from.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Record {
    /// The check value of `transcript.md` as Recall wrote it.
    pub transcript: String,
    /// The last finished take when the transcript was written.
    pub through_take: u32,
    /// Where the last take ends.
    pub end_ms: u64,
    /// It has lines that Recall cannot trace to a file. Version 0.7.19 and
    /// older kept no records.
    pub has_untraced_lines: bool,
    pub files: Vec<FileRecord>,
    pub joined: Vec<JoinedCopy>,
}

/// An audio file. It is known by its content: a name can be used again.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FileRecord {
    pub file: String,
    pub take: u32,
    pub check: String,
    /// None when ffmpeg gave no length for a file before this one.
    pub start_ms: Option<u64>,
    /// The run that gave this file to the recognizer, and what it heard on the
    /// track of this file. None when no run did.
    pub heard: Option<Heard>,
    /// At least one line of the transcript belongs to this file.
    pub has_words: bool,
    /// Every sample is zero, so there are no words to find.
    pub is_silent: bool,
    /// It was decoded to its end without an error, and every line the
    /// recognizer gave for its track has a usable time.
    pub is_whole: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Heard {
    pub run: u32,
    /// Every file that Recall read the words from.
    pub files: Vec<SavedFile>,
}

/// A file in the `heard` folder of a run, as it was when Recall read it.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SavedFile {
    pub file: String,
    pub check: String,
}

/// A file that Recall made by joining others, such as `mic.m4a`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JoinedCopy {
    pub check: String,
    pub sources: Vec<String>,
}

impl Record {
    /// True when the lines of this audio are in the transcript.
    pub fn covers(&self, check: &str) -> bool {
        let has_words = |check: &str| {
            self.files
                .iter()
                .any(|file| file.check == check && file.has_words)
        };
        has_words(check)
            || self.joined.iter().any(|copy| {
                copy.check == check && copy.sources.iter().all(|source| has_words(source))
            })
    }

    /// Names the takes that neither the transcript nor the audio folder has.
    pub fn missing_takes_note(&self) -> Option<String> {
        // Lines without a file may come from any take.
        if self.has_untraced_lines {
            return None;
        }
        let missing: Vec<String> = (1..=self.through_take)
            .filter(|take| !self.files.iter().any(|file| file.take == *take))
            .map(|take| take.to_string())
            .collect();
        (!missing.is_empty()).then(|| {
            format!(
                "There was no audio to read for take {}, so the transcript has nothing from it.",
                missing.join(", ")
            )
        })
    }

    /// True when what the recognizer gave for every file is still there.
    pub fn is_intact(&self, session: &Path) -> bool {
        let heard = self.files.iter().filter_map(|file| file.heard.as_ref());
        heard
            .into_iter()
            .all(|heard| heard_is_intact(session, heard))
    }

    /// The same files and the same words as the newer `other`, whatever the run numbers
    /// and the time say.
    pub fn is_same_result(&self, other: &Self) -> bool {
        let plain = |record: &Self| {
            let mut files = record.files.clone();
            for heard in files.iter_mut().filter_map(|file| file.heard.as_mut()) {
                heard.run = 0;
            }
            (
                files,
                record.end_ms,
                record.through_take,
                record.has_untraced_lines,
            )
        };
        plain(self) == plain(other) && other.joined.iter().all(|copy| self.joined.contains(copy))
    }
}

/// The transcript on disk, and what is known about it.
#[derive(Debug, Clone, Default)]
pub struct Transcript {
    /// None when there is no file.
    pub text: Option<String>,
    /// The text a new session starts with.
    pub is_start: bool,
    /// The record it was made from, if any.
    pub record: Option<Record>,
    /// The number of that record's run.
    pub run: u32,
    /// Byte for byte as Recall wrote it.
    pub is_as_written: bool,
    /// The run that wrote it was stopped before its last step.
    pub was_stopped: bool,
}

impl Transcript {
    pub fn read(session: &Path) -> io::Result<Self> {
        let text = match fs::read_to_string(session.join("transcript.md")) {
            Ok(text) => Some(text),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => {
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not read transcript.md: {error}. It was not changed"),
                ))
            }
        };
        let check = check_value(text.as_deref().unwrap_or_default().as_bytes());
        let run = current_run(session)?;
        let record = read_record(session, run)?;
        let is_start = text.as_ref().is_some_and(|text| {
            text.trim().is_empty()
                || read_session_title(session)
                    .is_ok_and(|title| *text == starting_transcript(&title))
        });
        let as_it_is = Self {
            is_as_written: record.as_ref().is_some_and(|it| it.transcript == check),
            text,
            is_start,
            record,
            run,
            was_stopped: false,
        };
        if as_it_is.is_as_written {
            return Ok(as_it_is);
        }
        // A run that was stopped after the swap left a record and no pointer.
        let mut stopped = Vec::new();
        for number in run_numbers(session)? {
            if number > run {
                stopped.extend(read_record(session, number)?.map(|record| (number, record)));
            }
        }
        stopped.retain(|(_, record)| record.transcript == check);
        let mut stopped = stopped.into_iter();
        Ok(match (stopped.next(), stopped.next()) {
            (Some((run, record)), None) => Self {
                record: Some(record),
                run,
                is_as_written: true,
                was_stopped: true,
                ..as_it_is
            },
            _ => as_it_is,
        })
    }

    /// The text to keep or to copy. None when there is nothing of value.
    pub fn old_text(&self) -> Option<&str> {
        self.text.as_deref().filter(|_| !self.is_start)
    }
}

fn run_folder(session: &Path, run: u32) -> PathBuf {
    history_dir(session).join(format!("{run:04}"))
}

fn current_run(session: &Path) -> io::Result<u32> {
    let number = read_if_there(&history_dir(session).join("current"))?;
    let number = String::from_utf8_lossy(&number).trim().parse();
    Ok(number.unwrap_or(0))
}

/// None when there is no record, and when it is damaged.
fn read_record(session: &Path, run: u32) -> io::Result<Option<Record>> {
    let text = read_if_there(&run_folder(session, run).join("record.json"))?;
    Ok(serde_json::from_slice(&text).ok())
}

/// Empty when there is no such file. A file that is there and cannot be read
/// is an error.
fn read_if_there(path: &Path) -> io::Result<Vec<u8>> {
    match fs::read(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(error) => Err(io::Error::new(
            error.kind(),
            format!("could not read {}: {error}", path.display()),
        )),
        read => read,
    }
}

fn run_numbers(session: &Path) -> io::Result<Vec<u32>> {
    let entries = match fs::read_dir(history_dir(session)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        entries => entries?,
    };
    let mut numbers = Vec::new();
    for entry in entries {
        numbers.extend(
            entry?
                .file_name()
                .to_str()
                .and_then(|name| name.parse::<u32>().ok()),
        );
    }
    numbers.sort_unstable();
    Ok(numbers)
}

/// Stands in the `in-use` file of a run that could not lock it. Nothing then
/// tells whether that run has ended, so its work folder stays.
const NO_LOCK: &[u8] = b"no lock\n";

/// The folders of one run. `heard` lasts when it has words, whatever becomes of
/// the run. `work` is gone when the run ends.
pub struct Run {
    pub number: u32,
    folder: PathBuf,
    pub heard: PathBuf,
    pub work: PathBuf,
    /// Tells the next run whether this one still uses `work`.
    _in_use: File,
}

impl Run {
    /// The caller holds the session lock.
    pub fn start(session: &Path) -> io::Result<Self> {
        let all_work = transcription_work_dir(session);
        fs::create_dir_all(&all_work)?;
        let number = run_numbers(session)?.last().map_or(1, |last| last + 1);
        Self::open(session, &all_work, number)
    }

    fn open(session: &Path, all_work: &Path, number: u32) -> io::Result<Self> {
        let folder = run_folder(session, number);
        let heard = folder.join("heard");
        fs::create_dir_all(&heard)?;
        let work = all_work.join(format!("run-{number}"));
        fs::create_dir(&work)?;
        let mut in_use = File::create(work.join("in-use"))?;
        if in_use.try_lock().is_err() {
            in_use.write_all(NO_LOCK)?;
        }
        Ok(Self {
            number,
            folder,
            heard,
            work,
            _in_use: in_use,
        })
    }

    /// Makes sure that what was heard is on disk.
    pub fn save_heard(&self) -> io::Result<()> {
        for (_, path) in files_below(&self.heard)? {
            sync(&File::open(&path)?)?;
            if let Some(folder) = path.parent() {
                sync_folder(folder)?;
            }
        }
        sync_folder(&self.heard)?;
        sync_folder(&self.folder)?;
        if let Some(history) = self.folder.parent() {
            sync_folder(history)?;
            if let Some(internal) = history.parent() {
                sync_folder(internal)?;
            }
        }
        step("heard")
    }

    /// Recall deletes and overwrites no text that an earlier run left. This
    /// moves a folder with such text into the history, so that its place is free.
    pub fn keep_older(&self, folder: &Path, name: &str) -> io::Result<()> {
        // This removes only a folder with nothing in it.
        if fs::remove_dir(folder).is_ok() {
            return Ok(());
        }
        match move_to_free_name(folder, &self.folder.join(format!("older-{name}"))) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
            moved => moved,
        }
    }

    /// Forgets what this run heard, when the run before heard the same. Other
    /// text in its folder stays, such as that of a failed try.
    pub fn discard<'a>(self, heard: impl Iterator<Item = &'a SavedFile>) {
        for saved in heard {
            let _ = fs::remove_file(self.heard.join(&saved.file));
        }
    }
}

impl Drop for Run {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.work);
        remove_if_nothing_was_heard(&self.folder);
    }
}

/// Work folders hold copies of audio. One that a stopped run left is removed.
/// The caller holds the session lock.
pub fn clear_work_of_dead_runs(session: &Path) -> io::Result<()> {
    let entries = match fs::read_dir(transcription_work_dir(session)) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        entries => entries?,
    };
    for entry in entries {
        let entry = entry?;
        let name = entry.file_name();
        let Some(number) = name.to_str().and_then(|name| name.strip_prefix("run-")) else {
            continue;
        };
        let is_dead = match File::open(entry.path().join("in-use")) {
            Ok(in_use) => in_use.metadata()?.len() == 0 && in_use.try_lock().is_ok(),
            Err(error) => error.kind() == io::ErrorKind::NotFound,
        };
        if is_dead {
            fs::remove_dir_all(entry.path())?;
            if let Ok(number) = number.parse() {
                remove_if_nothing_was_heard(&run_folder(session, number));
            }
        }
    }
    Ok(())
}

/// Removes the folder of a run that heard nothing. Anything in it beside
/// `heard`, and any error while looking, is a reason to keep it.
fn remove_if_nothing_was_heard(run_folder: &Path) {
    let heard_nothing = || -> io::Result<bool> {
        for entry in fs::read_dir(run_folder)? {
            let path = entry?.path();
            if !path.ends_with("heard") && !is_side_file(&path) {
                return Ok(false);
            }
        }
        for (_, path) in files_below(&run_folder.join("heard"))? {
            let text = fs::read_to_string(path)?;
            if !["", "WEBVTT"].contains(&text.trim()) {
                return Ok(false);
            }
        }
        Ok(true)
    };
    // The first one removes only a folder with nothing in it.
    if fs::remove_dir(run_folder).is_err() && heard_nothing().unwrap_or(false) {
        let _ = fs::remove_dir_all(run_folder);
    }
}

/// Every file in a folder and the folders in it, by name.
fn files_below(folder: &Path) -> io::Result<Vec<(String, PathBuf)>> {
    let mut files = Vec::new();
    for entry in fs::read_dir(folder)? {
        let entry = entry?;
        let path = entry.path();
        let name = path.file_name().unwrap_or_default().to_string_lossy();
        if entry.file_type()?.is_dir() {
            let below = files_below(&path)?;
            files.extend(
                below
                    .into_iter()
                    .map(|(below, path)| (format!("{name}/{below}"), path)),
            );
        } else if !is_side_file(&path) {
            files.push((name.into_owned(), path));
        }
    }
    files.sort();
    Ok(files)
}

/// True when every file that Recall read the words from is there, unchanged.
pub fn heard_is_intact(session: &Path, heard: &Heard) -> bool {
    let folder = run_folder(session, heard.run).join("heard");
    let is_intact = |saved: &SavedFile| {
        file_check(&folder.join(&saved.file)).is_ok_and(|check| check == saved.check)
    };
    !heard.files.is_empty() && heard.files.iter().all(is_intact)
}

/// What became of a new transcript once it was in place.
#[derive(Debug, Default)]
pub struct Published {
    /// The copy of an edit that was saved in the last moment.
    pub late_edit: Option<String>,
    /// Why it is not known to be on disk. No audio may go then.
    pub unconfirmed: Option<String>,
}

/// Puts `text` in place of `old`, and keeps the file it replaces. The caller
/// holds the session lock.
pub fn publish(
    session: &Path,
    run: &Run,
    text: &str,
    old: &Transcript,
    record: Option<&Record>,
) -> io::Result<Published> {
    let replaced = run.folder.join("replaced.md");
    let record_path = run.folder.join("record.json");
    let swap = || -> io::Result<()> {
        if let Some(record) = record {
            write_new(&record_path, &serde_json::to_vec_pretty(record)?)?;
        }
        write_new(&replaced, text.as_bytes())?;
        sync_folder(&run.folder)?;
        step("record")?;
        swap_files(&replaced, &session.join("transcript.md"))
    };
    if let Err(error) = swap() {
        // Nothing was replaced, so there is nothing to keep.
        let _ = fs::remove_file(&replaced);
        let _ = fs::remove_file(&record_path);
        return Err(error);
    }
    // From here on the new transcript is in place, and the old one is saved.
    let mut published = Published::default();
    let was = fs::read(&replaced).ok();
    if was.as_deref() != old.text.as_deref().map(str::as_bytes) {
        if let Some(was) = &was {
            published.late_edit = Some(save_visible_copy(session, was)?);
        }
    } else if old.is_start {
        fs::remove_file(&replaced)?;
    }
    let confirmed = match record {
        Some(_) => step("swap").and_then(|()| confirm(session, run.number)),
        None => sync_folder(session),
    };
    if let Err(error) = confirmed {
        published.unconfirmed = Some(error.to_string());
    }
    Ok(published)
}

/// The last steps of a run: make sure that its transcript is on disk, and then
/// note that its record is the one that counts.
pub fn confirm(session: &Path, run: u32) -> io::Result<()> {
    sync_folder(session)?;
    sync_folder(&run_folder(session, run))?;
    let history = history_dir(session);
    replace_file(&history.join("current"), &format!("{run:04}\n"))?;
    step("pointer")?;
    sync_folder(&history)
}

/// Gives the transcript another title, and keeps the file before that. A
/// heading that the user changed stays.
pub fn change_title(session: &Path, old_title: &str, title: &str) -> io::Result<bool> {
    let old = Transcript::read(session)?;
    let Some(rest) = old
        .text
        .as_deref()
        .and_then(|text| text.strip_prefix(&format!("# Transcript: {old_title}\n")))
    else {
        return Ok(false);
    };
    if old_title == title {
        return Ok(false);
    }
    let text = format!("# Transcript: {title}\n{rest}");
    let record = old
        .record
        .clone()
        .filter(|_| old.is_as_written)
        .map(|record| Record {
            transcript: check_value(text.as_bytes()),
            ..record
        });
    let run = Run::start(session)?;
    fs::remove_dir(&run.heard)?;
    publish(session, &run, &text, &old, record.as_ref())?;
    Ok(true)
}

/// The names of the files with earlier text, the oldest first.
pub fn visible_copies(session: &Path) -> io::Result<Vec<String>> {
    let mut copies = Vec::new();
    for entry in fs::read_dir(session)? {
        let name = entry?.file_name().to_string_lossy().into_owned();
        copies.extend(copy_number(&name).map(|number| (number, name)));
    }
    copies.sort();
    Ok(copies.into_iter().map(|(_, name)| name).collect())
}

fn copy_number(name: &str) -> Option<u32> {
    let number = name.strip_prefix("transcript-earlier-")?;
    number.strip_suffix(".md")?.parse().ok()
}

/// Saves text beside the transcript, unless it is there already.
pub fn save_visible_copy(session: &Path, text: &[u8]) -> io::Result<String> {
    let copies = visible_copies(session)?;
    for name in &copies {
        if fs::read(session.join(name))? == text {
            return Ok(name.clone());
        }
    }
    let mut number = copies
        .last()
        .and_then(|name| copy_number(name))
        .unwrap_or(0);
    loop {
        number += 1;
        let name = format!("transcript-earlier-{number}.md");
        match write_new(&session.join(&name), text) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            written => {
                written?;
                sync_folder(session)?;
                return Ok(name);
            }
        }
    }
}

/// FNV-1a and the length. The same bytes give the same value in every build.
/// It tells versions of a file apart. It is no protection against forgery.
struct Check {
    hash: u64,
    bytes: u64,
}

impl Check {
    const START: Self = Self {
        hash: 0xcbf2_9ce4_8422_2325,
        bytes: 0,
    };

    fn add(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.hash = (self.hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3);
        }
        self.bytes += bytes.len() as u64;
    }

    fn value(&self) -> String {
        format!("{}-{:016x}", self.bytes, self.hash)
    }
}

pub fn check_value(bytes: &[u8]) -> String {
    let mut check = Check::START;
    check.add(bytes);
    check.value()
}

pub fn file_check(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut check = Check::START;
    let mut buffer = vec![0; 1 << 16];
    loop {
        match file.read(&mut buffer)? {
            0 => return Ok(check.value()),
            read => check.add(&buffer[..read]),
        }
    }
}

/// Saves a record that has every audio file of the session in the transcript.
#[cfg(test)]
pub fn record_as_transcribed(session: &Path, through_take: u32) {
    let run = Run::start(session).unwrap();
    fs::write(run.heard.join("chunk.txt"), "words").unwrap();
    let heard = Heard {
        run: run.number,
        files: vec![SavedFile {
            file: "chunk.txt".to_string(),
            check: check_value(b"words"),
        }],
    };
    let files = fs::read_dir(session.join("audio"))
        .unwrap()
        .map(|entry| {
            let path = entry.unwrap().path();
            FileRecord {
                file: path.file_name().unwrap().to_string_lossy().into_owned(),
                take: 1,
                check: file_check(&path).unwrap(),
                start_ms: Some(0),
                heard: Some(heard.clone()),
                has_words: true,
                is_silent: false,
                is_whole: true,
            }
        })
        .collect();
    let text = fs::read(session.join("transcript.md")).unwrap_or_default();
    let record = Record {
        transcript: check_value(&text),
        through_take,
        end_ms: 0,
        has_untraced_lines: false,
        files,
        joined: Vec::new(),
    };
    let text = serde_json::to_vec(&record).unwrap();
    write_new(&run.folder.join("record.json"), &text).unwrap();
    confirm(session, run.number).unwrap();
}

#[cfg(test)]
mod tests {
    use super::{
        change_title, clear_work_of_dead_runs, publish, record_as_transcribed, visible_copies, Run,
        Transcript, NO_LOCK,
    };
    use crate::audio::lock_session;
    use std::fs;
    use std::path::{Path, PathBuf};

    const TEXT: &str = "# Transcript: Sync\n\n- [00:00.000 - 00:01.000] **mic:** Hello.\n";

    fn session(label: &str) -> PathBuf {
        let name = format!("recall-history-{label}-{}", std::process::id());
        let session = std::env::temp_dir().join(name);
        fs::create_dir_all(session.join("audio")).unwrap();
        fs::write(session.join("transcript.md"), TEXT).unwrap();
        session
    }

    #[test]
    fn a_change_in_the_last_moment_is_saved() {
        let session = session("late");
        let path = session.as_path();
        let _lock = lock_session(path).unwrap();
        let old = Transcript::read(path).unwrap();
        let typed = format!("{TEXT}typed just now\n");
        fs::write(path.join("transcript.md"), &typed).unwrap();

        let run = Run::start(path).unwrap();
        let published = publish(path, &run, "new", &old, None).unwrap();
        assert_eq!(
            published.late_edit.as_deref(),
            Some("transcript-earlier-1.md")
        );
        assert_eq!(
            fs::read_to_string(path.join("transcript.md")).unwrap(),
            "new"
        );
        let copy = fs::read_to_string(path.join("transcript-earlier-1.md")).unwrap();
        assert_eq!(copy, typed);
        fs::remove_dir_all(session).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn what_cannot_be_read_does_not_count_as_missing() {
        use std::os::unix::fs::PermissionsExt;
        let session = session("unreadable");
        let path = session.as_path();
        let _lock = lock_session(path).unwrap();
        record_as_transcribed(path, 1);
        let set_mode = |file: &Path, mode| {
            fs::set_permissions(file, fs::Permissions::from_mode(mode)).unwrap();
        };
        let history = path.join(".recall/history");
        for file in [history.join("current"), history.join("0001/record.json")] {
            set_mode(&file, 0o000);
            assert!(Transcript::read(path).is_err(), "{}", file.display());
            set_mode(&file, 0o600);
        }
        assert!(Transcript::read(path).unwrap().record.is_some());

        // A run that could not lock its work may still go on.
        let work = path.join(".recall/work/transcription/run-9");
        fs::create_dir_all(&work).unwrap();
        fs::write(work.join("in-use"), NO_LOCK).unwrap();
        clear_work_of_dead_runs(path).unwrap();
        assert!(work.exists());
        fs::write(work.join("in-use"), "").unwrap();
        clear_work_of_dead_runs(path).unwrap();
        assert!(!work.exists());
        fs::remove_dir_all(session).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_run_folder_that_cannot_be_read_stays() {
        use std::os::unix::fs::PermissionsExt;
        let session = session("unreadable-run");
        let run = Run::start(&session).unwrap();
        let heard = run.heard.clone();
        // One of these cannot be looked into. The others have no words.
        let folders: Vec<PathBuf> = (0..9).map(|name| heard.join(name.to_string())).collect();
        for folder in &folders {
            fs::create_dir(folder).unwrap();
            fs::write(folder.join("chunk-00000.txt"), "").unwrap();
        }
        fs::write(folders[4].join("chunk-00000.txt"), "words").unwrap();
        fs::set_permissions(&folders[4], fs::Permissions::from_mode(0o300)).unwrap();
        drop(run);
        fs::set_permissions(&folders[4], fs::Permissions::from_mode(0o700)).unwrap();
        for folder in &folders {
            assert!(folder.join("chunk-00000.txt").exists());
        }
        fs::remove_dir_all(session).unwrap();
    }

    #[test]
    fn a_new_title_keeps_the_record_and_the_text_before() {
        let session = session("title");
        let path = session.as_path();
        let _lock = lock_session(path).unwrap();
        record_as_transcribed(path, 3);
        assert!(!change_title(path, "Another", "Lease").unwrap());
        assert!(change_title(path, "Sync", "Lease").unwrap());

        let now = Transcript::read(path).unwrap();
        assert!(now
            .text
            .as_ref()
            .unwrap()
            .starts_with("# Transcript: Lease\n\n- ["));
        assert!(now.is_as_written && !now.was_stopped);
        assert_eq!(now.record.unwrap().through_take, 3);
        let before = path.join(".recall/history/0002/replaced.md");
        assert_eq!(fs::read_to_string(before).unwrap(), TEXT);
        assert!(visible_copies(path).unwrap().is_empty());
        fs::remove_dir_all(session).unwrap();
    }
}
