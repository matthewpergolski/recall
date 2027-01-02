//! Which folders `recall search` reads, the names it prints, and what it does
//! when something is wrong.

use std::fs;
use std::path::{Path, PathBuf};

use super::search_support::{meeting, Project};

/// The name printed after each meeting title, in order.
fn printed_names(found: &str) -> Vec<String> {
    found
        .lines()
        .filter(|line| !line.starts_with(' '))
        .filter_map(|line| line.split_once("    ").map(|(_, name)| name.to_string()))
        .collect()
}

/// Passes a printed name to another command, from the same folder, and returns
/// the notes of the meeting that command picked.
fn notes_of(project: &Project, name: &str) -> String {
    let export = project.root.join("export.md");
    let _ = fs::remove_file(&export);
    let output = project.run(&["export", name, "--output", export.to_str().unwrap()]);
    assert!(
        output.status.success(),
        "{name}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    fs::read_to_string(export).unwrap()
}

fn same_title(storage: &Path, folder: &str, created_at: u64, marker: &str) -> PathBuf {
    let notes = format!("Budget talk {marker}\n");
    meeting(
        storage,
        folder,
        created_at,
        "Weekly",
        &[
            ("meeting.md", notes.as_str()),
            ("transcript.md", "# Transcript: Weekly\n"),
        ],
    )
}

#[test]
fn search_names_tell_apart_meetings_with_one_title_in_a_folder() {
    let project = Project::new("search-names-one");
    same_title(&project.sessions, "202612010900-weekly", 1, "older");
    same_title(&project.sessions, "202612080900-weekly", 2, "newer");
    same_title(&project.sessions, "202612150900-weekly-retro", 3, "retro");

    let names = printed_names(&project.search(&["budget"]));
    assert_eq!(
        names,
        ["weekly-retro", "202612080900-weekly", "202612010900-weekly"]
    );
    for (name, marker) in names.iter().zip(["retro", "newer", "older"]) {
        let notes = notes_of(&project, name);
        assert!(notes.contains(marker), "{name}: {notes}");
    }
}

#[test]
fn search_names_tell_apart_meetings_across_folders() {
    let project = Project::new("search-names-two");
    let other = project.root.join("other");
    same_title(&project.sessions, "202612010900-weekly", 1, "here");
    same_title(&other, "202612080900-weekly", 2, "there");
    // The same folder name in both places can only be told apart by path.
    same_title(&project.sessions, "202612150900-standup", 3, "standup-here");
    let twin = same_title(&other, "202612150900-standup", 3, "standup-there");
    project.list_places(&[&other]);

    let found = project.search(&["budget", "--all"]);
    let names = printed_names(&found);
    assert_eq!(
        names,
        [
            "standup".to_string(),
            "weekly".to_string(),
            twin.display().to_string(),
            "202612080900-weekly".to_string(),
        ]
    );
    for (name, marker) in names
        .iter()
        .zip(["standup-here", "here", "standup-there", "there"])
    {
        let notes = notes_of(&project, name);
        assert!(
            notes.contains(&format!("Budget talk {marker}\n")),
            "{name}: {notes}"
        );
    }

    // Each folder heads its own results, this one first.
    let here = found
        .find(&format!(
            "Recall sessions in {}\n",
            project.sessions.display()
        ))
        .unwrap();
    let there = found
        .find(&format!("Recall sessions in {}\n", other.display()))
        .unwrap();
    assert!(here < there, "{found}");
    assert!(
        found.ends_with(
            "4 lines in 4 meetings. Searched 4 meetings in every folder Recall has used\n"
        ),
        "{found}"
    );
}

#[test]
fn search_prints_a_path_when_the_name_would_not_be_found() {
    let project = Project::new("search-names-path");
    let far = project.root.join("far away");
    let session = same_title(&far, "202612010900-weekly", 1, "far");

    // `--storage` is not part of a later plain lookup.
    let found = project.search(&["budget", "--storage", far.to_str().unwrap()]);
    let quoted = format!("Weekly    '{}'\n", session.display());
    assert!(found.contains(&quoted), "{found}");
    assert!(notes_of(&project, session.to_str().unwrap()).contains("far"));

    // Nor is a name that means a different meeting from this folder.
    let near = project.root.join("near");
    let other = same_title(&near, "202612080900-weekly", 2, "near");
    same_title(&project.sessions, "202612080900-weekly", 3, "here");
    let found = project.search(&["near", "--storage", near.to_str().unwrap()]);
    assert_eq!(printed_names(&found), [other.display().to_string()]);
}

#[test]
fn search_takes_the_configured_folder_unless_storage_is_given() {
    let project = Project::new("search-config");
    let configured = project.root.join("configured");
    let flagged = project.root.join("flagged");
    same_title(&configured, "202612010900-weekly", 1, "configured");
    same_title(&flagged, "202612080900-weekly", 2, "flagged");
    fs::create_dir_all(project.root.join("config/recall")).unwrap();
    fs::write(
        project.root.join("config/recall/config.toml"),
        format!("storage_dir = \"{}\"\n", configured.display()),
    )
    .unwrap();

    let found = project.search(&["budget"]);
    assert!(found.contains("Budget talk configured"), "{found}");
    assert_eq!(printed_names(&found), ["weekly"]);

    let storage = flagged.to_str().unwrap();
    for args in [
        ["search", "budget", "--storage", storage],
        ["--storage", storage, "search", "budget"],
    ] {
        let output = project.run(&args);
        let found = String::from_utf8_lossy(&output.stdout).into_owned();
        assert!(found.contains("Budget talk flagged"), "{found}");
        assert!(!found.contains("Budget talk configured"), "{found}");
    }
}

#[test]
fn search_all_says_which_folder_holds_the_meetings_it_did_not_show() {
    let project = Project::new("search-hidden");
    let other = project.root.join("other");
    let third = project.root.join("third");
    let notes = [("meeting.md", "budget\n")];
    for n in 1..=21 {
        meeting(&project.sessions, &format!("old-{n}"), n, "Old", &notes);
    }
    for (folder, name) in [(&other, "newer"), (&third, "newest-a")] {
        meeting(folder, name, 100, "New", &notes);
    }
    meeting(&third, "newest-b", 101, "New", &notes);
    project.list_places(&[&other, &third]);

    let found = project.search(&["budget", "--all"]);
    let hidden = format!(
        "1 more meeting in {}\n1 more meeting in {}\n2 more meetings in {}\n\n\
         24 lines in 24 meetings.",
        project.sessions.display(),
        other.display(),
        third.display()
    );
    assert!(found.contains(&hidden), "{found}");
    assert!(!found.contains("newer"), "{found}");
    // A folder with nothing shown gets no heading over an empty space.
    let heading = format!("Recall sessions in {}", other.display());
    assert!(!found.contains(&heading), "{found}");
}

#[test]
fn search_all_reads_a_folder_listed_under_several_paths_once() {
    let project = Project::new("search-same-folder");
    same_title(&project.sessions, "202612010900-weekly", 1, "once");
    let respelled = project.root.join("sessions/../sessions");
    let link = project.root.join("link");
    std::os::unix::fs::symlink(&project.sessions, &link).unwrap();
    let gone = project.root.join("gone");
    let mut places = vec![respelled.as_path(), &link, &gone];
    // Where the disk ignores case, as on most Macs, this is the folder too.
    let other_case = project.root.join("SESSIONS");
    if other_case.exists() {
        places.push(&other_case);
    }
    project.list_places(&places);

    let found = project.search(&["budget", "--all"]);
    assert_eq!(found.matches("Budget talk once").count(), 1, "{found}");
    assert!(
        found.ends_with(
            "1 line in 1 meeting. Searched 1 meeting in every folder Recall has used\n\
             1 place(s) on the list are missing. Run `recall places`.\n"
        ),
        "{found}"
    );
}
