use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use proptest::prelude::*;
use proptest::test_runner::FileFailurePersistence;

use crate::audio::{
    acquire_capture_lock, copy_take1_aliases, discover_track_segments, ffmpeg_concat_list,
    read_capture_progress, write_capture_progress, AudioTrack, CaptureProgress,
};
use crate::citations::{format_time, parse_time, timed_lines, trace, Source};
use crate::session::{
    append_session_marker, append_session_note, list_sessions, session_entries, start_session,
    ConsentMode, StartOptions,
};
use crate::timeline::{part_record_path, part_start_ns, place, Gap, Part};

static SCRATCH: AtomicU64 = AtomicU64::new(0);

fn prop_cases(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        failure_persistence: Some(Box::new(FileFailurePersistence::Off)),
        ..ProptestConfig::default()
    }
}

struct Scratch(PathBuf);

impl Scratch {
    fn new(label: &str) -> Self {
        let n = SCRATCH.fetch_add(1, Ordering::Relaxed);
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or(0);
        let path = std::env::temp_dir().join(format!(
            "recall-prop-extra-{label}-{n}-{nanos}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn host_ns(ms: u64) -> u64 {
    1_000_000_000_000 + ms * 1_000_000
}

fn names(paths: &[PathBuf]) -> Vec<String> {
    paths
        .iter()
        .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        .collect()
}

/// `0 <= transcribed_take <= completed_take <= take_count`.
fn capture_progress_counts() -> impl Strategy<Value = (u32, u32, u32)> {
    (0u32..40).prop_flat_map(|take_count| {
        (0..=take_count).prop_flat_map(move |completed_take| {
            (0..=completed_take)
                .prop_map(move |transcribed_take| (take_count, completed_take, transcribed_take))
        })
    })
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn the_writer_keeps_the_last_capture_progress(
        (take_count, completed_take, transcribed_take) in capture_progress_counts(),
        elapsed_ms in 0u64..500_000,
        later_elapsed in 0u64..500_000,
    ) {
        let scratch = Scratch::new("progress");
        let first = CaptureProgress {
            take_count,
            completed_take,
            elapsed_ms,
            transcribed_take,
        };
        write_capture_progress(&scratch.0, first).unwrap();
        prop_assert_eq!(read_capture_progress(&scratch.0), first);
        prop_assert_eq!(first.take_in_progress(), take_count > completed_take);

        let second = CaptureProgress {
            elapsed_ms: later_elapsed,
            ..first
        };
        write_capture_progress(&scratch.0, second).unwrap();
        prop_assert_eq!(read_capture_progress(&scratch.0), second);
    }
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn take_and_part_names_round_trip_and_skip_the_alias(
        take in 1u32..1000,
        part in 1u32..250,
        later_part in 1u32..250,
    ) {
        let part_name = AudioTrack::Mic.part_segment_name(take, part);
        let later_name = AudioTrack::Mic.part_segment_name(take, later_part);
        prop_assert!(part_name != AudioTrack::Mic.alias_name());
        prop_assert!(part_name != "mic.m4a");
        let prefix = format!("mic-{take:03}");
        prop_assert!(part_name.starts_with(&prefix), "{part_name}");
        if part <= 1 {
            let expected = format!("mic-{take:03}.m4a");
            prop_assert!(part_name == expected);
        } else {
            let suffix = format!("-part-{part:02}.m4a");
            prop_assert!(part_name.ends_with(&suffix), "{part_name}");
        }
        if part != later_part && part > 1 && later_part > 1 {
            prop_assert!(part_name != later_name);
        }

        let scratch = Scratch::new("segments");
        let audio = scratch.0.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join(&part_name), b"part").unwrap();
        fs::write(audio.join("mic.m4a"), b"alias").unwrap();
        fs::write(audio.join(format!("call-{take:03}.m4a")), b"call").unwrap();
        let found = names(&discover_track_segments(&scratch.0, AudioTrack::Mic, None));
        prop_assert!(found == vec![part_name]);
        prop_assert!(!found.iter().any(|name| name == "mic.m4a"));
    }
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn parts_past_99_sort_by_number_not_by_spelling(
        low in 20u32..99,
        high in 100u32..400,
    ) {
        let low_name = AudioTrack::Call.part_segment_name(1, low);
        let high_name = AudioTrack::Call.part_segment_name(1, high);
        let twenty = AudioTrack::Call.part_segment_name(1, 20);
        let hundred = AudioTrack::Call.part_segment_name(1, 100);
        prop_assert!(twenty.as_str() > hundred.as_str(), "{twenty} vs {hundred}");

        let scratch = Scratch::new("order");
        let audio = scratch.0.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join(&high_name), b"high").unwrap();
        fs::write(audio.join(&low_name), b"low").unwrap();
        prop_assert_eq!(
            names(&discover_track_segments(&scratch.0, AudioTrack::Call, None)),
            vec![low_name, high_name]
        );
    }
}

#[test]
fn take_1000_is_outside_the_three_digit_segment_width() {
    let scratch = Scratch::new("take1000");
    let audio = scratch.0.join("audio");
    fs::create_dir_all(&audio).unwrap();
    let name = AudioTrack::Mic.part_segment_name(1000, 1);
    assert_eq!(name, "mic-1000.m4a");
    fs::write(audio.join(&name), b"wide").unwrap();
    assert!(
        discover_track_segments(&scratch.0, AudioTrack::Mic, None).is_empty(),
        "a four-digit take is not a segment"
    );
}

#[test]
fn part_zero_reuses_the_part_one_file_name() {
    assert_eq!(
        AudioTrack::Mic.part_segment_name(1, 0),
        AudioTrack::Mic.part_segment_name(1, 1)
    );
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn timeline_gaps_stay_monotonic_when_later_parts_start_after_earlier_ones(
        d1 in 500u64..8_000,
        gap in 0u64..4_000,
        d2 in 500u64..8_000,
    ) {
        let mic = vec![
            Part { take: 1, start_ns: Some(host_ns(0)), duration_ms: d1 },
            Part { take: 1, start_ns: Some(host_ns(d1 + gap)), duration_ms: d2 },
        ];
        let call = vec![Part {
            take: 1,
            start_ns: Some(host_ns(0)),
            duration_ms: d1 + gap + d2,
        }];
        let placements = place(&[mic, call]).unwrap();
        prop_assert_eq!(placements[0].offset_ms, 0);
        prop_assert_eq!(placements[1].offset_ms, 0);
        prop_assert!(placements[1].gaps.is_empty());
        let expected_gaps = vec![Gap {
            at_ms: d1,
            len_ms: gap,
        }];
        prop_assert!(placements[0].gaps == expected_gaps);
        let after = d1 + gap + 25;
        prop_assert_eq!(placements[0].unaligned_ms(after), d1 + 25);
        prop_assert!(placements[0].unaligned_ms(after) <= after);
    }
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn a_part_that_starts_before_the_previous_one_ends_is_rejected(
        d1 in 400u64..8_000,
        overlap in 0u64..2_000,
    ) {
        prop_assume!(overlap < d1);
        let parts = vec![
            Part { take: 1, start_ns: Some(host_ns(0)), duration_ms: d1 },
            Part { take: 1, start_ns: Some(host_ns(d1 - overlap)), duration_ms: 1_000 },
        ];
        if overlap > 250 {
            prop_assert!(place(&[parts]).is_err());
        } else {
            prop_assert!(place(&[parts]).is_ok());
        }
    }
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn a_host_time_round_trips_and_a_missing_record_has_none(
        host_time_ns in 1u64..u64::MAX / 2,
    ) {
        let scratch = Scratch::new("host");
        let audio = scratch.0.join("audio").join("mic-001-part-02.m4a");
        fs::create_dir_all(audio.parent().unwrap()).unwrap();
        fs::write(&audio, b"audio").unwrap();
        prop_assert_eq!(part_start_ns(&audio), None);
        let record = part_record_path(&audio).unwrap();
        fs::create_dir_all(record.parent().unwrap()).unwrap();
        fs::write(&record, format!(r#"{{"host_time_ns":{host_time_ns}}}"#)).unwrap();
        prop_assert_eq!(part_start_ns(&audio), Some(host_time_ns));
        prop_assert_eq!(part_start_ns(Path::new("audio/mic.m4a")), None);
    }
}

proptest! {
    #![proptest_config(prop_cases(4))]
    #[test]
    fn a_new_session_publishes_no_mic_or_call_audio(title in "[a-z]{3,10}") {
        let scratch = Scratch::new("session");
        let session = start_session(&StartOptions {
            title,
            consent: ConsentMode::Noted,
            storage_dir: scratch.0.clone(),
            timezone: "UTC".to_string(),
        })
        .unwrap();
        prop_assert!(session.path.join("audio").is_dir());
        prop_assert!(!session.path.join("audio/mic.m4a").exists());
        prop_assert!(!session.path.join("audio/call.m4a").exists());
        prop_assert!(session.path.join("meeting.md").is_file());

        let take1 = session.path.join("audio/mic-001.m4a");
        fs::write(&take1, b"mic").unwrap();
        copy_take1_aliases(&session.path).unwrap();
        prop_assert_eq!(fs::read(session.path.join("audio/mic.m4a")).unwrap(), b"mic");
        prop_assert!(!session.path.join("audio/call.m4a").exists());
    }
}

proptest! {
    #![proptest_config(prop_cases(4))]
    #[test]
    fn notes_and_markers_stay_in_append_order(
        first in "[a-z][a-z ]{0,12}",
        second in "[a-z][a-z ]{0,12}",
    ) {
        let first = first.trim();
        let second = second.trim();
        prop_assume!(!first.is_empty() && !second.is_empty());
        let first_note = format!("one {first}");
        let second_note = format!("two {second}");
        let scratch = Scratch::new("notes");
        let session = start_session(&StartOptions {
            title: "notes".to_string(),
            consent: ConsentMode::Verbal,
            storage_dir: scratch.0.clone(),
            timezone: "UTC".to_string(),
        })
        .unwrap();
        append_session_note(&session.path, "00:01", "   ").unwrap();
        append_session_note(&session.path, "00:01", &first_note).unwrap();
        append_session_marker(&session.path, "00:02").unwrap();
        append_session_note(&session.path, "00:03", &second_note).unwrap();

        let notes = session_entries(&session.path.join(".recall/notes.md")).unwrap();
        prop_assert_eq!(notes.len(), 2);
        prop_assert!(notes[0].contains(&first_note), "{notes:?}");
        prop_assert!(notes[1].contains(&second_note), "{notes:?}");
        let markers = session_entries(&session.path.join(".recall/markers.md")).unwrap();
        prop_assert_eq!(markers, vec!["- `00:02` Marker".to_string()]);
        let meeting = fs::read_to_string(session.path.join("meeting.md")).unwrap();
        let first_at = meeting.find(&first_note).unwrap();
        let second_at = meeting.find(&second_note).unwrap();
        prop_assert!(first_at < second_at, "{meeting}");
    }
}

proptest! {
    #![proptest_config(prop_cases(6))]
    #[test]
    fn newer_sessions_list_first(older in 10u64..1_000_000, delta in 1u64..10_000) {
        let scratch = Scratch::new("list");
        let write = |name: &str, created: u64| {
            let dir = scratch.0.join(name);
            fs::create_dir_all(dir.join(".recall")).unwrap();
            fs::write(
                dir.join(".recall/metadata.json"),
                format!(r#"{{"created_at_unix":{created}}}"#),
            )
            .unwrap();
        };
        write("a-oldest", older);
        write("z-middle", older + delta);
        write("m-newest", older + delta + delta);
        let listed = list_sessions(&scratch.0).unwrap();
        let folders: Vec<_> = listed
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        prop_assert_eq!(
            folders,
            vec![
                "m-newest".to_string(),
                "z-middle".to_string(),
                "a-oldest".to_string()
            ]
        );
    }
}

proptest! {
    #![proptest_config(prop_cases(16))]
    #[test]
    fn a_formatted_note_time_parses_back_to_that_second(ms in 0u64..86_400_000) {
        let shown = format_time(ms);
        prop_assert_eq!(parse_time(&shown), Some(ms / 1000 * 1000));
        prop_assert!(parse_time("no time").is_none());
    }
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn timed_lines_keep_source_order_and_a_time_traces_that_line(
        first_s in 0u64..120,
        gap_s in 1u64..30,
        speaker in "(mic|call)",
    ) {
        let start = first_s * 1000;
        let end = start + 1000;
        let next = end + gap_s * 1000;
        let transcript = format!(
            "- [{start_txt} - {end_txt}] **{speaker}:** alpha beta gamma delta\n\
             - [{next_txt} - {next_end}] **call:** omega\n",
            start_txt = format_time(start),
            end_txt = format_time(end),
            next_txt = format_time(next),
            next_end = format_time(next + 1000),
        );
        let lines = timed_lines(&transcript);
        prop_assert_eq!(lines.len(), 2);
        prop_assert!(lines[0].start_ms <= lines[0].end_ms);
        prop_assert!(lines[0].start_ms < lines[1].start_ms);
        prop_assert_eq!(&lines[0].speaker, &speaker);
        match trace(&lines, Some(&format_time(start)), None) {
            Source::Traced {
                start_ms,
                speaker: traced_speaker,
                ..
            } => {
                prop_assert_eq!(start_ms, lines[0].start_ms);
                prop_assert_eq!(traced_speaker, speaker);
            }
            other => prop_assert!(false, "{other:?}"),
        }
    }
}

proptest! {
    #![proptest_config(prop_cases(8))]
    #[test]
    fn the_concat_list_quotes_each_segment_once(leaf in "[a-z]{1,8}", quote in proptest::bool::ANY) {
        let name = if quote {
            format!("{leaf}'x.m4a")
        } else {
            format!("{leaf}.m4a")
        };
        let listed = ffmpeg_concat_list(&[PathBuf::from(format!("/recall-prop/{name}"))]);
        let lines: Vec<_> = listed.lines().collect();
        prop_assert_eq!(lines.len(), 1);
        prop_assert!(lines[0].starts_with("file '"), "{listed}");
        prop_assert!(lines[0].ends_with('\''), "{listed}");
        let token = format!("recall-prop/{leaf}");
        let hits = listed.matches(&token).count();
        prop_assert!(hits == 1, "{listed}");
        if quote {
            prop_assert!(listed.contains(r"'\''"), "{listed}");
        }
    }
}

#[test]
fn a_live_capture_lock_rejects_a_second_holder() {
    let scratch = Scratch::new("lock");
    let first = acquire_capture_lock(&scratch.0).unwrap();
    let second = acquire_capture_lock(&scratch.0);
    assert!(second.is_err());
    drop(first);
    let third = acquire_capture_lock(&scratch.0);
    assert!(third.is_ok());
}
