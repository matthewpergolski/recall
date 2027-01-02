//! What `recall search` does with folders that are odd, locked or not there.

use std::fs;
use std::os::unix::fs::PermissionsExt;

use super::search_support::{meeting, Project};

const NOTES: &[(&str, &str)] = &[("meeting.md", "budget\n")];

#[test]
fn search_keeps_escapes_in_folder_names_off_the_terminal() {
    let project = Project::new("search-escape");
    let storage = project.root.join("st\u{1b}]0;pwn\u{7}ore");
    meeting(&storage, "a\u{1b}[2Jb", 1, "Sync", NOTES);
    let locked = meeting(&storage, "c\u{1b}[2Jd", 2, "Sync", &[]);
    // A folder where a file belongs, so that there is a warning to print.
    fs::create_dir(locked.join("meeting.md")).unwrap();
    project.list_places(&[&storage]);

    let storage = storage.to_str().unwrap();
    for args in [
        &["search", "budget", "--storage", storage][..],
        &["search", "budget", "--all"][..],
    ] {
        let output = project.run(args);
        let printed = [output.stdout, output.stderr].concat();
        let printed = String::from_utf8(printed).unwrap();
        assert!(printed.contains("1 line in 1 meeting."), "{printed:?}");
        assert!(printed.contains("Could not read "), "{printed:?}");
        assert!(!printed.contains(['\u{1b}', '\u{7}']), "{printed:?}");
    }
}

#[test]
fn search_quotes_a_name_that_a_shell_would_read_as_more_than_one_word() {
    let project = Project::new("search-quote");
    meeting(&project.sessions, "202612010900-q&a", 1, "Questions", NOTES);
    meeting(
        &project.sessions,
        "202612020900-it's;done",
        2,
        "Wrap",
        NOTES,
    );

    let found = project.search(&["budget"]);
    assert!(found.contains("Questions    'q&a'\n"), "{found}");
    assert!(found.contains("Wrap    'it'\\''s;done'\n"), "{found}");
}

#[test]
fn search_warns_about_a_session_folder_it_cannot_open() {
    let project = Project::new("search-locked");
    meeting(&project.sessions, "fine", 1, "Fine", NOTES);
    let locked = meeting(&project.sessions, "locked", 2, "Locked", NOTES);
    // A stray file is not a session folder, so it gets no warning.
    fs::write(project.sessions.join(".DS_Store"), "").unwrap();
    // A stray file is not a session folder, so it gets no warning.
    fs::write(project.sessions.join(".DS_Store"), "").unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // The administrator opens it anyway, so there is nothing to test.
    let opens_anyway = fs::read_dir(&locked).is_ok();
    let output = project.run(&["search", "budget"]);
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
    if opens_anyway {
        return;
    }

    assert!(output.status.success(), "{output:?}");
    let errors = String::from_utf8_lossy(&output.stderr);
    let warning = format!("Could not read {}: ", locked.display());
    assert!(errors.starts_with(&warning), "{errors}");
    assert_eq!(errors.lines().count(), 1, "{errors}");
    let found = String::from_utf8_lossy(&output.stdout);
    assert!(found.contains("Searched 1 meeting in"), "{found}");
}

#[test]
fn search_says_when_the_storage_folder_does_not_exist() {
    let project = Project::new("search-typo");
    let typo = project.root.join("sesions");
    let typo = typo.to_str().unwrap();
    for args in [
        &["search", "budget", "--storage", typo][..],
        &["--storage", typo, "search", "budget"][..],
    ] {
        let output = project.run(args);
        assert!(output.status.success(), "{args:?}");
        let errors = String::from_utf8_lossy(&output.stderr);
        assert_eq!(errors, format!("No such folder: {typo}\n"), "{args:?}");
        let found = String::from_utf8_lossy(&output.stdout);
        assert!(found.starts_with("Nothing matched."), "{found}");
    }

    // With no `--storage`, a missing `./sessions` only means nothing is saved.
    fs::remove_dir(&project.sessions).unwrap();
    project.search(&["budget"]);
}
