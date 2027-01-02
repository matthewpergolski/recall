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
       sed "s/^file '\(.*\)'$/\1/" "$input" | while read -r part; do
         case "$part" in
           *silence-block.wav | *-gap.wav) echo "pause $((($(wc -c <"$part") - 44) / 192))" ;;
           *) cat "$part" ;;
         esac
       done >"$last"
     else
       cp "$input" "$last"
     fi ;;
esac
"#;

/// Words that start with `~` are speech this recognizer does not hear.
const FAKE_WHISPER: &str = r#"#!/bin/sh
[ -n "$FAKE_WHISPER_FAILS" ] && exit 1
if [ -n "$DURING_TRANSCRIPTION" ]; then
  during=$DURING_TRANSCRIPTION
  unset DURING_TRANSCRIPTION
  /bin/sh -c "$during" || exit 1
fi
while [ $# -gt 1 ]; do
  [ "$1" = -of ] && out=$2
  shift
done
deaf_to='~'
sed "s/^say $deaf_to.*/say ~/" "$1" >"$out.heard"
sed -n 's/^say \([^~]\)/\1/p' "$out.heard" >"$out.txt"
[ -n "$FAKE_WHISPER_WRITES_NO_TIMES" ] && exit 0
awk 'BEGIN { print "WEBVTT\n" }
  /^pause / { t += $2 / 1000 }
  /^say ~/ { t += 5; next }
  /^say / {
    printf "00:%02d:%02d.000 --> 00:%02d:%02d.500\n", t/60, t%60, (t+4)/60, (t+4)%60
    print substr($0, 5) "\n"
    t += 5
  }' "$out.heard" >"$out.vtt"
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
            .env("HOME", &self.root)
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

    fn delete_audio(&self, name: &str) {
        fs::remove_file(self.path.join("audio").join(name)).unwrap();
        // What is left of a track is the numbered files, as after a discard.
        for alias in ["mic.m4a", "call.m4a"] {
            let _ = fs::remove_file(self.path.join("audio").join(alias));
        }
    }

    /// Every file beside `transcript.md` that holds transcript text.
    fn all_text(&self) -> String {
        let mut text = String::new();
        for entry in fs::read_dir(&self.path).unwrap() {
            let path = entry.unwrap().path();
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            if name.starts_with("transcript") && name.ends_with(".md") {
                text.push_str(&fs::read_to_string(path).unwrap());
            }
        }
        text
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

    /// The last take, where it ends, and where each audio file starts.
    fn saved_starts(&self) -> (u64, u64, Vec<(String, u64)>) {
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(self.timeline_path()).unwrap()).unwrap();
        let files = saved["files"].as_array().unwrap().iter().map(|file| {
            assert_eq!(file["in_transcript"], true, "{file}");
            (
                file["file"].as_str().unwrap().to_string(),
                file["start_ms"].as_u64().unwrap(),
            )
        });
        (
            saved["through_take"].as_u64().unwrap(),
            saved["end_ms"].as_u64().unwrap(),
            files.collect(),
        )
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
    let first = [
        ("call-001.m4a", 0),
        ("mic-001.m4a", 0),
        ("mic-002.m4a", 10_000),
    ];
    assert_eq!(
        session.saved_starts(),
        (2, 15_000, first.map(named).to_vec())
    );

    session.add_take(3, &["Renewal is signed on Friday"], &[], true);
    session.transcribe();
    let mut all = first.map(named).to_vec();
    all.push(named(("mic-003.m4a", 15_000)));
    assert_eq!(session.saved_starts(), (3, 20_000, all));
}

fn named((file, start_ms): (&str, u64)) -> (String, u64) {
    (file.to_string(), start_ms)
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

fn take(session: &Session, number: u32, mic: &[&str], call: &[&str]) {
    session.add_take(number, mic, call, true);
}

const BUDGET: &str = "- [00:00.000 - 00:04.500] **mic:** Budget is the first topic today";
const WAREHOUSE: &str = "- [00:05.000 - 00:09.500] **mic:** Warehouse keys are with Dana";
const RENEWAL: &str = "- [00:10.000 - 00:14.500] **mic:** Renewal is signed on Friday";

/// Three takes, transcribed, with their audio still there.
fn three_takes(label: &str) -> Session {
    let session = Session::new(label);
    session.keep_audio(true);
    take(&session, 1, &["Budget is the first topic today"], &[]);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    take(&session, 3, &["Renewal is signed on Friday"], &[]);
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE, RENEWAL]);
    session
}

#[test]
fn transcribe_keeps_lines_of_a_later_take_deleted_by_hand() {
    for gone in [&[2][..], &[3], &[1, 3], &[2, 3]] {
        let session = three_takes("later-by-hand");
        for number in gone {
            session.delete_audio(&format!("mic-{number:03}.m4a"));
        }
        // Twice: the second run knows of the deleted file only from the first.
        for _ in 0..2 {
            assert_eq!(
                session.transcribe(),
                [BUDGET, WAREHOUSE, RENEWAL],
                "{gone:?}"
            );
        }
        take(&session, 4, &["Parking permits expire soon"], &[]);
        assert_eq!(
            session.transcribe(),
            [
                BUDGET,
                WAREHOUSE,
                RENEWAL,
                "- [00:15.000 - 00:19.500] **mic:** Parking permits expire soon",
            ],
            "{gone:?}"
        );
    }
}

/// The user keeps `mic.m4a`, the joined copy, and deletes the numbered files.
#[test]
fn transcribe_keeps_lines_once_when_only_the_joined_copy_is_left() {
    let session = three_takes("joined-copy");
    for number in 1..=3 {
        fs::remove_file(session.path.join(format!("audio/mic-00{number}.m4a"))).unwrap();
    }
    for _ in 0..2 {
        assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE, RENEWAL]);
    }
}

/// A discard that stops halfway leaves one track of a take, or one part of it.
#[test]
fn transcribe_keeps_lines_of_one_track_whose_audio_is_gone() {
    let session = Session::new("one-track");
    session.keep_audio(true);
    take(
        &session,
        1,
        &["Budget is the first topic today"],
        &["~", "Shipping moves into March"],
    );
    let expected = session.transcribe();
    assert_eq!(expected.len(), 2);
    session.delete_audio("call-001.m4a");
    assert_eq!(session.transcribe(), expected);
    assert_eq!(session.transcribe(), expected);
}

#[test]
fn transcribe_keeps_lines_of_the_track_it_was_not_asked_for() {
    let session = Session::new("single-track");
    take(
        &session,
        1,
        &["Budget is the first topic today"],
        &["~", "Shipping moves into March"],
    );
    let output = session
        .transcribe_command()
        .args(["--track", "mic"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output_text(&output));
    assert_eq!(session.lines(), [BUDGET]);
    assert_eq!(session.audio_files(), ["call-001.m4a"]);
    let expected = [
        BUDGET,
        "- [00:05.000 - 00:09.500] **call:** Shipping moves into March",
    ];
    assert_eq!(session.transcribe(), expected);
    assert!(session.audio_files().is_empty());
}

#[test]
fn transcribe_keeps_lines_by_not_deleting_audio_it_could_not_read() {
    let session = Session::new("unreadable-audio");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    fs::write(session.path.join("audio/mic-002.m4a"), "x".repeat(100)).unwrap();
    assert_eq!(session.transcribe(), [BUDGET]);
    assert_eq!(session.audio_files(), ["mic-002.m4a"]);
}

#[test]
fn transcribe_keeps_lines_when_the_recognizer_hears_nothing() {
    let session = Session::new("hears-nothing");
    take(&session, 1, &["~"], &[]);
    let output = session.transcribe_command().output().unwrap();
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(session.audio_files().contains(&"mic-001.m4a".to_string()));
    assert!(
        output_text(&output).contains("mic-001.m4a"),
        "{}",
        output_text(&output)
    );

    // A first run heard the words, and a second one does not.
    let session = three_takes("hears-less");
    session.keep_audio(false);
    fs::write(
        session.root.join("whisper-cli"),
        FAKE_WHISPER.replace("deaf_to='~'", "deaf_to="),
    )
    .unwrap();
    session.transcribe();
    for line in [BUDGET, WAREHOUSE, RENEWAL] {
        assert!(session.all_text().contains(line), "{line}");
    }
}

#[test]
fn transcribe_keeps_lines_a_second_run_leaves_out() {
    let session = three_takes("second-run");
    session.keep_audio(false);
    fs::write(
        session.root.join("whisper-cli"),
        FAKE_WHISPER.replace("deaf_to='~'", "deaf_to=Warehouse"),
    )
    .unwrap();
    session.transcribe();
    for line in [BUDGET, WAREHOUSE, RENEWAL] {
        assert!(session.all_text().contains(line), "{line}");
    }
}

/// The first run heard two lines in one file, and the second hears one.
#[test]
fn transcribe_keeps_a_line_a_second_run_misses_inside_a_file() {
    let session = Session::new("misses-one");
    session.keep_audio(true);
    take(
        &session,
        1,
        &[
            "Budget is the first topic today",
            "Warehouse keys are with Dana",
        ],
        &[],
    );
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE]);
    session.keep_audio(false);
    fs::write(
        session.root.join("whisper-cli"),
        FAKE_WHISPER.replace("deaf_to='~'", "deaf_to=Warehouse"),
    )
    .unwrap();
    assert_eq!(session.transcribe(), [BUDGET]);
    assert!(session.audio_files().is_empty());
    assert!(session.all_text().contains(WAREHOUSE));
}

/// The timeline is written before the transcript. When the transcript then
/// cannot be written, nothing may say that the new audio is transcribed.
#[test]
fn transcribe_keeps_lines_when_it_stops_before_the_transcript_is_replaced() {
    let (session, _) = Session::two_takes_without_audio("stops", true);
    take(&session, 3, &["Renewal is signed on Friday"], &[]);
    fs::create_dir(session.path.join(".transcript.md.tmp")).unwrap();
    let output = session.transcribe_command().output().unwrap();
    assert!(!output.status.success(), "{}", output_text(&output));
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(session.timeline_path()).unwrap()).unwrap();
    let new = saved["files"].as_array().unwrap().last().unwrap();
    assert_eq!(new["file"], "mic-003.m4a");
    assert_eq!(new["in_transcript"], false);
}

#[test]
fn transcribe_keeps_lines_when_the_recognizer_gives_no_times() {
    let session = Session::new("no-times");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    let output = session
        .transcribe_command()
        .env("FAKE_WHISPER_WRITES_NO_TIMES", "1")
        .output()
        .unwrap();
    assert!(!output.status.success(), "{}", output_text(&output));
    assert_eq!(session.audio_files(), ["mic-001.m4a"]);
}

/// capture.json counts the takes. Without it a new take is take 1 again.
#[test]
fn transcribe_keeps_lines_when_a_take_number_is_used_again() {
    let session = Session::new("used-again");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    assert_eq!(session.transcribe(), [BUDGET]);
    fs::remove_file(session.path.join(".recall/state/capture.json")).unwrap();
    take(&session, 1, &["Warehouse keys are with Dana"], &[]);
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE]);
}

#[test]
fn transcribe_keeps_lines_when_the_timeline_is_damaged() {
    for damaged in ["", "{\"through_take\": 2, \"fi", "[]"] {
        let (session, earlier) = Session::two_takes_without_audio("damaged", true);
        fs::write(session.timeline_path(), damaged).unwrap();
        take(&session, 3, &["Renewal is signed on Friday"], &[]);
        assert_eq!(
            session.transcribe(),
            with(
                &earlier,
                &["- [00:15.500 - 00:20.000] **mic:** Renewal is signed on Friday"]
            )
        );
    }
}

/// Recall before 0.7.20 wrote no timeline, so the place of take 2 is not known.
#[test]
fn transcribe_keeps_lines_it_cannot_place_in_a_second_file() {
    let session = three_takes("no-place");
    let _ = fs::remove_file(session.timeline_path());
    session.delete_audio("mic-002.m4a");
    for _ in 0..2 {
        session.transcribe();
        for line in [BUDGET, WAREHOUSE, RENEWAL] {
            assert!(session.all_text().contains(line), "{line}");
        }
        assert!(session.transcript().contains("transcript-earlier-1.md"));
    }
    assert!(!session.path.join("transcript-earlier-2.md").exists());
}

#[test]
fn transcribe_keeps_text_typed_by_hand() {
    // Under a heading of its own, in a transcript whose audio is gone.
    let (session, earlier) = Session::two_takes_without_audio("typed-section", true);
    let typed = format!("{}\n## My notes\n\nAsk Dana twice.\n", session.transcript());
    fs::write(session.path.join("transcript.md"), typed).unwrap();
    take(&session, 3, &["Renewal is signed on Friday"], &[]);
    session.transcribe();
    assert_eq!(session.lines()[..5], earlier);
    assert!(session.all_text().contains("Ask Dana twice."));

    // In a line whose audio is transcribed again.
    let session = three_takes("typed-line");
    let typed = session.transcript().replace("with Dana", "with Dana Smith");
    fs::write(session.path.join("transcript.md"), typed).unwrap();
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE, RENEWAL]);
    assert!(session.all_text().contains("with Dana Smith"));

    // Before the first transcription.
    let session = Session::new("typed-first");
    fs::write(
        session.path.join("transcript.md"),
        "# Transcript: Sync\n\nTranscript will appear here after audio capture and transcription are wired in.\n\nDana joins late.\n",
    )
    .unwrap();
    take(&session, 1, &["Budget is the first topic today"], &[]);
    session.transcribe();
    assert!(session.all_text().contains("Dana joins late."));
}

#[test]
fn transcribe_keeps_lines_of_a_take_that_ends_while_it_runs() {
    let session = Session::new("ends-meanwhile");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    let audio = session.path.join("audio");
    let state = session.path.join(".recall/state/capture.json");
    let during = format!(
        "sed 's/Budget.*/Warehouse keys are with Dana/' '{0}/mic-001.m4a' >'{0}/mic-002.m4a'
         echo '{{\"take_count\": 2, \"completed_take\": 2, \"transcribed_take\": 0}}' >'{1}'",
        audio.display(),
        state.display()
    );
    let output = session
        .transcribe_command()
        .env("DURING_TRANSCRIPTION", during)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(session.audio_files().contains(&"mic-002.m4a".to_string()));
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE]);
}

/// The slower run was asked for the mic only. The faster one wrote both tracks
/// and deleted their audio.
#[test]
fn transcribe_keeps_lines_when_another_transcription_finishes_first() {
    let session = Session::new("two-at-once");
    take(
        &session,
        1,
        &["Budget is the first topic today"],
        &["~", "Shipping moves into March"],
    );
    // The generation gives the faster run a work folder of its own.
    let mut other = session.transcribe_command();
    other.args(["--generation", "1"]);
    let mut during = String::from("XDG_CONFIG_HOME=\"$XDG_CONFIG_HOME\"");
    for word in std::iter::once(other.get_program()).chain(other.get_args()) {
        during.push_str(&format!(" '{}'", word.to_string_lossy()));
    }
    let output = session
        .transcribe_command()
        .args(["--track", "mic"])
        .env("DURING_TRANSCRIPTION", during)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output_text(&output));
    assert_eq!(
        session.lines(),
        [
            BUDGET,
            "- [00:05.000 - 00:09.500] **call:** Shipping moves into March",
        ]
    );
}
