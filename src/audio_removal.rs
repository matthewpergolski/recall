//! Removes audio that Recall has fully turned into saved text, and nothing
//! else. Audio that stays is named with the reason.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::audio::{audio_dir, SessionLock, HALF_A_COPY};
use crate::history::{clear_work_of_dead_runs, file_check, heard_is_intact, Record, Transcript};
use crate::replace_file::{is_side_file, move_to_free_name, step};

/// Files on their way out have a name of their own, so that no other program
/// can put a new file in their place.
const ON_ITS_WAY_OUT: &str = ".removing-";

#[derive(Debug, Default, PartialEq)]
pub struct Removal {
    pub removed: Vec<String>,
    /// Each file that stays, and why.
    pub stays: Vec<(String, String)>,
}

impl Removal {
    /// What the user is told. Empty when there was nothing to remove.
    pub fn notes(&self, session: &Path) -> Vec<String> {
        let mut notes = Vec::new();
        let is_only_copies = self.removed.iter().all(|name| ALIASES.contains(&&**name));
        if !self.removed.is_empty() {
            notes.push(if is_only_copies {
                format!("Removed only {}.", self.removed.join(" and "))
            } else {
                "Audio discarded after transcript.".to_string()
            });
        }
        if !self.stays.is_empty() {
            let files: Vec<String> = self
                .stays
                .iter()
                .map(|(name, reason)| format!("{name} ({reason})"))
                .collect();
            notes.push(format!(
                "Some audio stays: {}. To remove it, delete it yourself in {}.",
                files.join(", "),
                audio_dir(session).display()
            ));
        }
        notes
    }
}

/// The one place where Recall removes audio from a session, outside of the work
/// folder that a run has for itself.
pub fn remove(file: &Path) -> io::Result<()> {
    fs::remove_file(file)
}

/// Why an audio file may not go. None when all of this holds:
/// - the transcript in place was made from it, or carries its lines
/// - it was decoded to its end, and its track has no line with a bad time
/// - a line belongs to it, or every sample in it is zero
/// - what the recognizer gave for it is in the history, unchanged
/// - for a joined copy: each file in it may go, or is still there
fn reason_to_stay(
    session: &Path,
    record: &Record,
    check: &str,
    there: &[String],
) -> Option<&'static str> {
    if let Some(copy) = record.joined.iter().find(|copy| copy.check == check) {
        let is_saved = |source: &String| {
            there.contains(source) || reason_to_stay(session, record, source, &[]).is_none()
        };
        return (!copy.sources.iter().all(is_saved))
            .then_some("it may have the only copy of audio that was not fully transcribed");
    }
    let Some(file) = record.files.iter().find(|file| file.check == check) else {
        return Some("it is not in the transcript");
    };
    let Some(heard) = &file.heard else {
        return Some("it was not transcribed");
    };
    if !file.is_whole {
        Some("Recall could not read all of it")
    } else if !file.has_words && !file.is_silent {
        Some("no words with a time inside it were found")
    } else if !heard_is_intact(session, heard) {
        Some("the saved words in .recall/history are missing or changed")
    } else {
        None
    }
}

/// Removes what may go. The caller holds the session lock and has checked that
/// the user does not want the audio.
pub fn remove_transcribed_audio(session: &Path, lock: &SessionLock) -> io::Result<Removal> {
    let mut removal = Removal::default();
    let files = audio_files(session)?;
    if files.is_empty() {
        return Ok(removal);
    }
    let transcript = Transcript::read(session)?;
    let for_all = if !lock.is_held() {
        Some("this disk cannot lock files")
    } else if transcript.old_text().is_none() {
        Some("there is no transcript")
    } else if transcript.was_stopped {
        Some("the last transcription was not finished")
    } else if transcript.record.is_none() {
        Some("an older version of Recall transcribed it, so transcribe it again first")
    } else {
        None
    };
    let checks = files
        .iter()
        .map(|path| file_check(path))
        .collect::<io::Result<Vec<_>>>()?;
    for (index, (path, check)) in files.iter().zip(&checks).enumerate() {
        let name = name_of(path);
        // `mic.m4a` is a plain copy when the track has one file.
        let is_plain_copy = is_alias(path) && checks[index + 1..].contains(check);
        let reason = for_all.or_else(|| {
            let record = transcript.record.as_ref()?;
            reason_to_stay(session, record, check, &checks).filter(|_| !is_plain_copy)
        });
        match reason {
            Some(reason) => removal.stays.push((name, reason.to_string())),
            None => match remove_if_unchanged(path, check) {
                Ok(true) => removal.removed.push(name),
                Ok(false) => removal
                    .stays
                    .push((name, "it was changed just now".to_string())),
                Err(error) => {
                    let held = held_name(path);
                    let is_held = !path.exists() && held.exists();
                    let name = if is_held { name_of(&held) } else { name };
                    removal.stays.push((name, error.to_string()));
                }
            },
        }
    }
    Ok(removal)
}

fn held_name(path: &Path) -> PathBuf {
    path.with_file_name(format!("{ON_ITS_WAY_OUT}{}", name_of(path)))
}

fn remove_if_unchanged(path: &Path, check: &str) -> io::Result<bool> {
    let held = held_name(path);
    move_to_free_name(path, &held)?;
    step("hold")?;
    if file_check(&held)? == check {
        remove(&held)?;
        return Ok(true);
    }
    move_to_free_name(&held, path)?;
    Ok(false)
}

/// Clears up after a run that was stopped: removes its private copies of audio,
/// and gives files on their way out their name back. When the name is taken,
/// both files stay. The caller holds the session lock.
pub fn clean_up_after_a_stop(session: &Path) -> io::Result<()> {
    clear_work_of_dead_runs(session)?;
    for path in files_in(&audio_dir(session))? {
        if name_of(&path).starts_with(HALF_A_COPY) {
            remove(&path)?;
        }
        if let Some(name) = name_of(&path).strip_prefix(ON_ITS_WAY_OUT) {
            match move_to_free_name(&path, &path.with_file_name(name)) {
                Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                moved => moved?,
            }
        }
    }
    Ok(())
}

/// Every audio file, the joined copies first. If only part of them can go, a
/// copy is not left without the files it was made from.
pub fn audio_files(session: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = files_in(&audio_dir(session))?;
    files.retain(|path| {
        !is_side_file(path) && path.is_file() && path.extension().is_some_and(|ext| ext == "m4a")
    });
    files.sort_by_key(|path| (!is_alias(path), name_of(path)));
    Ok(files)
}

fn is_alias(path: &Path) -> bool {
    ALIASES.contains(&&*name_of(path))
}

const ALIASES: [&str; 2] = ["mic.m4a", "call.m4a"];

fn files_in(folder: &Path) -> io::Result<Vec<PathBuf>> {
    match fs::read_dir(folder) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        entries => entries?.map(|entry| Ok(entry?.path())).collect(),
    }
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}

#[cfg(test)]
mod tests {
    use super::{clean_up_after_a_stop, remove_if_unchanged};
    use crate::history::file_check;
    use std::fs;

    #[test]
    fn a_file_with_other_content_gets_its_name_back() {
        let name = format!("recall-removal-{}", std::process::id());
        let session = std::env::temp_dir().join(name);
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        let path = audio.join("mic-001.m4a");
        fs::write(&path, "one").unwrap();
        let check = file_check(&path).unwrap();
        fs::write(&path, "two").unwrap();
        assert!(!remove_if_unchanged(&path, &check).unwrap());
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");

        // After a stop, a file on its way out takes no name that is in use.
        let held = audio.join(".removing-mic-001.m4a");
        fs::write(&held, "one").unwrap();
        clean_up_after_a_stop(&session).unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "two");
        fs::remove_file(&path).unwrap();
        clean_up_after_a_stop(&session).unwrap();
        assert!(!held.exists());
        assert!(remove_if_unchanged(&path, &check).unwrap());
        assert!(!path.exists() && !held.exists());
        fs::remove_dir_all(session).unwrap();
    }
}
