use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

#[path = "cli_smoke/search.rs"]
mod search;
#[path = "cli_smoke/search_folders.rs"]
mod search_folders;
#[path = "cli_smoke/search_paths.rs"]
mod search_paths;
#[path = "cli_smoke/search_support.rs"]
mod search_support;
#[path = "cli_smoke/search_unhappy.rs"]
mod search_unhappy;

/// Recall with its list of session places pointed at a file that is never
/// made, so a test neither reads nor writes the user's real list.
fn recall() -> Command {
    recall_with_places(&unique_storage("no-places").join("session-places.txt"))
}

fn recall_with_places(list: &std::path::Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_recall"));
    command.env("RECALL_SESSION_PLACES", list);
    command
}

/// A folder that is not under the system temp folder. Recall keeps temp
/// folders off its list, so a test of the list needs one that is not. The
/// build folder serves, unless the checkout itself is under temp: then there
/// is no such folder to use and the test is skipped.
fn unique_place(label: &str) -> Option<PathBuf> {
    let base = PathBuf::from(env!("CARGO_TARGET_TMPDIR"));
    let resolved = fs::canonicalize(&base).unwrap_or_else(|_| base.clone());
    let temp = fs::canonicalize(std::env::temp_dir()).unwrap_or_else(|_| std::env::temp_dir());
    let under_temp = [
        "/tmp",
        "/private/tmp",
        "/var/folders",
        "/private/var/folders",
    ]
    .iter()
    .any(|root| resolved.starts_with(root))
        || resolved.starts_with(&temp);
    if under_temp {
        eprintln!("skipped {label}: the build folder is under the system temp folder");
        return None;
    }
    Some(base.join(format!(
        "recall-place-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    )))
}

fn make_session(storage: &std::path::Path, folder: &str, created_at: u64) {
    let session = storage.join(folder);
    fs::create_dir_all(session.join(".recall")).unwrap();
    fs::write(
        session.join(".recall/metadata.json"),
        format!(
            r#"{{"created_at_unix": {created_at}, "title": "T", "consent": {{"mode": "noted"}}}}"#
        ),
    )
    .unwrap();
}

fn unique_storage(label: &str) -> PathBuf {
    std::env::temp_dir().join(format!(
        "recall-cli-smoke-{label}-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0)
    ))
}

fn output_text(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    format!("{stdout}{stderr}")
}

fn install_fake_claude(bin_dir: &std::path::Path, marker: &std::path::Path) {
    fs::create_dir_all(bin_dir).unwrap();
    let fake = bin_dir.join("claude");
    fs::write(
        &fake,
        format!("#!/bin/sh\necho ran >{}\nexit 0\n", marker.display()),
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = fs::metadata(&fake).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&fake, perms).unwrap();
    }
}

fn path_with_fake_bin(bin_dir: &std::path::Path) -> String {
    format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    )
}

#[test]
fn chat_without_a_tty_exits_2() {
    let storage = unique_storage("chat-no-tty");
    fs::create_dir_all(&storage).unwrap();
    make_session(&storage, "20260526-chat-session", 100);
    let session = storage.join("20260526-chat-session");
    let bin_dir = storage.join("fake-bin");
    let marker = storage.join("fake-claude-ran");
    install_fake_claude(&bin_dir, &marker);
    let output = recall()
        .env("PATH", path_with_fake_bin(&bin_dir))
        .args([
            "chat",
            "latest",
            "--agent",
            "claude",
            "--storage",
            storage.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run recall chat latest");
    assert_eq!(
        output.status.code(),
        Some(2),
        "piped chat must exit 2 without spawning: {}",
        output_text(&output)
    );
    let text = output_text(&output);
    assert!(
        !text.contains("Unknown command"),
        "chat subcommand must be recognized: {text}"
    );
    assert!(
        text.contains(
            "recall chat needs a live terminal (TTY). Run it from an interactive shell, not a pipe."
        ),
        "error must be the exact TTY sentence: {text}"
    );
    assert!(
        session.join(".recall/chat/CONTEXT.md").is_file(),
        "TTY gate runs after write_chat_context, so CONTEXT.md must exist"
    );
    assert!(
        !marker.exists(),
        "piped chat must not spawn the agent binary"
    );
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn chat_missing_binary_reports_agent_name() {
    let storage = unique_storage("chat-missing-bin");
    fs::create_dir_all(&storage).unwrap();
    make_session(&storage, "20260526-chat-missing", 100);
    let session = storage.join("20260526-chat-missing");
    // Empty PATH so the selected agent binary cannot be found.
    let output = recall()
        .env("PATH", "")
        .args([
            "chat",
            "latest",
            "--agent",
            "claude",
            "--storage",
            storage.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run recall chat with missing binary");
    assert_eq!(
        output.status.code(),
        Some(1),
        "missing binary must exit 1: {}",
        output_text(&output)
    );
    let text = output_text(&output);
    assert!(
        !text.contains("Unknown command"),
        "chat subcommand must be recognized: {text}"
    );
    assert!(
        text.contains("Missing `claude` on PATH") || text.contains("Missing 'claude' on PATH"),
        "missing-binary error must name the agent command: {text}"
    );
    assert!(
        text.contains("recall agents doctor"),
        "error should point at recall agents doctor: {text}"
    );
    assert!(
        !session.join(".recall/chat").exists(),
        "missing binary must refuse before writing .recall/chat/"
    );
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn chat_live_capture_lock_exits_2_without_writing_context() {
    let storage = unique_storage("chat-live-lock");
    fs::create_dir_all(&storage).unwrap();
    make_session(&storage, "20260526-chat-locked", 100);
    let session = storage.join("20260526-chat-locked");
    // Live lock held by this test process (same path/format as acquire_capture_lock).
    let state_dir = session.join(".recall/state");
    fs::create_dir_all(&state_dir).unwrap();
    fs::write(
        state_dir.join("capture.lock"),
        format!("{}\n{}\n", std::process::id(), 1),
    )
    .unwrap();
    let bin_dir = storage.join("fake-bin");
    let marker = storage.join("fake-claude-ran");
    install_fake_claude(&bin_dir, &marker);
    let output = recall()
        .env("PATH", path_with_fake_bin(&bin_dir))
        .args([
            "chat",
            "latest",
            "--agent",
            "claude",
            "--storage",
            storage.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run recall chat with live lock");
    assert_eq!(
        output.status.code(),
        Some(2),
        "live capture.lock must exit 2 before spawn: {}",
        output_text(&output)
    );
    let text = output_text(&output);
    assert!(
        text.contains("already recording"),
        "error must use the live lock message: {text}"
    );
    assert!(
        !session.join(".recall/chat").exists(),
        "live lock must refuse before writing .recall/chat/"
    );
    assert!(
        !marker.exists(),
        "live lock must not spawn the agent binary"
    );
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn chat_non_session_dir_exits_without_writing_context() {
    let storage = unique_storage("chat-non-session");
    fs::create_dir_all(&storage).unwrap();
    let not_a_session = storage.join("just-a-folder");
    fs::create_dir_all(&not_a_session).unwrap();
    let bin_dir = storage.join("fake-bin");
    let marker = storage.join("fake-claude-ran");
    install_fake_claude(&bin_dir, &marker);
    let output = recall()
        .env("PATH", path_with_fake_bin(&bin_dir))
        .args([
            "chat",
            not_a_session.to_str().unwrap(),
            "--agent",
            "claude",
            "--storage",
            storage.to_str().unwrap(),
        ])
        .output()
        .expect("failed to run recall chat on non-session dir");
    assert_eq!(
        output.status.code(),
        Some(2),
        "non-session dir must exit 2: {}",
        output_text(&output)
    );
    let text = output_text(&output);
    assert!(
        text.contains("is not a Recall session folder"),
        "error must refuse non-session directories: {text}"
    );
    assert!(
        !not_a_session.join(".recall/chat").exists(),
        "non-session dir must not create .recall/chat/"
    );
    assert!(
        !marker.exists(),
        "non-session dir must not spawn the agent binary"
    );
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn help_mentions_resume() {
    let output = recall()
        .arg("--help")
        .output()
        .expect("failed to run recall --help");
    assert!(output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(text.contains("recall --resume"));
    assert!(text.contains("--generation"));
}

#[test]
fn resume_latest_in_empty_storage_errors_without_opening_the_tui() {
    let storage = unique_storage("empty");
    fs::create_dir_all(&storage).unwrap();
    let output = recall()
        .arg("--storage")
        .arg(&storage)
        .arg("--resume")
        .arg("latest")
        .output()
        .expect("failed to run recall --resume latest");
    assert!(!output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(
        text.contains("Recall could not resume"),
        "unexpected output: {text}"
    );
    assert!(
        text.contains("No Recall sessions found"),
        "unexpected output: {text}"
    );
    let created = fs::read_dir(&storage)
        .unwrap()
        .filter_map(Result::ok)
        .count();
    assert_eq!(created, 0, "resume must not create a new session folder");
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn resume_missing_session_id_errors_clearly() {
    let storage = unique_storage("missing-id");
    fs::create_dir_all(&storage).unwrap();
    let output = recall()
        .arg("--storage")
        .arg(&storage)
        .arg("--resume")
        .arg("2026-05-26_1921-et-does-not-exist")
        .output()
        .expect("failed to run recall --resume missing");
    assert!(!output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(
        text.contains("No Recall session matching"),
        "unexpected output: {text}"
    );
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn resume_finds_a_session_by_part_of_its_name_and_reports_ambiguity() {
    let storage = unique_storage("partial-name");
    let folders = [
        "797394737678-2026-05-26_1921-et-design-sync",
        "797394737600-2026-05-26_2039-et-design-review",
    ];
    for folder in folders {
        let session = storage.join(folder);
        fs::create_dir_all(session.join(".recall/state")).unwrap();
        fs::write(
            session.join(".recall/metadata.json"),
            r#"{"created_at_unix": 1, "title": "Design", "consent": {"mode": "noted"}}"#,
        )
        .unwrap();
        // An unfinished take makes resume stop before the TUI, after the lookup.
        fs::write(
            session.join(".recall/state/capture.json"),
            r#"{"take_count": 1, "completed_take": 0, "elapsed_ms": 1000}"#,
        )
        .unwrap();
    }
    let resume = |target: &str| {
        let output = recall()
            .arg("--storage")
            .arg(&storage)
            .arg("--resume")
            .arg(target)
            .output()
            .expect("failed to run recall --resume by partial name");
        assert!(!output.status.success(), "{}", output_text(&output));
        output_text(&output)
    };

    for target in ["2026-05-26_1921-et-design-sync", "design-sync", "review"] {
        let text = resume(target);
        assert!(text.contains("unfinished take"), "{target}: {text}");
    }
    let text = resume("design");
    assert!(text.contains("matches 2 Recall sessions"), "{text}");
    assert!(text.contains("2026-05-26_1921-et-design-sync"), "{text}");
    assert!(text.contains("2026-05-26_2039-et-design-review"), "{text}");
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn export_finds_a_session_by_part_of_its_name() {
    let storage = unique_storage("export-by-name");
    let folder = "797394737678-2026-05-26_1921-et-design-sync";
    let session = storage.join(folder);
    fs::create_dir_all(session.join(".recall")).unwrap();
    fs::write(
        session.join(".recall/metadata.json"),
        r#"{"created_at_unix": 1, "title": "Design"}"#,
    )
    .unwrap();
    let export = |target: &str| {
        let output = recall()
            .args(["export", target, "--storage"])
            .arg(&storage)
            .output()
            .expect("failed to run recall export by name");
        assert!(!output.status.success(), "{}", output_text(&output));
        output_text(&output)
    };

    // No meeting document yet, so export stops after the lookup and names the folder it found.
    for target in ["2026-05-26_1921-et-design-sync", "design-sync"] {
        let text = export(target);
        assert!(
            text.contains("Missing meeting document"),
            "{target}: {text}"
        );
        assert!(text.contains(folder), "{target}: {text}");
    }
    let text = export("standup");
    assert!(text.contains("No Recall session matching"), "{text}");
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn resume_refuses_an_unfinished_take_from_the_cli() {
    let storage = unique_storage("unfinished");
    let session = storage.join("2026-05-26_1921-et-unfinished");
    fs::create_dir_all(session.join(".recall/state")).unwrap();
    fs::write(
        session.join(".recall/metadata.json"),
        r#"{"created_at_unix": 1, "title": "Unfinished", "consent": {"mode": "noted"}}"#,
    )
    .unwrap();
    fs::write(
        session.join(".recall/state/capture.json"),
        r#"{"take_count": 1, "completed_take": 0, "elapsed_ms": 1000}"#,
    )
    .unwrap();

    let output = recall()
        .arg("--storage")
        .arg(&storage)
        .arg("--resume")
        .arg("2026-05-26_1921-et-unfinished")
        .output()
        .expect("failed to run recall --resume unfinished");
    assert!(!output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(
        text.contains("unfinished take"),
        "unexpected output: {text}"
    );
    assert!(
        session.exists(),
        "refusing resume must not delete the session"
    );
    let _ = fs::remove_dir_all(storage);
}

#[test]
fn resume_subcommand_list_explains_how_to_pick() {
    let output = recall()
        .args(["resume", "--list"])
        .output()
        .expect("failed to run recall resume --list");
    assert_eq!(output.status.code(), Some(2), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(text.contains("recall list"), "unexpected output: {text}");
    assert!(
        text.contains("recall --resume"),
        "unexpected output: {text}"
    );
}

#[test]
fn transcribe_rejects_generation_zero() {
    let output = recall()
        .args(["transcribe", "latest", "--generation", "0"])
        .output()
        .expect("failed to run recall transcribe --generation 0");
    assert_eq!(output.status.code(), Some(2), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(
        text.contains("--generation must be greater than zero"),
        "unexpected output: {text}"
    );
}

#[test]
fn a_new_session_puts_its_folder_on_the_list_once() {
    let Some(root) = unique_place("start") else {
        return;
    };
    let storage = root.join("sessions");
    let list = root.join("config/session-places.txt");
    for title in ["First", "Second"] {
        let output = recall_with_places(&list)
            .args(["start", "--title", title, "--storage"])
            .arg(&storage)
            .output()
            .expect("failed to run recall start");
        assert!(output.status.success(), "{}", output_text(&output));
    }
    let listed = fs::read_to_string(&list).unwrap();
    let place = fs::canonicalize(&storage).unwrap();
    assert_eq!(listed, format!("{}\n", place.display()));

    // A temp folder stays off the list.
    let temp = unique_storage("start-temp");
    let output = recall_with_places(&list)
        .args(["start", "--title", "Smoke", "--storage"])
        .arg(&temp)
        .output()
        .expect("failed to run recall start");
    assert!(output.status.success(), "{}", output_text(&output));
    assert_eq!(fs::read_to_string(&list).unwrap(), listed);

    let _ = fs::remove_dir_all(root);
    let _ = fs::remove_dir_all(temp);
}

#[test]
fn a_list_that_cannot_be_written_warns_once_and_the_session_still_starts() {
    let Some(root) = unique_place("unwritable") else {
        return;
    };
    let storage = root.join("sessions");
    fs::create_dir_all(&root).unwrap();
    // A file where the list's folder should be.
    fs::write(root.join("config"), "not a folder").unwrap();
    let output = recall_with_places(&root.join("config/session-places.txt"))
        .args(["start", "--title", "Still works", "--storage"])
        .arg(&storage)
        .output()
        .expect("failed to run recall start");
    assert!(output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    assert!(text.contains("Recall session initialized"), "{text}");
    assert_eq!(
        text.matches("could not update its list of session places")
            .count(),
        1,
        "{text}"
    );
    let _ = fs::remove_dir_all(root);
}

#[test]
fn list_all_and_places_cover_every_folder_on_the_list() {
    let Some(root) = unique_place("all") else {
        return;
    };
    let here = root.join("here/sessions");
    let work = root.join("work/sessions");
    let gone = root.join("gone/sessions");
    let list = root.join("session-places.txt");
    make_session(&here, "2026-06-01_0900-et-standup", 300);
    make_session(&work, "2026-06-02_0900-et-budget", 200);
    make_session(&work, "2026-06-03_0900-et-budget-review", 400);
    fs::create_dir_all(root.join("empty")).unwrap();
    let here = fs::canonicalize(&here).unwrap();
    let work = fs::canonicalize(&work).unwrap();
    fs::write(&list, format!("{}\n{}\n", work.display(), gone.display())).unwrap();

    // Plain list: this folder only. It also puts this folder on the list.
    let output = recall_with_places(&list)
        .args(["list", "--storage"])
        .arg(&here)
        .output()
        .expect("failed to run recall list");
    let text = output_text(&output);
    assert!(
        text.contains("standup") && !text.contains("budget"),
        "{text}"
    );
    assert!(fs::read_to_string(&list)
        .unwrap()
        .contains(&here.display().to_string()));

    // --all: this folder first, then the others, newest first in each.
    let output = recall_with_places(&list)
        .args(["list", "--all", "--storage"])
        .arg(&here)
        .output()
        .expect("failed to run recall list --all");
    assert!(output.status.success(), "{}", output_text(&output));
    let text = output_text(&output);
    let at = |needle: &str| {
        text.find(needle)
            .unwrap_or_else(|| panic!("no {needle} in {text}"))
    };
    assert!(at("standup") < at("budget-review"), "{text}");
    assert!(at("budget-review") < at("et-budget\n"), "{text}");
    assert!(
        text.contains("1 place(s) on the list are missing"),
        "{text}"
    );

    // From a folder with no sessions, --all still shows the rest.
    let output = recall_with_places(&list)
        .args(["list", "--all", "--storage"])
        .arg(root.join("empty/sessions"))
        .output()
        .expect("failed to run recall list --all");
    let text = output_text(&output);
    assert!(
        text.contains("standup") && text.contains("budget"),
        "{text}"
    );

    let output = recall_with_places(&list)
        .arg("places")
        .output()
        .expect("failed to run recall places");
    let text = output_text(&output);
    assert!(
        text.contains(&format!("2 sessions  {}", work.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("1 session  {}", here.display())),
        "{text}"
    );
    assert!(
        text.contains(&format!("missing  {}", gone.display())),
        "{text}"
    );

    // Forget drops the line and deletes nothing.
    let output = recall_with_places(&list)
        .args(["places", "forget"])
        .arg(&work)
        .output()
        .expect("failed to run recall places forget");
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(output_text(&output).contains("No session was deleted"));
    assert!(work.join("2026-06-02_0900-et-budget").is_dir());
    assert!(!fs::read_to_string(&list)
        .unwrap()
        .contains(&work.display().to_string()));
    let output = recall_with_places(&list)
        .args(["places", "forget"])
        .arg(&work)
        .output()
        .expect("failed to run recall places forget");
    assert_eq!(output.status.code(), Some(1), "{}", output_text(&output));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn export_finds_a_name_in_another_place_and_says_where() {
    let Some(root) = unique_place("elsewhere") else {
        return;
    };
    let here = root.join("here/sessions");
    let work = root.join("work/sessions");
    let list = root.join("session-places.txt");
    make_session(&here, "2026-06-01_0900-et-standup", 300);
    make_session(&work, "2026-06-02_0900-et-budget", 200);
    let work = fs::canonicalize(&work).unwrap();
    let session = work.join("2026-06-02_0900-et-budget");
    fs::write(session.join("meeting.md"), "# Budget\n").unwrap();
    fs::write(session.join("transcript.md"), "# Transcript\n\nhello\n").unwrap();
    fs::write(&list, format!("{}\n", work.display())).unwrap();

    let export = |list: &std::path::Path| {
        recall_with_places(list)
            .args(["export", "budget", "--storage"])
            .arg(&here)
            .output()
            .expect("failed to run recall export")
    };
    let output = export(&list);
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(
        output_text(&output).contains(&format!("Found in {}", work.display())),
        "{}",
        output_text(&output)
    );
    assert!(work
        .join("2026-06-02_0900-et-budget/meeting-export.md")
        .exists());

    // Without the list the name is not found: the lookup stays in this folder.
    let output = export(&root.join("no-list.txt"));
    assert!(!output.status.success());
    assert!(output_text(&output).contains("No Recall session matching 'budget'"));

    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_dry_run_writes_a_prompt_that_holds_the_notes() {
    let storage = unique_storage("notes-prompt");
    let folder = "2026-06-01_0900-et-standup";
    make_session(&storage, folder, 300);
    let session = storage.join(folder);
    fs::write(
        session.join("transcript.md"),
        "# Standup\n\n- [00:01.000 - 00:03.000] **mic:** We should send the deck this week.\n",
    )
    .unwrap();
    let dry_run = || {
        let output = recall()
            .args([
                "analyze",
                "standup",
                "--agent",
                "grok",
                "--dry-run",
                "--storage",
            ])
            .arg(&storage)
            .output()
            .expect("failed to run recall analyze --dry-run");
        assert!(output.status.success(), "{}", output_text(&output));
        fs::read_to_string(session.join(".recall/analysis/prompt.md")).unwrap()
    };

    let without = dry_run();
    assert!(without.contains("send the deck this week"));
    assert!(!without.contains("--- notes and markers ---"), "{without}");

    fs::write(
        session.join(".recall/notes.md"),
        "# Notes: Standup\n\n- `00:02` Priya sends it by Thursday\n",
    )
    .unwrap();
    let with = dry_run();
    assert!(with.contains("--- notes and markers ---"), "{with}");
    assert!(
        with.contains("- `00:02` Priya sends it by Thursday"),
        "{with}"
    );
    assert!(
        with.contains("Do not mention the notes in the summary"),
        "{with}"
    );

    let _ = fs::remove_dir_all(storage);
}

/// What a stand-in agent was started with by `recall analyze`.
struct StandInRun {
    args: Vec<String>,
    opencode_config: String,
    server_query: String,
    /// The folder that `server_query` was asked in.
    server_query_folder: String,
}

/// Runs `recall analyze` with a stand-in for `agent`, set up through
/// `[analysis.<agent>]` with one user flag, one user variable, and `extra`.
/// The stand-in also answers OpenCode's `debug config` with `$SAVED_SETTINGS`
/// and Codex's `mcp list` with `$SAVED_SERVERS`, and Pi's `--version` with
/// `$PI_VERSION`. `$TOO_OLD` makes it refuse a flag.
/// A failed analysis returns its output, once it is known the agent never ran.
#[cfg(unix)]
fn analyze_with_stand_in(agent: &str, extra: &str) -> Result<StandInRun, String> {
    use std::os::unix::fs::PermissionsExt;

    let root = unique_storage(&format!("tools-off-{agent}"));
    let storage = root.join("sessions");
    let folder = "2026-06-01_0900-et-standup";
    make_session(&storage, folder, 300);
    let session = storage.join(folder);
    fs::write(
        session.join("transcript.md"),
        "# Standup\n\n- [00:01.000 - 00:03.000] **mic:** We should send the deck this week.\n",
    )
    .unwrap();

    let stand_in = root.join("stand-in-agent");
    fs::write(
        &stand_in,
        r#"#!/bin/sh
if [ "$*" = --version ]; then echo "${PI_VERSION-0.68.0}" >&2; exit; fi
if [ "$1" = debug ]; then printf '%s' "$SAVED_SETTINGS"; exit; fi
case "$*" in *"mcp list --json") printf '%s' "${SAVED_SERVERS-[]}"; printf '%s\n' "$@" >"$RECORD_DIR/query"; pwd -P >"$RECORD_DIR/query-folder"; exit;; esac
if [ -n "$TOO_OLD" ]; then echo "error: unexpected argument '--deny' found" >&2; exit 2; fi
printf '%s\0' "$@" >"$RECORD_DIR/args"
printf '%s' "$OPENCODE_CONFIG_CONTENT" >"$RECORD_DIR/opencode-config"
echo '{"summary":"Done","decisions":[],"action_items":[],"questions":[],"followups":[]}'
"#,
    )
    .unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();

    fs::create_dir_all(root.join("recall")).unwrap();
    fs::write(
        root.join("recall/config.toml"),
        format!(
            "[analysis.{agent}]\ncommand = \"{}\"\narg = \"--model\"\narg = \"user-model\"\nenv.RECORD_DIR = \"{}\"\n{extra}",
            stand_in.display(),
            root.display(),
        ),
    )
    .unwrap();

    let output = recall()
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env_remove("OPENCODE_CONFIG_CONTENT")
        .arg("analyze")
        .arg(&session)
        .args(["--agent", agent])
        .output()
        .expect("failed to run recall analyze");
    if !output.status.success() {
        assert!(!root.join("args").exists(), "the agent ran");
        let _ = fs::remove_dir_all(root);
        return Err(output_text(&output));
    }
    assert!(session.join("meeting.md").is_file());

    let args = fs::read_to_string(root.join("args")).unwrap();
    let run = StandInRun {
        args: args.split_terminator('\0').map(str::to_string).collect(),
        opencode_config: fs::read_to_string(root.join("opencode-config")).unwrap(),
        server_query: fs::read_to_string(root.join("query")).unwrap_or_default(),
        server_query_folder: fs::read_to_string(root.join("query-folder")).unwrap_or_default(),
    };
    assert!(run.args.iter().any(|arg| arg == "user-model"), "{agent}");
    let _ = fs::remove_dir_all(root);
    Ok(run)
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_cline() {
    let run = analyze_with_stand_in("cline", "").unwrap();
    assert!(
        run.args
            .windows(2)
            .any(|pair| pair == ["--auto-approve", "false"]),
        "{:?}",
        &run.args[..run.args.len() - 1]
    );
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_pi() {
    let run = analyze_with_stand_in("pi", "").unwrap();
    assert!(
        run.args.iter().any(|arg| arg == "--no-tools"),
        "{:?}",
        &run.args[..run.args.len() - 1]
    );
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_opencode() {
    let user = r#"env.OPENCODE_CONFIG_CONTENT = "{"model":"user/model"}"
env.SAVED_SETTINGS = "{"agent":{"mine":{"model":"saved/model"}}}"
"#;
    let run = analyze_with_stand_in("opencode", user).unwrap();
    let config: serde_json::Value = serde_json::from_str(&run.opencode_config).unwrap();
    let deny = serde_json::json!({ "***": "deny" });
    assert_eq!(config["permission"], deny, "{config}");
    assert_eq!(config["agent"]["build"]["permission"], deny, "{config}");
    assert_eq!(config["agent"]["mine"]["permission"], deny, "{config}");
    assert_eq!(config["model"], "user/model", "{config}");
    // Picking an agent could move the transcript to that agent's model.
    assert!(config.get("default_agent").is_none(), "{config}");
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_opencode_stops_without_the_saved_settings() {
    let unreadable = "env.SAVED_SETTINGS = \"warning: not settings\"\n";
    let error = match analyze_with_stand_in("opencode", unreadable) {
        Ok(_) => panic!("analysis ran without the saved settings"),
        Err(error) => error,
    };
    assert!(error.contains("transcript was not sent"), "{error}");
}

#[cfg(unix)]
fn has_pair(args: &[String], flag: &str, value: &str) -> bool {
    args.windows(2).any(|pair| pair == [flag, value])
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_grok() {
    let run = analyze_with_stand_in("grok", "").unwrap();
    assert!(has_pair(&run.args, "--deny", "*"));
    // Without it Grok cuts the middle out of a long meeting.
    assert!(run.args.iter().any(|arg| arg == "--verbatim"));
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_claude() {
    let run = analyze_with_stand_in("claude", "").unwrap();
    // Without it Claude adds each file that the meeting names after an `@`.
    assert!(run.args.iter().any(|arg| arg == "--bare"));
    assert!(has_pair(&run.args, "--tools", ""));
    assert!(has_pair(&run.args, "--disallowedTools", "*"));
    assert!(run.args.iter().any(|arg| arg == "--strict-mcp-config"));
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_codex() {
    let user = r#"arg = "--profile"
arg = "work"
env.SAVED_SERVERS = "[{"name":"files"},{"name":"web-1"}]"
"#;
    let run = analyze_with_stand_in("codex", user).unwrap();
    for feature in [
        "shell_tool",
        "unified_exec",
        "view_image",
        "goals",
        "multi_agent_v2",
    ] {
        assert!(has_pair(&run.args, "--disable", feature), "{feature}");
    }
    for setting in [
        "sandbox_mode=\"read-only\"",
        "web_search=\"disabled\"",
        "mcp_servers.files.enabled=false",
        "mcp_servers.web-1.enabled=false",
    ] {
        assert!(has_pair(&run.args, "-c", setting), "{setting}");
    }
    assert!(run.args.last().unwrap().contains("send the deck"));
    // A profile can add servers, so the question has to name it too.
    assert!(
        run.server_query.contains("--profile\nwork\n"),
        "{}",
        run.server_query
    );
}

#[cfg(unix)]
#[test]
fn analyze_tools_off_stops_when_it_cannot_be_sure() {
    for (agent, extra, words) in [
        (
            "codex",
            "env.SAVED_SERVERS = \"not a list\"\n",
            "transcript was not sent",
        ),
        (
            "codex",
            "env.SAVED_SERVERS = \"[{\"name\":\"a.b\"}]\"\n",
            "transcript was not sent",
        ),
        (
            "pi",
            "env.PI_VERSION = \"0.67.9\"\n",
            "needs 0.68.0 or newer",
        ),
        (
            "pi",
            "env.PI_VERSION = \"unknown\"\n",
            "transcript was not sent",
        ),
        ("grok", "env.TOO_OLD = \"1\"\n", "Update it"),
        ("claude", "arg = \"--\"\n", "only `--`"),
    ] {
        match analyze_with_stand_in(agent, extra) {
            Ok(_) => panic!("{agent} ran with {extra}"),
            Err(error) => assert!(error.contains(words), "{agent}: {error}"),
        }
    }
}

/// A profile can add MCP servers, so each way to write it has to reach the
/// question for their names.
#[cfg(unix)]
#[test]
fn analyze_tools_off_codex_passes_on_a_profile_written_as_one_word() {
    for word in ["-pwork", "-p=work", "-cprofile=work"] {
        let run = analyze_with_stand_in("codex", &format!("arg = \"{word}\"\n")).unwrap();
        assert!(
            run.server_query.lines().any(|arg| arg == word),
            "{word}: {}",
            run.server_query
        );
    }
}

/// Codex lists the servers of a folder only when it is asked inside it.
#[cfg(unix)]
#[test]
fn analyze_tools_off_codex_asks_in_the_folder_it_will_use() {
    let root = unique_storage("codex-folder");
    fs::create_dir_all(&root).unwrap();
    let folder = root.canonicalize().unwrap();
    let folder = folder.to_str().unwrap();
    // `cargo test` runs in the folder of the package.
    let package = Path::new(env!("CARGO_MANIFEST_DIR"))
        .canonicalize()
        .unwrap();
    let relative = package.join("docs");
    let relative = relative.to_str().unwrap();
    for (words, expected) in [
        (vec!["-C", folder], folder),
        (vec!["--cd", folder], folder),
        (vec![&format!("-C{folder}")], folder),
        (vec![&format!("-C={folder}")], folder),
        (vec![&format!("--cd={folder}")], folder),
        (vec!["-C", "docs"], relative),
        (vec!["--cd=docs"], relative),
        (vec!["--cd=docs", "-C", folder], folder),
        (vec!["-C", folder, "-Cdocs"], relative),
        (vec![], package.to_str().unwrap()),
    ] {
        let lines: String = words
            .iter()
            .map(|word| format!("arg = \"{word}\"\n"))
            .collect();
        let run = analyze_with_stand_in("codex", &lines).unwrap();
        assert_eq!(run.server_query_folder.trim_end(), expected, "{words:?}");
        for word in &words {
            assert!(run.args.iter().any(|arg| arg == word), "{words:?}");
        }
    }
    for word in [format!("-C{folder}/missing"), "--cd=missing".to_string()] {
        let Err(error) = analyze_with_stand_in("codex", &format!("arg = \"{word}\"\n")) else {
            panic!("{word}: analysis ran");
        };
        assert!(
            error.contains("does not exist. The transcript was not sent."),
            "{word}: {error}"
        );
    }
    let _ = fs::remove_dir_all(root);
}

/// Runs `recall analyze` over good notes with an agent that prints `output`.
/// Returns the notes after it, and whether the command succeeded.
#[cfg(unix)]
fn notes_after(agent: &str, output: &str) -> (String, bool) {
    let transcript = "# T\n\n- [00:01.000 - 00:03.000] **mic:** Hello.\n";
    let run = analyze_over_good_notes(agent, transcript, output);
    if !run.ok {
        let (_, raw) = run
            .said
            .split_once("What the agent printed is in ")
            .unwrap();
        assert!(raw.contains(".recall"), "{raw}");
        assert_eq!(run.raw_output.as_deref(), Some(output));
    }
    (run.notes, run.ok)
}

#[cfg(unix)]
struct OverGoodNotes {
    notes: String,
    ok: bool,
    said: String,
    /// What the agent was started with, one argument after the other. `None`
    /// when it was never started.
    given: Option<String>,
    raw_output: Option<String>,
}

#[cfg(unix)]
fn analyze_over_good_notes(agent: &str, transcript: &str, output: &str) -> OverGoodNotes {
    use std::os::unix::fs::PermissionsExt;

    let root = unique_storage(&format!("notes-after-{agent}"));
    make_session(&root, "session", 300);
    let session = root.join("session");
    fs::write(session.join("transcript.md"), transcript).unwrap();
    fs::write(session.join("meeting.md"), "good notes").unwrap();
    fs::write(root.join("output"), output).unwrap();
    let stand_in = root.join("stand-in-agent");
    fs::write(
        &stand_in,
        format!(
            "#!/bin/sh\ncase \"$*\" in --version) echo 0.68.0;; debug*) echo '{{}}';; *'mcp list --json') echo '[]';; *) printf '%s\\n' \"$@\" >'{}'; cat '{}';; esac\n",
            root.join("given").display(),
            root.join("output").display()
        ),
    )
    .unwrap();
    fs::set_permissions(&stand_in, fs::Permissions::from_mode(0o755)).unwrap();
    fs::create_dir_all(root.join("recall")).unwrap();
    fs::write(
        root.join("recall/config.toml"),
        format!("[analysis.{agent}]\ncommand = \"{}\"\n", stand_in.display()),
    )
    .unwrap();
    let run = recall()
        .env("HOME", &root)
        .env("XDG_CONFIG_HOME", &root)
        .env_remove("OPENCODE_CONFIG_CONTENT")
        .arg("analyze")
        .arg(&session)
        .args(["--agent", agent])
        .output()
        .expect("failed to run recall analyze");
    let said = output_text(&run);
    let raw = said.split_once("What the agent printed is in ");
    let result = OverGoodNotes {
        notes: fs::read_to_string(session.join("meeting.md")).unwrap(),
        ok: run.status.success(),
        given: fs::read_to_string(root.join("given")).ok(),
        raw_output: raw.and_then(|(_, path)| fs::read_to_string(path.trim()).ok()),
        said,
    };
    let _ = fs::remove_dir_all(root);
    result
}

/// Codex adds the file of a saved skill when the text holds `$` and its name.
#[cfg(unix)]
#[test]
fn a_transcript_cannot_name_a_codex_skill() {
    let transcript = "# T\n\n- [00:01.000 - 00:03.000] **mic:** Ask $deploy for $500.\n";
    let answer = "{\"summary\":\"S\",\"decisions\":[{\"decision\":\"Ask $\u{2060}deploy\",\"evidence\":\"Ask $\u{2060}deploy for $\u{2060}500.\",\"timestamp\":\"00:01.000\"}]}";
    let run = analyze_over_good_notes("codex", transcript, &printed_by("codex", &[answer]));
    assert!(run.ok, "{}", run.said);
    let given = run.given.unwrap();
    assert!(!given.contains("$deploy"), "{given}");
    assert!(given.contains("$\u{2060}deploy"), "{given}");
    assert!(run.notes.contains("Ask $deploy"), "{}", run.notes);
    assert!(!run.notes.contains('\u{2060}'), "{}", run.notes);
}

#[cfg(unix)]
#[test]
fn a_long_meeting_arrives_whole_or_nothing_is_sent() {
    let meeting = |lines: usize| {
        (0..lines)
            .map(|line| format!("- [00:01.000 - 00:03.000] **mic:** Line {line:05} of a long meeting that goes on and on for hours.\n"))
            .collect::<String>()
    };
    let (long, too_long) = (meeting(3_500), meeting(13_000));
    assert!(long.len() > 300_000 && too_long.len() > 1_100_000);
    let answer = r#"{"summary":"New"}"#;
    for agent in ["grok", "cline", "codex", "claude", "opencode", "pi"] {
        let output = printed_by(agent, &[answer]);
        let run = analyze_over_good_notes(agent, &long, &output);
        assert!(run.ok && run.notes.contains("New"), "{agent}: {}", run.said);
        assert!(run.given.unwrap().contains(long.trim_end()), "{agent}");

        let run = analyze_over_good_notes(agent, &too_long, &output);
        assert!(!run.ok && run.notes == "good notes", "{agent}");
        assert!(run.given.is_none(), "{agent} was started");
        assert!(
            run.said.contains("This meeting is too long") && run.said.contains("Nothing was sent"),
            "{agent}: {}",
            run.said
        );
    }
}

/// What `agent` prints when its messages are `texts`, after the prompt again.
#[cfg(unix)]
fn printed_by(agent: &str, texts: &[&str]) -> String {
    use serde_json::json;

    let prompt = r#"Use this schema: {"summary": "Concise meeting summary.", "title": "Concise"}"#;
    let events: Vec<serde_json::Value> = match agent {
        "grok" | "claude" => return json!({ "result": texts.join("\n") }).to_string(),
        "cline" => std::iter::once(json!({"type": "say", "say": "task", "text": prompt}))
            .chain(
                texts
                    .iter()
                    .map(|text| json!({"type": "say", "say": "text", "text": text})),
            )
            .collect(),
        "codex" => texts
            .iter()
            .map(|text| json!({"type": "item.completed", "item": {"type": "agent_message", "text": text}}))
            .collect(),
        "opencode" => texts
            .iter()
            .map(|text| json!({"type": "text", "part": {"type": "text", "text": text}}))
            .collect(),
        "pi" => std::iter::once(("user", prompt))
            .chain(texts.iter().map(|text| ("assistant", *text)))
            .map(|(role, text)| {
                json!({"type": "message_end", "message": {"role": role, "content": [{"type": "text", "text": text}]}})
            })
            .collect(),
        _ => panic!("{agent}"),
    };
    events
        .iter()
        .map(|event| format!("{event}\n"))
        .collect::<String>()
}

#[cfg(unix)]
#[test]
fn a_refusal_never_replaces_good_notes() {
    let answer = r#"{"summary":"Draft","title":"T"}"#;
    let refusal = "I could not finish.";
    let title_only = r#"{"title":"X"}"#;
    for agent in ["grok", "cline", "codex", "claude", "opencode", "pi"] {
        let (notes, ok) = notes_after(agent, &printed_by(agent, &[answer]));
        assert!(ok && notes.contains("Draft"), "{agent}: {notes}");
        for texts in [&[refusal][..], &[title_only]] {
            let (notes, ok) = notes_after(agent, &printed_by(agent, texts));
            assert!(!ok && notes == "good notes", "{agent} {texts:?}: {notes}");
        }
    }
    // These agents print each message, so the last one decides.
    for agent in ["codex", "opencode", "pi"] {
        for last in [refusal, title_only] {
            let (notes, ok) = notes_after(agent, &printed_by(agent, &[answer, last]));
            assert!(!ok && notes == "good notes", "{agent} {last}: {notes}");
        }
    }
    let thought = serde_json::json!({"type": "item.completed", "item": {"type": "reasoning", "text": answer}});
    let output = format!("{thought}\n{}", printed_by("codex", &[refusal]));
    let (notes, ok) = notes_after("codex", &output);
    assert!(!ok && notes == "good notes", "{notes}");
}

#[cfg(unix)]
#[test]
fn an_answer_needs_a_summary_a_tldr_or_one_item() {
    let answers = [
        r#"{"title":"Short","summary":"KEEP"}"#,
        r#"{"title":"Short","summary":"","decisions":[{"decision":"KEEP"}]}"#,
        r#"{"title":"Short","summary":null,"action_items":[{"task":"KEEP"}]}"#,
        r#"{"actionItems":[{"task":""},{"task":"KEEP"}]}"#,
        r#"{"summary":"","tldr":"KEEP"}"#,
        r#"{"insights":[{"insight":"KEEP"}]}"#,
        r#"{"questions":[{"question":"KEEP"}]}"#,
        r#"{"followups":[{"item":"KEEP"}]}"#,
    ];
    let not_answers = [
        r#"{"title":"Short"}"#,
        r#"{"title":"Short","summary":" ","tldr":"","decisions":[],"action_items":[],"insights":[],"questions":[],"followups":[]}"#,
        r#"{"title":"Short","summary":"Concise meeting summary.","tldr":"X","decisions":[{"decision":"X"}]}"#,
        r#"{"title":"Short","summary":"\n","tldr":" \n","decisions":[{"decision":"","evidence":"","timestamp":""}],"action_items":[{"task":" "}],"insights":[{"insight":"\n"}],"questions":[{"question":" \n "}],"followups":[{"item":""}]}"#,
        r#"{"actionItems":[{"task":" ","owner":"Name"}]}"#,
    ];
    for agent in ["grok", "cline", "codex", "claude", "opencode", "pi"] {
        for answer in answers {
            let (notes, ok) = notes_after(agent, &printed_by(agent, &[answer]));
            assert!(ok && notes.contains("KEEP"), "{agent} {answer}: {notes}");
        }
        for text in not_answers {
            let (notes, ok) = notes_after(agent, &printed_by(agent, &[text]));
            assert!(!ok && notes == "good notes", "{agent} {text}: {notes}");
        }
    }
}
