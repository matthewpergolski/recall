//! Adding a take to a session whose earlier audio is gone (`keep_audio = false`).
//!
//! Each test runs the real `recall transcribe` with stand-ins for `ffmpeg` and
//! `whisper-cli`. A stand-in audio file holds one `say <words>` line for every
//! five seconds of speech, so the words travel from the take to the transcript.
#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};
use std::time::{SystemTime, UNIX_EPOCH};

const FAKE_FFMPEG: &str = r#"#!/bin/sh
for last; do :; done
input=
list=
while [ $# -gt 1 ]; do
  case "$1" in
    -hide_banner) describe=1 ;;
    concat) list=1 ;;
    -i) input=$2 ;;
  esac
  shift
done
if [ -n "$describe" ]; then
  seconds=$(($(grep -c '^say ' "$input") * 5))
  printf '  Duration: 00:%02d:%02d.00, start: 0.000000\n' $((seconds / 60)) $((seconds % 60)) >&2
  exit 1
fi
case "$last" in
  -) grep -q '^say ' "$input" && [ -z "$list" ] && case "$input" in *.m4a) exit 0 ;; esac; exit 1 ;;
  *%05d.wav) cp "$input" "$(dirname "$last")/chunk-00000.wav" ;;
  *) if [ -n "$list" ]; then
       sed "s/^file '\(.*\)'$/\1/" "$input" | while read -r part; do cat "$part"; done >"$last"
     else
       cp "$input" "$last"
     fi ;;
esac
"#;

const FAKE_WHISPER: &str = r#"#!/bin/sh
[ -n "$FAKE_WHISPER_FAILS" ] && exit 1
while [ $# -gt 1 ]; do
  [ "$1" = -of ] && out=$2
  shift
done
sed -n 's/^say //p' "$1" >"$out.txt"
awk 'BEGIN { print "WEBVTT\n" }
  /^say / {
    printf "00:%02d:%02d.000 --> 00:%02d:%02d.500\n", t/60, t%60, (t+4)/60, (t+4)%60
    print substr($0, 5) "\n"
    t += 5
  }' "$1" >"$out.vtt"
"#;

struct Session {
    root: PathBuf,
    path: PathBuf,
}

impl Session {
    fn new(label: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let root = std::env::temp_dir().join(format!(
            "recall-keeps-lines-{label}-{}-{nanos}",
            std::process::id()
        ));
        let path = root.join("storage/20260526-sync");
        fs::create_dir_all(path.join("audio")).unwrap();
        fs::create_dir_all(path.join(".recall/state")).unwrap();
        fs::create_dir_all(path.join(".recall/timeline")).unwrap();
        fs::create_dir_all(root.join("config/recall")).unwrap();
        fs::write(
            path.join(".recall/metadata.json"),
            r#"{"created_at_unix": 100, "title": "Sync", "consent": {"mode": "noted"}}"#,
        )
        .unwrap();
        fs::write(root.join("model.bin"), "stand-in").unwrap();
        for (name, script) in [("ffmpeg", FAKE_FFMPEG), ("whisper-cli", FAKE_WHISPER)] {
            let program = root.join(name);
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let session = Self { root, path };
        session.keep_audio(false);
        session
    }

    fn keep_audio(&self, keep: bool) {
        fs::write(
            self.root.join("config/recall/config.toml"),
            format!("keep_audio = {keep}\n"),
        )
        .unwrap();
    }

    /// Records a finished take: the words of each track, and the start time of
    /// each file when the recorder wrote one.
    fn add_take(&self, take: u32, mic: &[&str], call: &[&str], with_start_times: bool) {
        for (track, words) in [("mic", mic), ("call", call)] {
            if words.is_empty() {
                continue;
            }
            let name = format!("{track}-{take:03}.m4a");
            let said: String = words.iter().map(|line| format!("say {line}\n")).collect();
            // Recall skips an audio file under 64 bytes.
            let padding = "-".repeat(64);
            fs::write(
                self.path.join("audio").join(&name),
                format!("{said}{padding}\n"),
            )
            .unwrap();
            if with_start_times {
                let start_ns = u64::from(take) * 1_000_000_000_000;
                fs::write(
                    self.path.join(format!(".recall/timeline/{name}.json")),
                    format!(r#"{{"host_time_ns": {start_ns}}}"#),
                )
                .unwrap();
            }
        }
        let path = self.path.join(".recall/state/capture.json");
        let transcribed = fs::read_to_string(&path)
            .ok()
            .map(|text| serde_json::from_str::<serde_json::Value>(&text).unwrap())
            .and_then(|progress| progress["transcribed_take"].as_u64())
            .unwrap_or(0);
        fs::write(
            path,
            format!(
                r#"{{"take_count": {take}, "completed_take": {take}, "elapsed_ms": 0, "transcribed_take": {transcribed}}}"#
            ),
        )
        .unwrap();
    }

    fn transcribe_command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_recall"));
        command
            .env("XDG_CONFIG_HOME", self.root.join("config"))
            .env("RECALL_SESSION_PLACES", self.root.join("places.txt"))
            .arg("transcribe")
            .arg(&self.path)
            .args(["--engine", "whisper"])
            .arg("--ffmpeg")
            .arg(self.root.join("ffmpeg"))
            .arg("--whisper")
            .arg(self.root.join("whisper-cli"))
            .arg("--model")
            .arg(self.root.join("model.bin"));
        command
    }

    fn transcribe(&self) -> Vec<String> {
        let output = self.transcribe_command().output().unwrap();
        assert!(output.status.success(), "{}", output_text(&output));
        self.lines()
    }

    fn transcript(&self) -> String {
        fs::read_to_string(self.path.join("transcript.md")).unwrap()
    }

    fn lines(&self) -> Vec<String> {
        self.transcript()
            .lines()
            .filter(|line| line.starts_with("- ["))
            .map(str::to_string)
            .collect()
    }

    fn audio_files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(self.path.join("audio"))
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    fn timeline_path(&self) -> PathBuf {
        self.path.join(".recall/timeline/transcript.json")
    }

    fn timeline(&self) -> serde_json::Value {
        serde_json::from_str(&fs::read_to_string(self.timeline_path()).unwrap()).unwrap()
    }

    /// Two takes, transcribed, and their audio deleted: five lines, 15 seconds.
    fn two_takes_without_audio(label: &str, with_start_times: bool) -> (Self, Vec<String>) {
        let session = Self::new(label);
        session.add_take(
            1,
            &[
                "Budget is the first topic today",
                "Hiring comes after lunch",
            ],
            &["Alpha vendor sent their quote", "Shipping moves into March"],
            with_start_times,
        );
        session.add_take(2, &["Warehouse keys are with Dana"], &[], with_start_times);
        let lines = session.transcribe();
        assert_eq!(lines.len(), 5, "{lines:#?}");
        assert!(session.audio_files().is_empty(), "the audio must be gone");
        (session, lines)
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn output_text(output: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    )
}

fn with(earlier: &[String], new: &[&str]) -> Vec<String> {
    let mut lines = earlier.to_vec();
    lines.extend(new.iter().map(|line| line.to_string()));
    lines
}

#[test]
fn transcribe_keeps_lines_of_takes_without_audio() {
    for with_start_times in [true, false] {
        let (session, earlier) = Session::two_takes_without_audio("steps", with_start_times);

        session.keep_audio(true);
        session.add_take(3, &["Renewal is signed on Friday"], &[], with_start_times);
        let expected = with(
            &earlier,
            &["- [00:15.000 - 00:19.500] **mic:** Renewal is signed on Friday"],
        );
        assert_eq!(session.transcribe(), expected, "{with_start_times}");
        // Take 3 still has its audio, so it is transcribed again, not doubled.
        assert_eq!(session.transcribe(), expected, "{with_start_times}");

        session.keep_audio(false);
        assert_eq!(session.transcribe(), expected, "{with_start_times}");
        assert!(session.audio_files().is_empty());
        session.add_take(4, &["Parking permits expire soon"], &[], with_start_times);
        let expected = with(
            &expected,
            &["- [00:20.000 - 00:24.500] **mic:** Parking permits expire soon"],
        );
        assert_eq!(session.transcribe(), expected, "{with_start_times}");
    }
}

#[test]
fn transcribe_keeps_lines_when_no_timeline_was_saved() {
    let (session, earlier) = Session::two_takes_without_audio("no-timeline", true);
    let _ = fs::remove_file(session.timeline_path());

    session.add_take(3, &["Renewal is signed on Friday"], &[], true);
    // One second after the last line ends, at 14.5 s.
    let expected = with(
        &earlier,
        &["- [00:15.500 - 00:20.000] **mic:** Renewal is signed on Friday"],
    );
    assert_eq!(session.transcribe(), expected);
}

#[test]
fn transcribe_keeps_lines_and_saves_where_takes_and_files_start() {
    let (session, _) = Session::two_takes_without_audio("timeline", true);
    assert_eq!(
        session.timeline(),
        serde_json::json!({
            "through_take": 2,
            "end_ms": 15_000,
            "takes": [{"take": 1, "start_ms": 0}, {"take": 2, "start_ms": 10_000}],
            "files": [
                {"file": "call-001.m4a", "start_ms": 0},
                {"file": "mic-001.m4a", "start_ms": 0},
                {"file": "mic-002.m4a", "start_ms": 10_000},
            ],
        })
    );

    session.add_take(3, &["Renewal is signed on Friday"], &[], true);
    session.transcribe();
    assert_eq!(
        session.timeline(),
        serde_json::json!({
            "through_take": 3,
            "end_ms": 20_000,
            "takes": [
                {"take": 1, "start_ms": 0},
                {"take": 2, "start_ms": 10_000},
                {"take": 3, "start_ms": 15_000},
            ],
            "files": [{"file": "mic-003.m4a", "start_ms": 15_000}],
        })
    );
}

#[test]
fn transcribe_keeps_lines_when_the_recognizer_fails() {
    let (session, _) = Session::two_takes_without_audio("recognizer", true);
    let before = session.transcript();
    session.add_take(3, &["Renewal is signed on Friday"], &[], true);

    let output = session
        .transcribe_command()
        .env("FAKE_WHISPER_FAILS", "1")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{}", output_text(&output));
    assert_eq!(session.transcript(), before);
    assert_eq!(session.audio_files(), ["mic-003.m4a"]);
}

#[test]
fn transcribe_keeps_lines_when_a_write_fails() {
    for blocked in [
        ".transcript.md.tmp",
        ".recall/timeline/.transcript.json.tmp",
    ] {
        let (session, earlier) = Session::two_takes_without_audio("write", true);
        let before = session.transcript();
        session.add_take(3, &["Renewal is signed on Friday"], &[], true);

        // A folder in the way of the new file. Unlike a read-only folder, it
        // stops a test that runs as root too.
        let obstacle = session.path.join(blocked);
        fs::create_dir_all(&obstacle).unwrap();
        let output = session.transcribe_command().output().unwrap();
        assert!(!output.status.success(), "{}", output_text(&output));
        assert_eq!(session.transcript(), before, "{blocked}");
        assert_eq!(session.audio_files(), ["mic-003.m4a"], "{blocked}");

        fs::remove_dir(&obstacle).unwrap();
        let expected = with(
            &earlier,
            &["- [00:15.000 - 00:19.500] **mic:** Renewal is signed on Friday"],
        );
        assert_eq!(session.transcribe(), expected, "{blocked}");
    }
}

#[test]
fn transcribe_keeps_lines_of_a_transcript_it_cannot_read() {
    let (session, _) = Session::two_takes_without_audio("unreadable", true);
    let path = session.path.join("transcript.md");
    let mut bytes = fs::read(&path).unwrap();
    bytes.push(0xff);
    fs::write(&path, &bytes).unwrap();
    session.add_take(3, &["Renewal is signed on Friday"], &[], true);

    let output = session.transcribe_command().output().unwrap();
    assert!(!output.status.success(), "{}", output_text(&output));
    assert_eq!(fs::read(&path).unwrap(), bytes);
    assert_eq!(session.audio_files(), ["mic-003.m4a"]);
}

#[test]
fn transcribe_keeps_lines_of_a_first_take_deleted_by_hand() {
    let session = Session::new("by-hand");
    session.keep_audio(true);
    session.add_take(1, &["Budget is the first topic today"], &[], true);
    session.add_take(2, &["Warehouse keys are with Dana"], &[], true);
    let expected = session.transcribe();
    assert_eq!(expected.len(), 2);

    fs::remove_file(session.path.join("audio/mic-001.m4a")).unwrap();
    assert_eq!(session.transcribe(), expected);
}

/// Every take is transcribed from its audio, as before this rule existed.
#[test]
fn transcribe_keeps_lines_out_of_the_way_when_audio_is_kept() {
    for with_start_times in [true, false] {
        let session = Session::new("kept-audio");
        session.keep_audio(true);
        session.add_take(
            1,
            &["Budget is the first topic today"],
            &[],
            with_start_times,
        );
        session.transcribe();
        // A line typed by hand is replaced, because take 1 is transcribed again.
        let edited = format!("{}- [00:01.000 - 00:02.000] typed\n", session.transcript());
        fs::write(session.path.join("transcript.md"), edited).unwrap();

        session.add_take(2, &["Warehouse keys are with Dana"], &[], with_start_times);
        let expected = [
            "- [00:00.000 - 00:04.500] **mic:** Budget is the first topic today",
            "- [00:05.000 - 00:09.500] **mic:** Warehouse keys are with Dana",
        ];
        assert_eq!(session.transcribe(), expected, "{with_start_times}");
        assert_eq!(
            session.audio_files(),
            ["mic-001.m4a", "mic-002.m4a", "mic.m4a"]
        );
    }
}
