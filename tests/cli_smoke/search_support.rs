//! Made-up sessions for the search tests.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

use super::{recall_with_places, unique_storage};

/// A project folder with its sessions, its config and its list of places,
/// all made up, so no test reads the user's own.
pub struct Project {
    pub root: PathBuf,
    pub sessions: PathBuf,
}

impl Project {
    pub fn new(label: &str) -> Self {
        let root = unique_storage(label);
        fs::create_dir_all(root.join("sessions")).unwrap();
        let root = fs::canonicalize(root).unwrap();
        Self {
            sessions: root.join("sessions"),
            root,
        }
    }

    pub fn places_list(&self) -> PathBuf {
        self.root.join("session-places.txt")
    }

    pub fn list_places(&self, places: &[&Path]) {
        let lines: String = places
            .iter()
            .map(|place| format!("{}\n", place.display()))
            .collect();
        fs::write(self.places_list(), lines).unwrap();
    }

    /// Runs Recall from the project folder.
    pub fn run(&self, args: &[&str]) -> Output {
        recall_with_places(&self.places_list())
            .current_dir(&self.root)
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .args(args)
            .output()
            .expect("run recall")
    }

    /// `recall search` that is expected to work and to print no warning.
    pub fn search(&self, args: &[&str]) -> String {
        let mut all = vec!["search"];
        all.extend_from_slice(args);
        let output = self.run(&all);
        let errors = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{args:?}: {errors}");
        assert!(errors.is_empty(), "{args:?}: {errors}");
        String::from_utf8(output.stdout).unwrap()
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// A session in `storage` with the given title and files.
pub fn meeting(
    storage: &Path,
    folder: &str,
    created_at: u64,
    title: &str,
    files: &[(&str, &str)],
) -> PathBuf {
    let session = storage.join(folder);
    fs::create_dir_all(session.join(".recall")).unwrap();
    fs::write(
        session.join(".recall/metadata.json"),
        format!(r#"{{"created_at_unix": {created_at}, "title": "{title}"}}"#),
    )
    .unwrap();
    for (name, text) in files {
        fs::write(session.join(name), text).unwrap();
    }
    session
}
