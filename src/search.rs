//! `recall search`: finds words in the title, transcript and notes of every
//! session in a sessions folder.
//!
//! It only reads. It writes no file, starts no program and opens no
//! connection, so it also runs inside a read-only agent. Unlike `recall list`
//! it does not add the folder to the list of places.

mod filler;
mod fold;
mod names;
mod report;
mod session_text;
mod words;

use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};

use crate::session::{default_storage_dir, list_sessions, metadata_path};
use names::PlainLookup;
use words::Query;

const USAGE: &str = "Usage: recall search <words> [--all] [--storage <path>]";

/// What the command line asked for.
struct Request {
    query: Query,
    all: bool,
    storage_dir: Option<PathBuf>,
}

impl Request {
    /// `storage_dir` is the folder already chosen by the config file or by a
    /// `--storage` before the command. A `--storage` here replaces it.
    fn parse(args: Vec<String>, mut storage_dir: Option<PathBuf>) -> Result<Self, String> {
        let mut all = false;
        let mut words = Vec::new();
        let mut iter = args.into_iter();
        while let Some(arg) = iter.next() {
            match arg.as_str() {
                "--all" => all = true,
                "--storage" => storage_dir = Some(PathBuf::from(iter.next().ok_or(USAGE)?)),
                option if option.starts_with("--") => return Err(USAGE.to_string()),
                _ => words.push(arg),
            }
        }
        Ok(Self {
            query: Query::new(&words).ok_or(USAGE)?,
            all,
            storage_dir,
        })
    }
}

/// Where a matching line was read.
enum Label {
    Title,
    /// A line of the transcript with its start time, as written there.
    Timed {
        time: String,
        speaker: String,
    },
    File(&'static str),
}

struct Hit {
    label: Label,
    text: String,
}

struct Meeting {
    path: PathBuf,
    title: String,
    hits: Vec<Hit>,
}

/// One sessions folder and its meetings that matched, newest first.
struct Folder {
    path: PathBuf,
    meetings: Vec<Meeting>,
}

#[derive(Default)]
struct Findings {
    folders: Vec<Folder>,
    searched: usize,
    without_transcript: usize,
    missing_folders: usize,
}

/// Runs `recall search` and ends the process when it cannot.
pub fn command(args: Vec<String>, storage_dir: Option<PathBuf>) {
    let request = match Request::parse(args, storage_dir) {
        Ok(request) => request,
        Err(usage) => {
            eprintln!("{usage}");
            std::process::exit(2);
        }
    };
    if let Err(error) = run(&request) {
        // A reader such as `head` may stop before the end.
        if error.kind() != io::ErrorKind::BrokenPipe {
            eprintln!("Search failed: {error}");
            std::process::exit(1);
        }
    }
}

fn run(request: &Request) -> io::Result<()> {
    // A mistyped folder would otherwise look like one with no matches.
    if let Some(chosen) = request.storage_dir.as_deref().filter(|dir| !dir.exists()) {
        eprintln!("No such folder: {}", shown(chosen));
    }
    let current = match &request.storage_dir {
        Some(storage_dir) => storage_dir.clone(),
        None => default_storage_dir()?,
    };
    // The same folders, in the same order, as `recall list --all`.
    let folders = if request.all {
        crate::all_places(&current)
    } else {
        vec![current.clone()]
    };
    let findings = search(&request.query, &folders);
    let plain_lookup = PlainLookup::load();
    let scope = if request.all {
        report::Scope::Places
    } else {
        report::Scope::Folder(&current)
    };
    let mut out = BufWriter::new(io::stdout().lock());
    report::write(&mut out, &findings, scope, |session| {
        plain_lookup.name_for(session)
    })
}

fn search(query: &Query, folders: &[PathBuf]) -> Findings {
    let mut findings = Findings::default();
    let mut seen = Vec::new();
    for (index, folder) in folders.iter().enumerate() {
        if !folder.is_dir() {
            // The first is the folder asked for, which may have no sessions yet.
            if index > 0 {
                findings.missing_folders += 1;
            } else if folder.exists() {
                warn_unreadable(folder, &"not a folder");
            }
            continue;
        }
        // Full paths, so a result can be opened from anywhere.
        let folder = folder.canonicalize().unwrap_or_else(|_| folder.clone());
        // The list can hold one folder under two spellings, or as a link to it.
        if seen.contains(&folder) {
            continue;
        }
        seen.push(folder.clone());
        let sessions = match list_sessions(&folder) {
            Ok(sessions) => sessions,
            Err(error) => {
                warn_unreadable(&folder, &error);
                continue;
            }
        };
        warn_unopenable_sessions(&folder);
        let mut meetings = Vec::new();
        for session in sessions {
            findings.searched += 1;
            let text = session_text::read(&session);
            if !text.has_transcript {
                findings.without_transcript += 1;
            }
            let hits: Vec<Hit> = text
                .lines
                .into_iter()
                .filter(|line| query.matches(&line.text))
                .collect();
            if !hits.is_empty() {
                meetings.push(Meeting {
                    path: session,
                    title: text.title,
                    hits,
                });
            }
        }
        if !meetings.is_empty() {
            findings.folders.push(Folder {
                path: folder,
                meetings,
            });
        }
    }
    findings
}

/// `list_sessions` drops a folder it cannot look into. This says which ones.
fn warn_unopenable_sessions(folder: &Path) {
    let Ok(entries) = std::fs::read_dir(folder) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        match std::fs::metadata(metadata_path(&path)) {
            Err(error) if path.is_dir() && error.kind() != io::ErrorKind::NotFound => {
                warn_unreadable(&path, &error);
            }
            _ => {}
        }
    }
}

fn warn_unreadable(path: &Path, error: &dyn std::fmt::Display) {
    eprintln!("Could not read {}: {error}", shown(path));
}

/// Meeting text comes from speech and agents, and a folder may come from
/// anywhere. Control characters in either must not reach the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}

fn shown(path: &Path) -> String {
    printable(&path.display().to_string())
}
