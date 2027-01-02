//! The name search prints for a meeting: one that another command, run from
//! the same folder, resolves to that meeting and no other.

use std::path::{Path, PathBuf};

use crate::config::RecallConfig;
use crate::places::known_places;
use crate::session::{look_up_session, short_session_id};

/// What a command given only a session name has to go on: the configured
/// folder (or `./sessions`) and the list of places. `--storage` and `--all`
/// are not part of it.
pub struct PlainLookup {
    storage_dir: Option<PathBuf>,
    places: Vec<PathBuf>,
}

impl PlainLookup {
    pub fn load() -> Self {
        Self {
            storage_dir: RecallConfig::load().storage_dir,
            places: known_places(),
        }
    }

    /// The short name, else the folder name, else the full path.
    pub fn name_for(&self, session: &Path) -> String {
        session
            .file_name()
            .and_then(|folder| folder.to_str())
            .and_then(|folder| {
                [short_session_id(folder), folder]
                    .into_iter()
                    .find(|name| self.finds(name, session))
            })
            .map(shell_word)
            .unwrap_or_else(|| shell_word(&session.display().to_string()))
    }

    fn finds(&self, name: &str, session: &Path) -> bool {
        look_up_session(self.storage_dir.as_deref(), Path::new(name), &self.places)
            .ok()
            .and_then(|found| found.path.canonicalize().ok())
            .is_some_and(|found| session.canonicalize().is_ok_and(|wanted| found == wanted))
    }
}

/// Quoted unless every character is plain to a shell, so that it can be pasted
/// as one argument.
fn shell_word(text: &str) -> String {
    let plain = |c: char| c.is_alphanumeric() || "@%+=:,./-_".contains(c);
    if text.chars().all(plain) {
        text.to_string()
    } else {
        format!("'{}'", text.replace('\'', r"'\''"))
    }
}
