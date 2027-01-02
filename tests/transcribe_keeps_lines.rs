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

/// `FAKE_FAULT` is a step (`decode`, `normalize`, `join`, or `chunk`) and then
/// `error`, or how many milliseconds of sound the step loses without a word.
/// With `FAKE_JOIN_DROPS`, a join leaves out the first part and reports an error.
const FAKE_FFMPEG: &str = r#"#!/bin/sh
export LC_ALL=C
for last; do :; done
lost=0
fault() {
  [ "${FAKE_FAULT% *}" = "$1" ] || return
  case "$FAKE_FAULT" in
    *error) echo 'Error submitting packet to decoder' >&2 ;;
    *) lost=${FAKE_FAULT#* } ;;
  esac
}
# A WAV file of the input: its lines, and then as many bytes as the sound has.
# $1 is the rate and $2 the bytes in a sample, as the header has them. $3 is
# the bytes in a millisecond.
wav() {
  lines=$(grep -aE '^(say|pause|lost) ' "$input")
  ms=$(echo "$lines" | awk '/^say /{ms += 5000} /^pause /{ms += $2} /^lost /{ms -= $2} END{print ms + 0}')
  printf "RIFF----WAVEfmt \\020\\000\\000\\000\\003\\000\\001\\000$1----$2\\000\\040\\000data----"
  printf '\n%s\n' "$lines"
  head -c $(((ms - lost) * $3 - ${#lines} - 2)) /dev/zero | tr '\0' -
}
input=
list=
while [ $# -gt 1 ]; do
  case "$1" in
    -hide_banner) describe=1 ;;
    concat) list=1 ;;
    f32le) measure=1 ;;
    pcm_f32le) decode=1 ;;
    -i) input=$2 ;;
  esac
  shift
done
if [ -n "$describe" ]; then
  seconds=$(($(grep -c '^say ' "$input") * 5))
  printf '  Duration: 00:%02d:%02d.00, start: 0.000000\n' $((seconds / 60)) $((seconds % 60)) >&2
  exit 1
fi
if [ -n "$decode" ] && [ "$last" = - ]; then
  # Every sample of the file, at 100 in a second.
  fault decode
  printf 'RIFF\377\377\377\377WAVEfmt \020\000\000\000\003\000\001\000d\000\000\000\220\001\000\000\004\000\040\000data\377\377\377\377'
  sample='\1'
  grep -q '^say [^=]' "$input" || sample='\0'
  head -c $(($(grep -c '^say ' "$input") * 2000)) /dev/zero | tr '\0' "$sample"
  exit 0
fi
case "$last" in
  -) if [ -n "$measure" ] && [ -n "$FAKE_LEVELS" ]; then cat "$FAKE_LEVELS"; exit; fi
     grep -q '^say ' "$input" && [ -z "$list" ] && case "$input" in *.m4a) exit 0 ;; esac; exit 1 ;;
  *%05d.wav) fault chunk
     wav '\200\076\000\000' '\002' 32 >"$(dirname "$last")/chunk-00000.wav" ;;
  *) if [ -n "$list" ]; then
       fault join
       {
         sed "s/^file '\(.*\)'$/\1/" "$input" | while read -r part; do
           if [ -n "$FAKE_JOIN_DROPS" ]; then
             echo 'Error submitting packet to decoder' >&2
             unset FAKE_JOIN_DROPS
             continue
           fi
           case "$part" in
             *silence-block.wav | *-gap.wav) echo "pause $((($(wc -c <"$part") - 44) / 192))" ;;
             *) grep -aE '^(say|pause) ' "$part" ;;
           esac
         done
         [ $lost = 0 ] || echo "lost $lost"
         echo ----------------------------------------------------------------
       } >"$last"
     else
       fault normalize
       wav '\200\273\000\000' '\004' 192 >"$last"
     fi ;;
esac
"#;

/// Words that start with `~` are speech this recognizer does not hear, and `=`
/// stands for five seconds in which every sample is zero.
const FAKE_WHISPER: &str = r#"#!/bin/sh
export LC_ALL=C
[ -n "$FAKE_WHISPER_FAILS" ] && exit 1
if [ -n "$DURING_TRANSCRIPTION" ]; then
  during=$DURING_TRANSCRIPTION
  unset DURING_TRANSCRIPTION
  /bin/sh -c "$during" || exit 1
fi
while [ $# -gt 1 ]; do
  [ "$1" = -of ] && out=$2
  [ "$1" = --no-gpu ] && is_retry=1
  shift
done
deaf_to='[~=]'
[ -n "$is_retry" ] && [ -n "$FAKE_RETRY_MISSES" ] && deaf_to=$FAKE_RETRY_MISSES
[ -n "$FAKE_WHISPER_MISSES" ] && deaf_to=$FAKE_WHISPER_MISSES
sed "s/^say $deaf_to.*/say ~/" "$1" >"$1.heard"
sed -n 's/^say \([^~]\)/\1/p' "$1.heard" >"$out.txt"
[ -n "$FAKE_WHISPER_WRITES_NO_TIMES" ] && exit 0
awk 'BEGIN { print "WEBVTT\n"; t = ENVIRON["FAKE_WHISPER_LATE"] + 0 }
  /^pause / { t += $2 / 1000 }
  /^say ~/ { t += 5; next }
  /^say / {
    bad = ENVIRON["FAKE_WHISPER_BAD_TIME"]
    if (bad != "" && index($0, bad)) printf "00:0x:%02d.000 --> 00:%02d:%02d.500\n", t%60, (t+4)/60, (t+4)%60
    else printf "00:%02d:%02d.000 --> 00:%02d:%02d.500\n", t/60, t%60, (t+4)/60, (t+4)%60
    print substr($0, 5) "\n"
    t += 5
  }' "$1.heard" >"$out.vtt"
if [ -n "$AFTER_TRANSCRIPTION" ]; then
  after=$AFTER_TRANSCRIPTION
  unset AFTER_TRANSCRIPTION FAKE_WHISPER_MISSES
  /bin/sh -c "$after" || exit 1
fi
[ -z "$FAKE_RETRY_MISSES" ] || [ -n "$is_retry" ]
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
            // macOS adds these on a disk such as ExFAT.
            .filter(|name| !name.starts_with("._"))
            .collect();
        names.sort();
        names
    }

    fn history(&self) -> PathBuf {
        self.path.join(".recall/history")
    }

    /// The record of the run that is in place.
    fn record_path(&self) -> PathBuf {
        let current = fs::read_to_string(self.history().join("current")).unwrap();
        self.history().join(current.trim()).join("record.json")
    }

    /// The last take, where it ends, and where each audio file starts.
    fn saved_starts(&self) -> (u64, u64, Vec<(String, u64)>) {
        let saved: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(self.record_path()).unwrap()).unwrap();
        let files = saved["files"].as_array().unwrap().iter().map(|file| {
            assert_eq!(file["has_words"], true, "{file}");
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
fn transcribe_keeps_lines_when_no_record_was_saved() {
    let (session, earlier) = Session::two_takes_without_audio("no-record", true);
    fs::remove_dir_all(session.history()).unwrap();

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
    for step in ["fail heard", "fail record"] {
        let (session, earlier) = Session::two_takes_without_audio("write", true);
        let before = session.transcript();
        session.add_take(3, &["Renewal is signed on Friday"], &[], true);

        let mut command = session.transcribe_command();
        let output = command.env("RECALL_TEST_STEP", step).output().unwrap();
        assert!(!output.status.success(), "{}", output_text(&output));
        assert_eq!(session.transcript(), before, "{step}");
        assert_eq!(session.audio_files(), ["mic-003.m4a"], "{step}");

        let expected = with(
            &earlier,
            &["- [00:15.000 - 00:19.500] **mic:** Renewal is signed on Friday"],
        );
        assert_eq!(session.transcribe(), expected, "{step}");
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
    assert_eq!(session.audio_files(), ["mic-001.m4a"]);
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
        FAKE_WHISPER.replace("deaf_to='[~=]'", "deaf_to="),
    )
    .unwrap();
    session.transcribe();
    for line in [BUDGET, WAREHOUSE, RENEWAL] {
        assert!(session.still_has(line), "{line}");
    }
}

#[test]
fn transcribe_keeps_lines_a_second_run_leaves_out() {
    let session = three_takes("second-run");
    session.keep_audio(false);
    fs::write(
        session.root.join("whisper-cli"),
        FAKE_WHISPER.replace("deaf_to='[~=]'", "deaf_to=Warehouse"),
    )
    .unwrap();
    session.transcribe();
    for line in [BUDGET, WAREHOUSE, RENEWAL] {
        assert!(session.still_has(line), "{line}");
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
        FAKE_WHISPER.replace("deaf_to='[~=]'", "deaf_to=Warehouse"),
    )
    .unwrap();
    assert_eq!(session.transcribe(), [BUDGET]);
    assert!(session.audio_files().is_empty());
    assert!(session.still_has(WAREHOUSE));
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
fn transcribe_keeps_lines_when_the_record_is_damaged() {
    for damaged in ["", "{\"through_take\": 2, \"fi", "[]"] {
        let (session, earlier) = Session::two_takes_without_audio("damaged", true);
        fs::write(session.record_path(), damaged).unwrap();
        take(&session, 3, &["Renewal is signed on Friday"], &[]);
        assert_eq!(
            session.transcribe(),
            with(
                &earlier,
                &["- [00:15.500 - 00:20.000] **mic:** Renewal is signed on Friday"]
            )
        );

        // With the number of the run damaged, the record is still found.
        let (session, earlier) = Session::two_takes_without_audio("damaged-number", true);
        fs::write(session.history().join("current"), damaged).unwrap();
        take(&session, 3, &["Renewal is signed on Friday"], &[]);
        assert_eq!(
            session.transcribe(),
            with(
                &earlier,
                &["- [00:15.000 - 00:19.500] **mic:** Renewal is signed on Friday"]
            )
        );
    }
}

/// Recall before 0.7.20 kept no records, so the place of take 2 is not known.
#[test]
fn transcribe_keeps_lines_it_cannot_place_in_a_second_file() {
    let session = three_takes("no-place");
    fs::remove_dir_all(session.history()).unwrap();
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

// Ways to lose words or audio that the review of 8fdc0bb found.
//
// Each test asks only for the promise: a word Recall has published or heard is
// still in a file that the next run does not replace, or its audio is there.

impl Session {
    /// The text of every file that lasts. The debug output and the work folder
    /// are cleared by the next run, so words that are only there are lost.
    fn lasting_texts(&self) -> Vec<String> {
        let passing = ["audio", ".recall/transcription", ".recall/work"];
        let mut folders = vec![self.path.clone()];
        let mut texts = Vec::new();
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if passing.iter().any(|name| path == self.path.join(name)) {
                    continue;
                }
                if path.is_dir() {
                    folders.push(path);
                } else {
                    texts.push(String::from_utf8_lossy(&fs::read(path).unwrap()).into_owned());
                }
            }
        }
        texts
    }

    fn still_has(&self, words: &str) -> bool {
        self.lasting_texts().iter().any(|text| text.contains(words))
    }

    fn has_audio(&self, name: &str) -> bool {
        self.path.join("audio").join(name).exists()
    }

    /// Work folders, half-written files, and audio on its way out are all gone.
    fn assert_nothing_is_left_over(&self) {
        let work = self.path.join(".recall/work/transcription");
        let mut left: Vec<PathBuf> = fs::read_dir(work)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect();
        let mut folders = vec![self.path.clone()];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let name = path.file_name().unwrap().to_string_lossy().into_owned();
                let is_half = [".tmp", ".old"].iter().any(|end| name.ends_with(end))
                    || name.starts_with(".copying-");
                if is_half || name.starts_with(".removing-") {
                    left.push(path.clone());
                }
                if path.is_dir() {
                    folders.push(path);
                }
            }
        }
        assert!(left.is_empty(), "{left:#?}");
    }

    /// Every file but the debug output, and what is in it.
    fn snapshot(&self) -> Vec<(PathBuf, Vec<u8>)> {
        let debug = self.path.join(".recall/transcription");
        let mut folders = vec![self.path.clone()];
        let mut files = Vec::new();
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() && path != debug {
                    folders.push(path);
                } else if path.is_file() {
                    let content = fs::read(&path).unwrap();
                    files.push((path, content));
                }
            }
        }
        files.sort();
        files
    }

    /// Runs `recall transcribe` with these settings and returns what it says.
    fn transcribe_with(&self, settings: &[(&str, &str)]) -> String {
        let output = self
            .transcribe_command()
            .envs(settings.iter().copied())
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", output_text(&output));
        // These lines name each track that was read, whatever became of it.
        let said = output_text(&output);
        let notes = said.lines().filter(|line| !line.starts_with("  Track:"));
        notes.map(|line| format!("{line}\n")).collect()
    }

    fn write_audio(&self, name: &str, words: &str) {
        let padding = "-".repeat(64);
        fs::write(
            self.path.join("audio").join(name),
            format!("say {words}\n{padding}\n"),
        )
        .unwrap();
    }
}

/// What Recall 0.7.19 left behind: the transcript, and no record of its audio.
fn session_of_0_7_19(label: &str) -> Session {
    let session = Session::new(label);
    take(&session, 1, &["Budget is the first topic today"], &[]);
    fs::write(
        session.path.join("transcript.md"),
        format!(
            "# Transcript: Sync\n\nGenerated by local Whisper transcription at Unix time 1798700000.\n\n\
             Engine: `whisper`\nModel: `ggml-base.en.bin`\n\n## Clean Conversation\n\n{BUDGET}\n\n"
        ),
    )
    .unwrap();
    fs::write(
        session.path.join(".recall/state/capture.json"),
        r#"{"take_count": 1, "completed_take": 1, "elapsed_ms": 0, "transcribed_take": 1}"#,
    )
    .unwrap();
    session
}

/// Review 1.
#[test]
fn review_1_a_second_run_after_an_upgrade_keeps_the_old_take() {
    let session = session_of_0_7_19("upgrade-twice");
    let old = session.transcript();
    session.delete_audio("mic-001.m4a");
    session.keep_audio(true);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    let expected = [
        BUDGET,
        // One second after the last old line.
        "- [00:05.500 - 00:10.000] **mic:** Warehouse keys are with Dana",
    ];
    for _ in 0..3 {
        assert_eq!(session.transcribe(), expected);
        let copy = fs::read_to_string(session.path.join("transcript-earlier-1.md")).unwrap();
        assert_eq!(copy, old);
        assert!(!session.path.join("transcript-earlier-2.md").exists());
    }
}

/// The audio of 0.7.19 is read again before it may go.
#[test]
fn audio_that_an_older_version_transcribed_goes_after_a_run_of_this_one() {
    let session = session_of_0_7_19("upgrade-audio");
    assert_eq!(session.transcribe(), [BUDGET]);
    assert!(session.audio_files().is_empty());
}

/// Review 2. The other speaker talks during the line that the second run
/// misses.
#[test]
fn review_2_a_missed_line_is_kept_while_the_other_speaker_talks() {
    let session = Session::new("missed-under-call");
    session.keep_audio(true);
    take(
        &session,
        1,
        &[
            "Budget is the first topic today",
            "Warehouse keys are with Dana",
        ],
        &["~", "Shipping moves into March"],
    );
    assert_eq!(session.transcribe().len(), 3);
    session.keep_audio(false);
    session.transcribe_with(&[("FAKE_WHISPER_MISSES", "Warehouse")]);
    assert!(
        session.still_has("Warehouse keys are with Dana"),
        "audio left: {:?}",
        session.audio_files()
    );
}

/// Review 3. A changed heading looks like the one Recall writes.
#[test]
fn review_3_a_heading_changed_by_hand_is_kept() {
    let session = three_takes("heading-by-hand");
    let typed = session.transcript().replacen(
        "# Transcript: Sync",
        "# Transcript: Call with Dana about the lease",
        1,
    );
    fs::write(session.path.join("transcript.md"), typed).unwrap();
    session.transcribe();
    assert!(session.still_has("Call with Dana about the lease"));
}

/// Review 3. One of two equal lines goes.
#[test]
fn review_3_a_line_repeated_by_hand_is_kept_twice() {
    let session = three_takes("repeat-by-hand");
    let typed = session
        .transcript()
        .replacen(BUDGET, &format!("{BUDGET}\n{BUDGET}"), 1);
    fs::write(session.path.join("transcript.md"), typed).unwrap();
    session.transcribe();
    assert!(session
        .lasting_texts()
        .iter()
        .any(|text| text.matches(BUDGET).count() == 2));
}

/// Review 4. The recognizer gives one line a start time that cannot be read.
#[test]
fn review_4_a_line_with_a_broken_time_is_not_lost() {
    let session = Session::new("broken-time");
    take(
        &session,
        1,
        &[
            "Budget is the first topic today",
            "Warehouse keys are with Dana",
        ],
        &[],
    );
    session.transcribe_with(&[("FAKE_WHISPER_BAD_TIME", "Warehouse")]);
    assert!(
        session.still_has("Warehouse keys are with Dana"),
        "{:?}",
        session.lines()
    );
    assert!(session.has_audio("mic-001.m4a"));
}

/// Review 4. The cleanup takes a short answer for the speaker's echo.
#[test]
fn review_4_an_answer_the_cleanup_drops_is_not_lost() {
    let session = Session::new("dropped-answer");
    take(
        &session,
        1,
        &["Yes"],
        &["Do you approve the lease for March"],
    );
    // Without loudness the words decide, as when the audio cannot tell.
    session.transcribe_with(&[("FAKE_LEVELS", "/none")]);
    let has_answer = session
        .lasting_texts()
        .iter()
        .flat_map(|text| text.lines())
        .any(|line| line.trim_end().ends_with("Yes"));
    assert!(
        has_answer || session.has_audio("mic-001.m4a"),
        "{:?}",
        session.lines()
    );
}

/// Review 5. The recorder restarted within the take. Only the first part has
/// words the recognizer hears.
#[test]
fn review_5_a_part_without_words_keeps_its_audio() {
    let session = Session::new("silent-part");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    session.write_audio("mic-001-part-02.m4a", "~ Warehouse keys are with Dana");
    assert_eq!(session.transcribe(), [BUDGET]);
    assert!(session.has_audio("mic-001-part-02.m4a"));
}

/// Review 6. Ten minutes of room sound with half a second of loud speech. The
/// recognizer hears nothing.
#[test]
fn review_6_a_short_loud_answer_is_not_silence() {
    let session = Session::new("short-answer");
    take(&session, 1, &["~"; 120], &[]);
    let quiet = 0.01_f32.to_le_bytes();
    let loud = 0.25_f32.to_le_bytes();
    let samples = 600 * 8_000;
    let levels: Vec<u8> = (0..samples)
        .flat_map(|at| {
            if (2_000_000..2_004_000).contains(&at) {
                loud
            } else {
                quiet
            }
        })
        .collect();
    let path = session.root.join("levels.f32");
    fs::write(&path, levels).unwrap();
    session.transcribe_with(&[("FAKE_LEVELS", path.to_str().unwrap())]);
    assert!(session.has_audio("mic-001.m4a"));
}

/// Review 7. Another program replaces the file after Recall read it. The new
/// content has the same length.
#[test]
fn review_7_audio_replaced_during_a_run_is_not_deleted() {
    let session = Session::new("replaced-audio");
    take(&session, 1, &["Original words"], &[]);
    let file = session.path.join("audio/mic-001.m4a");
    let during = format!(
        "sed 's/Original/Replaced/' '{0}' >'{0}.new' && mv '{0}.new' '{0}'",
        file.display()
    );
    session.transcribe_with(&[("DURING_TRANSCRIPTION", &during)]);
    assert!(session.still_has("Original words"));
    assert!(
        session.still_has("Replaced words") || session.has_audio("mic-001.m4a"),
        "{:?}",
        session.audio_files()
    );
}

/// Review 8. A lock file that a crash left with a byte that is not text.
#[test]
fn review_8_a_damaged_lock_file_does_not_stop_recall() {
    let session = Session::new("damaged-lock");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    fs::write(session.path.join(".recall/state/publish.lock"), [0xff]).unwrap();
    assert_eq!(session.transcribe(), [BUDGET]);
}

/// Review 8. A second run starts later and is done first. It misses a line that
/// the first one heard, and the first one finds its audio as it left it.
#[test]
fn review_8_two_runs_at_once_do_not_share_their_work() {
    let session = Session::new("shared-work");
    take(
        &session,
        1,
        &[
            "Budget is the first topic today",
            "Warehouse keys are with Dana",
        ],
        &[],
    );
    let keeps = session.root.join("keeps/recall");
    fs::create_dir_all(&keeps).unwrap();
    fs::write(keeps.join("config.toml"), "keep_audio = true\n").unwrap();
    let other = session.transcribe_command();
    let mut after = format!(
        "FAKE_WHISPER_MISSES=Warehouse XDG_CONFIG_HOME='{}'",
        session.root.join("keeps").display()
    );
    for word in std::iter::once(other.get_program()).chain(other.get_args()) {
        after.push_str(&format!(" '{}'", word.to_string_lossy()));
    }
    let said = session.transcribe_with(&[("AFTER_TRANSCRIPTION", &after)]);
    assert_eq!(session.lines(), [BUDGET]);
    assert!(said.contains("finished first"), "{said}");
    assert!(session.still_has("Warehouse keys are with Dana"));
    assert!(session.has_audio("mic-001.m4a"));
    session.assert_nothing_is_left_over();
}

/// Review 9. Recall cannot make sure that the new transcript is on disk.
#[test]
fn review_9_audio_stays_when_the_folder_cannot_be_synced() {
    let session = Session::new("no-folder-sync");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    for step in ["fail pointer", "fail swap"] {
        let session = Session::new("no-sync");
        take(&session, 1, &["Budget is the first topic today"], &[]);
        let said = session.transcribe_with(&[("RECALL_TEST_STEP", step)]);
        assert_eq!(session.lines(), [BUDGET]);
        assert!(session.has_audio("mic-001.m4a"), "{step}: {said}");
        assert!(said.contains("No audio was deleted"), "{step}: {said}");
    }
    session.transcribe_with(&[("RECALL_TEST_STEP", "fail swap")]);
    // The next run makes sure first, and the one after that may delete.
    session.transcribe();
    assert!(session.has_audio("mic-001.m4a"));
    session.transcribe();
    assert!(session.audio_files().is_empty());
}

/// Not in the review. ffmpeg skips damaged audio, says so, and still reports
/// success.
#[test]
fn audio_that_is_decoded_with_errors_is_not_deleted() {
    let session = Session::new("decode-error");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    let said = session.transcribe_with(&[("FAKE_FAULT", "decode error")]);
    assert!(session.has_audio("mic-001.m4a"), "{said}");
    assert!(said.contains("could not read all of mic-001.m4a"), "{said}");
}

/// Review, medium. No words are lost, but nobody says that take 2 is missing.
#[test]
fn review_medium_audio_that_cannot_be_read_is_named() {
    let session = Session::new("unreadable-named");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    fs::write(session.path.join("audio/mic-002.m4a"), "x".repeat(100)).unwrap();
    let said = session.transcribe_with(&[]);
    assert!(session.has_audio("mic-002.m4a"));
    assert!(said.contains("mic-002.m4a"), "{said}");
}

/// Review, medium. A copy of audio that should be gone stays in a hidden
/// folder.
#[test]
fn review_medium_no_hidden_copy_of_deleted_audio_stays() {
    let session = Session::new("hidden-copy");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    session.transcribe();
    assert!(session.audio_files().is_empty());
    session.assert_nothing_is_left_over();
}

/// Review, medium. The transcript stops naming the files with earlier text.
#[test]
fn review_medium_earlier_copies_stay_named_when_one_is_removed() {
    let session = three_takes("gap-in-copies");
    for _ in 0..2 {
        let typed = format!("{}\nAsk Dana twice.\n", session.transcript());
        fs::write(session.path.join("transcript.md"), typed).unwrap();
        session.transcribe();
    }
    let second = "transcript-earlier-2.md";
    assert!(session.path.join(second).exists());
    assert!(session.transcript().contains(second));
    fs::remove_file(session.path.join("transcript-earlier-1.md")).unwrap();
    session.transcribe();
    assert!(session.path.join(second).exists());
    assert!(session.transcript().contains(second));
}

/// Review, medium. Resume gives the joined copy the name of take 1.
#[test]
fn review_medium_a_joined_copy_named_as_take_1_is_not_read_again() {
    let session = Session::new("joined-as-take-1");
    session.keep_audio(true);
    take(&session, 1, &["Budget is the first topic today"], &[]);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE]);
    let audio = session.path.join("audio");
    fs::remove_file(audio.join("mic-002.m4a")).unwrap();
    fs::copy(audio.join("mic.m4a"), audio.join("mic-001.m4a")).unwrap();
    take(&session, 3, &["Renewal is signed on Friday"], &[]);
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE, RENEWAL]);
}

/// Review, medium. Recall 0.7.19 wrote the transcript in between: it forgot
/// take 1 and put take 2 first.
#[test]
fn review_medium_a_take_is_not_doubled_after_a_rollback() {
    let session = Session::new("rollback");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    session.transcribe();
    session.keep_audio(true);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE]);
    let old = session
        .transcript()
        .replace(&format!("{BUDGET}\n"), "")
        .replace("00:05.000 - 00:09.500", "00:00.000 - 00:04.500");
    fs::write(session.path.join("transcript.md"), old).unwrap();
    let lines = session.transcribe();
    let doubled = lines.iter().filter(|line| line.contains("Warehouse"));
    assert_eq!(doubled.count(), 1, "{lines:#?}");
}

/// Review, medium. Take 2 could not be read at first. Its lines are out of
/// order, or the user is told where they are.
#[test]
fn review_medium_a_take_read_later_is_in_order_or_named() {
    let session = Session::new("read-later");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    take(&session, 3, &["Renewal is signed on Friday"], &[]);
    let second = session.path.join("audio/mic-002.m4a");
    let words = fs::read(&second).unwrap();
    fs::write(&second, "x".repeat(100)).unwrap();
    session.transcribe();
    fs::write(&second, words).unwrap();
    let said = session.transcribe_with(&[]);
    let at = |words: &str| {
        let lines = session.lines();
        lines.iter().position(|line| line.contains(words)).unwrap()
    };
    let is_in_order = at("Budget") < at("Warehouse") && at("Warehouse") < at("Renewal");
    assert!(
        is_in_order || said.contains("mic-002.m4a"),
        "{:#?}\n{said}",
        session.lines()
    );
}

/// Review 7. The user removes a line by hand. Its audio is then the only place
/// with the words, and a run that reads only the other track deletes it.
#[test]
fn review_7_words_removed_by_hand_keep_their_audio() {
    let session = Session::new("removed-by-hand");
    session.keep_audio(true);
    take(&session, 1, &["Budget is the first topic today"], &[]);
    assert_eq!(session.transcribe(), [BUDGET]);
    let edited = session.transcript().replace(&format!("{BUDGET}\n"), "");
    fs::write(session.path.join("transcript.md"), edited).unwrap();

    session.keep_audio(false);
    take(&session, 2, &[], &["Shipping moves into March"]);
    let output = session
        .transcribe_command()
        .args(["--track", "call"])
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(
        session.has_audio("mic-001.m4a") || session.still_has("Budget is the first topic"),
        "{}",
        output_text(&output)
    );
}

/// A heading between two lines is not the end of the conversation.
#[test]
fn lines_under_a_heading_typed_by_hand_stay() {
    let (session, earlier) = Session::two_takes_without_audio("typed-heading", true);
    let typed = session
        .transcript()
        .replace(&earlier[2], &format!("## Pricing\n\n{}", earlier[2]));
    fs::write(session.path.join("transcript.md"), typed).unwrap();
    take(&session, 3, &["Renewal is signed on Friday"], &[]);
    assert_eq!(session.transcribe()[..5], earlier);
    assert!(session.transcript().contains("\n## Pricing\n"));
}

/// Take 2 gives nothing to read, and the audio of the call is gone.
#[test]
fn a_take_without_readable_audio_does_not_drop_older_lines() {
    let session = Session::new("nothing-to-read");
    session.keep_audio(true);
    let call = ["~", "Shipping moves into March"];
    take(&session, 1, &["Budget is the first topic today"], &call);
    let expected = session.transcribe();
    assert_eq!(expected.len(), 2);
    session.delete_audio("call-001.m4a");
    take(&session, 2, &["~"], &[]);
    fs::write(session.path.join("audio/mic-002.m4a"), "x".repeat(100)).unwrap();
    for _ in 0..3 {
        assert_eq!(session.transcribe(), expected);
    }
}

/// `mic.m4a` has another join of the same audio, as from another ffmpeg.
#[test]
fn a_joined_copy_that_recall_does_not_know_is_not_read_as_new_audio() {
    let session = three_takes("unknown-joined-copy");
    let alias = session.path.join("audio/mic.m4a");
    let mut other = fs::read(&alias).unwrap();
    other.extend(b"another ffmpeg\n");
    fs::write(&alias, &other).unwrap();
    let said = session.transcribe_with(&[]);
    assert!(said.contains("audio/mic-earlier-1.m4a"), "{said}");
    let set_aside = session.path.join("audio/mic-earlier-1.m4a");
    assert_eq!(fs::read(set_aside).unwrap(), other);
    session.keep_audio(false);
    session.transcribe();
    assert_eq!(session.audio_files(), ["mic-earlier-1.m4a"]);
    take(&session, 4, &[], &["Parking permits expire soon"]);
    let lines = session.transcribe();
    assert_eq!(lines[..3], [BUDGET, WAREHOUSE, RENEWAL]);
    assert_eq!(lines.len(), 4);
}

/// The listener's file of take 1 has no words and stays. Without start times
/// it must not push the mic of take 2 behind the call.
#[test]
fn both_tracks_of_a_new_take_start_together_after_a_file_that_stayed() {
    let session = Session::new("level-tracks");
    session.add_take(
        1,
        &["~", "~", "~"],
        &["Shipping moves into March", "~", "~"],
        false,
    );
    assert_eq!(session.transcribe().len(), 1);
    assert_eq!(session.audio_files(), ["mic-001.m4a"]);
    let mic = ["Budget is the first topic today"];
    let call = ["~", "Parking permits expire soon"];
    session.add_take(2, &mic, &call, false);
    assert_eq!(
        session.transcribe()[1..],
        [
            "- [00:15.000 - 00:19.500] **mic:** Budget is the first topic today",
            "- [00:20.000 - 00:24.500] **call:** Parking permits expire soon",
        ]
    );
}

/// Version 0.7.19 kept words that its cleanup dropped only in the debug output.
#[test]
fn the_debug_output_of_an_older_version_is_kept() {
    let session = session_of_0_7_19("older-debug");
    session.delete_audio("mic-001.m4a");
    let debug = session.path.join(".recall/transcription");
    fs::create_dir_all(&debug).unwrap();
    fs::write(debug.join("raw-tracks.md"), "Yes, we approve\n").unwrap();
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    session.transcribe();
    assert!(session.still_has("Yes, we approve"));
}

/// Second review, 3. Every step on the way to the recognizer counts, and a
/// fifth of a second can hold a word.
#[test]
fn audio_stays_when_the_recognizer_did_not_get_all_of_it() {
    for fault in [
        "normalize error",
        "normalize 200",
        "join error",
        "join 200",
        "chunk error",
        "chunk 200",
    ] {
        let session = Session::new("lost-sound");
        take(&session, 1, &["Budget is the first topic today"], &[]);
        take(&session, 2, &["Warehouse keys are with Dana"], &[]);
        let said = session.transcribe_with(&[("FAKE_FAULT", fault)]);
        for name in ["mic-001.m4a", "mic-002.m4a"] {
            assert!(session.has_audio(name), "{fault}: {said}");
        }
        assert!(said.contains("have reached the recognizer"), "{said}");
        assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE], "{fault}");
        assert!(session.audio_files().is_empty(), "{fault}");
    }
}

/// Second review, 1. Whisper writes two lines and then fails. Its second try
/// succeeds with one line.
#[test]
fn what_a_failed_try_of_the_recognizer_heard_is_kept() {
    let session = Session::new("second-try");
    let words = [
        "Budget is the first topic today",
        "Warehouse keys are with Dana",
    ];
    take(&session, 1, &words, &[]);
    let said = session.transcribe_with(&[("FAKE_RETRY_MISSES", "Warehouse")]);
    assert_eq!(session.lines(), [BUDGET], "{said}");
    assert!(session.still_has("Warehouse keys"), "{said}");

    // Also when the second try gives nothing new.
    let session = Session::new("second-try-again");
    session.keep_audio(true);
    take(&session, 1, &words, &[]);
    let settings = ("FAKE_WHISPER_MISSES", "Warehouse");
    for _ in 0..2 {
        session.transcribe_with(&[settings, ("FAKE_RETRY_MISSES", "Warehouse")]);
    }
    session.transcribe_with(&[("FAKE_RETRY_MISSES", "Warehouse")]);
    assert_eq!(session.lines(), [BUDGET]);
    assert!(session.still_has("Warehouse keys"));
}

/// Second review, 2. The user starts fresh, as the docs say, with a session
/// whose words are partly only in the hidden files of an older version.
#[test]
fn starting_fresh_keeps_the_hidden_text_of_an_older_version() {
    let session = session_of_0_7_19("start-fresh");
    session.delete_audio("mic-001.m4a");
    let debug = session.path.join(".recall/transcription");
    let chunks = session.path.join(".recall/work/transcription/mic-chunks");
    for folder in [&debug, &chunks] {
        fs::create_dir_all(folder).unwrap();
    }
    fs::write(debug.join("raw-tracks.md"), "Yes, we approve\n").unwrap();
    fs::write(chunks.join("chunk-00000.txt"), "No, not that one\n").unwrap();
    fs::write(chunks.join("chunk-00000.wav"), "old working audio").unwrap();
    fs::rename(
        session.path.join("transcript.md"),
        session.path.join("before.md"),
    )
    .unwrap();
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    let output = session
        .transcribe_command()
        .arg("--keep-wav")
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", output_text(&output));
    assert!(session.still_has("Yes, we approve"));
    assert!(session.still_has("No, not that one"));
    assert!(!session.still_has("old working audio"));
    assert!(chunks.join("chunk-00000.wav").exists());
    assert!(!chunks.join("chunk-00000.txt").exists());
}

/// The same rule for the files of this version.
#[test]
fn a_run_keeps_the_debug_output_of_the_one_before() {
    let session = three_takes("debug-output");
    let notes = session.path.join(".recall/transcription/raw-tracks.md");
    fs::write(&notes, "Typed into the debug output\n").unwrap();
    session.transcribe();
    take(&session, 4, &["Parking permits expire soon"], &[]);
    session.transcribe();
    assert!(fs::read_to_string(&notes).unwrap().contains("Parking"));
    assert!(session.still_has("Typed into the debug output"));
}

/// Third review, 1. Recall can move the old debug output and not look into it.
/// That is no reason to take the run's folder for an empty one.
#[test]
fn a_folder_that_cannot_be_read_does_not_cost_the_history() {
    let session = Session::new("unreadable-folder");
    session.keep_audio(true);
    take(&session, 1, &["Budget is the first topic today"], &[]);
    session.transcribe();
    let before = session.transcript();
    let set_mode = |folder: &PathBuf, mode| {
        fs::set_permissions(folder, fs::Permissions::from_mode(mode)).unwrap();
    };
    set_mode(&session.path.join(".recall/transcription"), 0o300);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    session.keep_audio(false);
    let said = session.transcribe_with(&[]);
    let run = session.history().join("0002");
    set_mode(&run.join("older-debug"), 0o700);
    assert_eq!(
        fs::read_to_string(run.join("replaced.md")).unwrap(),
        before,
        "{said}"
    );
    assert!(run.join("record.json").exists());
    assert!(session.still_has("Warehouse keys"));
}

/// Third review, 2. The joined copy of the last run is the only good one: the
/// new join fails, and `mic-001.m4a` is replaced while the recognizer runs.
#[test]
fn an_old_joined_copy_stays_when_the_new_one_is_not_whole() {
    let session = Session::new("failed-join");
    session.keep_audio(true);
    let unheard = "~ The safe code is on the blue card";
    take(
        &session,
        1,
        &["Budget is the first topic today", unheard],
        &[],
    );
    session.transcribe();
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    let old = fs::read(session.path.join("audio/mic.m4a")).unwrap();
    let said = session.transcribe_with(&[("FAKE_JOIN_DROPS", "1")]);
    assert!(said.contains("audio/mic.m4a was not brought up"), "{said}");
    assert_eq!(fs::read(session.path.join("audio/mic.m4a")).unwrap(), old);

    let first = session.path.join("audio/mic-001.m4a");
    let other = session.root.join("other.m4a");
    fs::write(&other, format!("say Something else\n{}\n", "-".repeat(64))).unwrap();
    let replace = format!("cp '{}' '{}'", other.display(), first.display());
    let settings = [
        ("FAKE_JOIN_DROPS", "1"),
        ("DURING_TRANSCRIPTION", replace.as_str()),
    ];
    let said = session.transcribe_with(&settings);
    let has_phrase = |name: &String| {
        fs::read_to_string(session.path.join("audio").join(name))
            .unwrap()
            .contains("safe code")
    };
    let with_phrase: Vec<String> = session
        .audio_files()
        .into_iter()
        .filter(has_phrase)
        .collect();
    assert!(!with_phrase.is_empty(), "{said}");
    assert!(
        said.contains(&format!("audio/{}", with_phrase[0])),
        "{said}"
    );
}

/// The new join is good, but a file that is in the old one went meanwhile.
#[test]
fn an_old_joined_copy_stays_when_a_file_in_it_is_gone() {
    let session = three_takes("source-gone");
    take(&session, 4, &["Parking permits expire soon"], &[]);
    let first = session.path.join("audio/mic-001.m4a");
    let old = fs::read(session.path.join("audio/mic.m4a")).unwrap();
    let remove = format!("rm -f '{}'", first.display());
    let said = session.transcribe_with(&[("DURING_TRANSCRIPTION", &remove)]);
    assert!(said.contains("audio/mic-earlier-1.m4a"), "{said}");
    let earlier = session.path.join("audio/mic-earlier-1.m4a");
    assert_eq!(fs::read(earlier).unwrap(), old);
}

/// Third review, 4. Only the joined copy went, and both takes are still there.
#[test]
fn a_message_does_not_call_a_copy_the_audio() {
    let session = Session::new("only-the-copy");
    session.keep_audio(true);
    take(&session, 1, &["Budget is the first topic today"], &[]);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    session.transcribe();
    session.keep_audio(false);
    let said = session.transcribe_with(&[("FAKE_FAULT", "chunk error")]);
    assert_eq!(session.audio_files(), ["mic-001.m4a", "mic-002.m4a"]);
    assert!(said.contains("Removed only mic.m4a"), "{said}");
    assert!(!said.contains("Audio discarded"), "{said}");
}

/// Second review, 4. The recognizer gives the only line of five seconds of
/// audio a time that is not in it. One second after the end is rounding.
#[test]
fn a_line_outside_of_the_audio_is_no_reason_to_delete_it() {
    for (late_by, goes) in [("1", true), ("2", false), ("3600", false)] {
        let session = Session::new("late-line");
        take(&session, 1, &["Budget is the first topic today"], &[]);
        let said = session.transcribe_with(&[("FAKE_WHISPER_LATE", late_by)]);
        assert!(session.transcript().contains("Budget is"));
        assert_eq!(session.audio_files().is_empty(), goes, "{late_by}: {said}");
    }
}

/// Second review, 5. What the recognizer gave for the call disappears while it
/// listens to the mic.
#[test]
fn audio_stays_when_its_saved_words_disappear_during_the_run() {
    let session = Session::new("saved-words-gone");
    let call = ["~", "Shipping moves into March"];
    take(&session, 1, &["Budget is the first topic today"], &call);
    let history = session.history();
    let remove = format!(
        "find '{}' -path '*/heard/call/*' -type f -delete",
        history.display()
    );
    let said = session.transcribe_with(&[("DURING_TRANSCRIPTION", &remove)]);
    assert_eq!(session.lines().len(), 2);
    assert!(session.has_audio("call-001.m4a"), "{said}");
    assert!(!session.has_audio("mic-001.m4a"), "{said}");
    assert!(said.contains("missing or changed"), "{said}");
}

/// Second review, 9. The messages name what is there.
#[test]
fn messages_name_the_files_as_they_are() {
    let session = Session::new("true-messages");
    take(&session, 1, &["Budget is the first topic today"], &[]);
    session.transcribe();
    session.keep_audio(true);
    take(&session, 2, &["Warehouse keys are with Dana"], &[]);
    session.transcribe();
    take(&session, 3, &["Renewal is signed on Friday"], &[]);
    fs::write(session.path.join("audio/mic-003.m4a"), "x".repeat(100)).unwrap();
    let said = session.transcribe_with(&[]);
    assert!(said.contains("could not read mic-003.m4a"), "{said}");
    assert!(!said.contains("all the audio that is left"), "{said}");
    assert!(said.contains("audio that Recall can read"), "{said}");

    session.keep_audio(false);
    let said = session.transcribe_with(&[("RECALL_TEST_STEP", "fail hold")]);
    assert!(said.contains(" .removing-mic-002.m4a ("), "{said}");
    assert!(session.has_audio(".removing-mic-002.m4a"));
}

/// The limit of the promise. The recognizer skips a sentence and gives no sign,
/// so no rule can see it. docs/TRANSCRIPTION.md says so.
#[test]
fn a_sentence_the_recognizer_skips_without_a_sign_goes_with_its_audio() {
    let session = Session::new("known-limit");
    take(
        &session,
        1,
        &[
            "Budget is the first topic today",
            "~ Warehouse keys are with Dana",
        ],
        &[],
    );
    assert_eq!(session.transcribe(), [BUDGET]);
    assert!(session.audio_files().is_empty());
    assert!(!session.still_has("Warehouse keys"));
}

#[test]
fn audio_with_no_sound_in_it_may_go_and_audio_with_sound_stays() {
    let session = Session::new("zeros");
    take(&session, 1, &["Budget is the first topic today"], &["="]);
    assert_eq!(session.transcribe(), [BUDGET]);
    assert!(session.audio_files().is_empty());
}

#[test]
fn a_second_run_with_the_same_result_adds_nothing() {
    let session = three_takes("same-again");
    let before = session.snapshot();
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE, RENEWAL]);
    let after = session.snapshot();
    let names = |files: &[(PathBuf, Vec<u8>)]| -> Vec<PathBuf> {
        files.iter().map(|(path, _)| path.clone()).collect()
    };
    assert_eq!(names(&before), names(&after));
    assert!(before == after, "a file changed");
}

/// The saved words are gone and the audio is not. The same result is then not
/// "nothing new".
#[test]
fn audio_goes_only_once_its_words_are_saved_again() {
    let session = three_takes("no-saved-words");
    fs::remove_dir_all(session.history().join("0001/heard")).unwrap();
    session.keep_audio(false);
    assert_eq!(session.transcribe(), [BUDGET, WAREHOUSE, RENEWAL]);
    assert!(session.audio_files().is_empty());
    assert!(session.still_has("Warehouse"));
}

/// Recall is stopped at each step, as by a power cut, and started twice.
#[test]
fn a_stop_at_any_step_loses_nothing() {
    for step in ["heard", "record", "swap", "pointer", "hold"] {
        let session = Session::new(&format!("stop-{step}"));
        take(&session, 1, &["Budget is the first topic today"], &[]);
        assert_eq!(session.transcribe(), [BUDGET], "{step}");
        assert!(session.audio_files().is_empty());
        take(
            &session,
            2,
            &["Warehouse keys are with Dana"],
            &["Shipping moves into March"],
        );

        let output = session
            .transcribe_command()
            .env("RECALL_TEST_STEP", format!("stop {step}"))
            .output()
            .unwrap();
        assert!(!output.status.success(), "{step}");
        for words in ["Budget is", "Warehouse keys", "Shipping moves"] {
            assert!(session.still_has(words), "{step}: {words}");
        }
        let held = fs::read_dir(session.path.join("audio")).unwrap().count();
        assert!(held >= 2, "{step}: a stop must come before audio goes");

        let expected = [
            BUDGET,
            "- [00:05.000 - 00:09.500] **call:** Shipping moves into March",
            WAREHOUSE,
        ];
        for restart in 1..=2 {
            let has_audio = !session.audio_files().is_empty();
            let output = session.transcribe_command().output().unwrap();
            let said = output_text(&output);
            // Without audio there is nothing to do, and Recall says so.
            assert_eq!(output.status.success(), has_audio, "{step}: {said}");
            assert_eq!(session.lines(), expected, "{step}, restart {restart}");
            if step == "swap" && restart == 1 {
                assert!(said.contains("stopped"), "{said}");
                assert!(session.has_audio("mic-002.m4a"), "{said}");
            }
            session.assert_nothing_is_left_over();
        }
        assert!(session.audio_files().is_empty(), "{step}");
        assert!(!session.path.join("transcript-earlier-1.md").exists());
    }
}
