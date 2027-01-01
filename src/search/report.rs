//! Prints what a search found.

use std::io::{self, Write};
use std::path::Path;

use super::{Findings, Hit, Label, Meeting};

const LINES_SHOWN: usize = 5;
const MEETINGS_SHOWN: usize = 20;

/// What was searched, which decides the layout and the closing line.
#[derive(Clone, Copy)]
pub enum Scope<'a> {
    Folder(&'a Path),
    /// `--all`: results are grouped under each folder's path.
    Places,
}

pub fn write(
    out: &mut impl Write,
    findings: &Findings,
    scope: Scope,
    name_for: impl Fn(&Path) -> String,
) -> io::Result<()> {
    let mut left_to_show = MEETINGS_SHOWN;
    for folder in &findings.folders {
        if left_to_show == 0 {
            break;
        }
        if matches!(scope, Scope::Places) {
            writeln!(out, "Recall sessions in {}\n", folder.path.display())?;
        }
        for meeting in folder.meetings.iter().take(left_to_show) {
            write_meeting(out, meeting, &name_for(&meeting.path))?;
            left_to_show -= 1;
        }
    }
    write_totals(out, findings, scope)?;
    out.flush()
}

fn write_meeting(out: &mut impl Write, meeting: &Meeting, name: &str) -> io::Result<()> {
    writeln!(out, "{}    {name}", printable(&meeting.title))?;
    writeln!(out, "  {}", meeting.path.display())?;
    for hit in meeting.hits.iter().take(LINES_SHOWN) {
        write_hit(out, hit)?;
    }
    let hidden = meeting.hits.len().saturating_sub(LINES_SHOWN);
    if hidden > 0 {
        writeln!(out, "  ... {}", counted(hidden, "more line", "more lines"))?;
    }
    writeln!(out)
}

fn write_hit(out: &mut impl Write, hit: &Hit) -> io::Result<()> {
    let label = match &hit.label {
        Label::Timed { time, speaker } => format!("{time:<11} {:<6}", printable(speaker)),
        Label::Title => format!("{:<18}", "title"),
        Label::File(name) => format!("{name:<18}"),
    };
    writeln!(out, "  {label} {}", printable(&hit.text))
}

fn write_totals(out: &mut impl Write, findings: &Findings, scope: Scope) -> io::Result<()> {
    let meetings = findings.folders.iter().flat_map(|folder| &folder.meetings);
    let found = meetings.clone().count();
    let lines: usize = meetings.map(|meeting| meeting.hits.len()).sum();

    if found > MEETINGS_SHOWN {
        let hidden = found - MEETINGS_SHOWN;
        writeln!(
            out,
            "{}.\n",
            counted(hidden, "more meeting", "more meetings")
        )?;
    }

    let searched = counted(findings.searched, "meeting", "meetings");
    let searched = match scope {
        Scope::Folder(folder) => {
            let full = folder.canonicalize();
            let folder = full.as_deref().unwrap_or(folder);
            format!("Searched {searched} in {}", folder.display())
        }
        Scope::Places => format!("Searched {searched} in every folder Recall has used"),
    };
    if found == 0 {
        writeln!(out, "Nothing matched. {searched}")?;
    } else {
        writeln!(
            out,
            "{} in {}. {searched}",
            counted(lines, "line", "lines"),
            counted(found, "meeting", "meetings")
        )?;
    }

    match findings.without_transcript {
        0 => {}
        1 => writeln!(out, "1 meeting has no transcript yet.")?,
        count => writeln!(out, "{count} meetings have no transcript yet.")?,
    }
    if findings.missing_folders > 0 {
        writeln!(
            out,
            "{} place(s) on the list are missing. Run `recall places`.",
            findings.missing_folders
        )?;
    }
    Ok(())
}

fn counted(count: usize, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// Meeting text comes from speech and from agents. Control characters in it
/// must not reach the terminal.
fn printable(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect()
}
