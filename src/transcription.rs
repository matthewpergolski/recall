use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::audio::{
    audio_dir, audio_duration_ms, audio_segment_is_readable, concat_audio_segments_with_gaps,
    converts_without_error, decode_to_the_end, discard_transcribed_audio, discover_track_segments,
    generation_is_current, lock_session, mark_audio_transcribed, read_capture_progress,
    refresh_track_alias, segment_take_index, wav_sound, AudioTrack, Decoded, SessionLock, Sound,
};
use crate::audio_removal::{audio_files, clean_up_after_a_stop, remove};
use crate::capture_sources::helper_binary;
use crate::history::{
    check_value, confirm, file_check, publish, save_visible_copy, visible_copies, FileRecord,
    Heard, JoinedCopy, Record, Run, SavedFile, Transcript,
};
use crate::kept_transcript::{merge, AudioFile, KeptTranscript, NewLine};
use crate::loudness::{follow, left_over_share, Loudness, Rise, NEAR_LAG_MS, WIDE_LAG_MS};
use crate::old_transcript::EARLIER_NOTE_START;
use crate::replace_file::{is_side_file, move_to_free_name};
use crate::session::{
    mark_transcript_ready, read_session_title, resolve_named_or_latest, transcription_dir,
    transcription_work_dir,
};
use crate::timeline::{part_start_ns, place, Part, TrackPlacement};

pub const TRANSCRIPTION_CHUNK_SECONDS: u64 = 600;
pub const DEFAULT_PARAKEET_BIN: &str = "parakeet-mlx";
pub const DEFAULT_PARAKEET_MODEL: &str = "mlx-community/parakeet-tdt-0.6b-v3";
pub const PARAKEET_TDT_V3_EXPECTED_BYTES: u64 = 1_200_000_000;
pub const PARAKEET_CHUNK_SECONDS: u64 = 120;
pub const PARAKEET_OVERLAP_SECONDS: u64 = 15;
pub const PARAKEET_INSTALL_HINT: &str =
    "Install with `uv tool install parakeet-mlx`. Whisper fallback: --engine whisper";
pub const APPLE_SPEECH_HINT: &str =
    "Apple SpeechAnalyzer needs macOS 26+ and an on-device speech model. Fallback: --engine parakeet";
pub const APPLE_SPEECH_MODEL_LABEL: &str = "SpeechAnalyzer";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptionEngine {
    Apple,
    Whisper,
    Parakeet,
}

impl Default for TranscriptionEngine {
    fn default() -> Self {
        default_transcription_engine()
    }
}

pub fn default_transcription_engine() -> TranscriptionEngine {
    if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
        TranscriptionEngine::Apple
    } else {
        TranscriptionEngine::Whisper
    }
}

impl TranscriptionEngine {
    pub fn parse(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "apple" => Some(Self::Apple),
            "whisper" => Some(Self::Whisper),
            "parakeet" => Some(Self::Parakeet),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Apple => "apple",
            Self::Whisper => "whisper",
            Self::Parakeet => "parakeet",
        }
    }

    fn display_name(self) -> &'static str {
        match self {
            Self::Apple => "Apple Speech",
            Self::Whisper => "Whisper",
            Self::Parakeet => "Parakeet",
        }
    }
}

pub fn engine_status_parts(
    engine: TranscriptionEngine,
    parakeet_model: Option<&str>,
    whisper_model: Option<&Path>,
) -> (String, String) {
    let model = match engine {
        TranscriptionEngine::Apple => APPLE_SPEECH_MODEL_LABEL.to_string(),
        TranscriptionEngine::Parakeet => {
            let env_model = env_parakeet_model();
            short_model_label(&resolve_parakeet_model_id(
                parakeet_model,
                env_model.as_deref(),
            ))
        }
        TranscriptionEngine::Whisper => whisper_model
            .and_then(|path| path.file_name())
            .and_then(|name| name.to_str())
            .map(ToString::to_string)
            .unwrap_or_else(|| "ggml (auto)".to_string()),
    };
    (engine.as_str().to_string(), model)
}

fn short_model_label(model: &str) -> String {
    model
        .rsplit(['/', '\\'])
        .next()
        .filter(|value| !value.is_empty())
        .unwrap_or(model)
        .to_string()
}

#[derive(Debug, Clone)]
pub struct TranscribeOptions {
    pub target: TranscribeTarget,
    pub track: TrackSelection,
    pub storage_dir: Option<PathBuf>,
    pub engine: TranscriptionEngine,
    pub ffmpeg_bin: Option<PathBuf>,
    pub model_path: Option<PathBuf>,
    pub whisper_bin: Option<PathBuf>,
    pub parakeet_bin: Option<PathBuf>,
    pub parakeet_model: Option<String>,
    pub parakeet_cache_dir: Option<PathBuf>,
    pub chunk_seconds: u64,
    pub keep_wav: bool,
    pub require_parakeet: bool,
    pub require_apple: bool,
    pub generation: Option<u32>,
    pub keep_audio: bool,
    /// The session is open on the screen. Its audio goes when the user leaves.
    pub session_is_open: bool,
}

#[derive(Debug, Clone)]
pub enum TranscribeTarget {
    Latest,
    Session(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackSelection {
    Both,
    Call,
    Mic,
}

#[derive(Debug, Clone)]
pub struct TranscribeResult {
    pub session_path: PathBuf,
    pub transcript_path: PathBuf,
    pub tracks: Vec<TrackResult>,
    pub published: bool,
    /// What the user has to know: text saved elsewhere, audio not deleted.
    pub notes: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TrackResult {
    pub label: &'static str,
    pub audio_path: PathBuf,
    pub text_len: usize,
    pub chunk_count: usize,
    /// No conversion on the way to the recognizer is known to have lost sound.
    pub has_all_sound: bool,
}

#[derive(Debug, Clone)]
pub enum TranscriptionProgress {
    Started {
        session_path: PathBuf,
        engine: TranscriptionEngine,
        model: String,
        note: Option<String>,
    },
    ModelDownloadStarted {
        model: String,
        cache_path: PathBuf,
        expected_bytes: u64,
    },
    ModelDownloadProgress {
        model: String,
        cache_path: PathBuf,
        downloaded_bytes: u64,
        total_bytes: u64,
        bytes_per_sec: Option<u64>,
    },
    ModelDownloadFinished {
        model: String,
        cache_path: PathBuf,
    },
    TrackStarted {
        track: &'static str,
        chunks: usize,
        elapsed_secs: u64,
    },
    ChunkStarted {
        track: &'static str,
        index: usize,
        total: usize,
        elapsed_secs: u64,
    },
    TrackFinished {
        track: &'static str,
        text_len: usize,
        chunks: usize,
        elapsed_secs: u64,
    },
    Finished {
        transcript_path: PathBuf,
        elapsed_secs: u64,
    },
}

#[derive(Debug, Clone)]
struct TranscriptSegment {
    start_ms: u64,
    end_ms: u64,
    track: &'static str,
    text: String,
}

impl TranscriptSegment {
    fn middle_ms(&self) -> u64 {
        self.start_ms.midpoint(self.end_ms)
    }
}

#[derive(Debug, Clone)]
struct AudioChunk {
    wav_path: PathBuf,
    output_base: PathBuf,
    start_ms: u64,
    sound: Sound,
}

impl TrackSelection {
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "both" => Some(Self::Both),
            "call" | "system" | "remote" => Some(Self::Call),
            "mic" | "microphone" => Some(Self::Mic),
            _ => None,
        }
    }

    fn tracks(self) -> Vec<Track> {
        match self {
            Self::Both => vec![Track::Call, Track::Mic],
            Self::Call => vec![Track::Call],
            Self::Mic => vec![Track::Mic],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Track {
    Call,
    Mic,
}

impl Track {
    fn label(self) -> &'static str {
        match self {
            Self::Call => "call",
            Self::Mic => "mic",
        }
    }

    fn file_name(self) -> &'static str {
        self.audio_track().alias_name()
    }

    fn heading(self) -> &'static str {
        match self {
            Self::Call => "Call Audio",
            Self::Mic => "Microphone",
        }
    }

    fn audio_track(self) -> AudioTrack {
        match self {
            Self::Call => AudioTrack::Call,
            Self::Mic => AudioTrack::Mic,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DoctorCheckLevel {
    Ok,
    Warn,
    Miss,
}

#[derive(Debug, Clone)]
enum AsrEngine {
    Apple {
        helper: PathBuf,
    },
    Whisper {
        bin: PathBuf,
        model: PathBuf,
        fallback_from_parakeet: bool,
        apple_fallback_reason: Option<String>,
    },
    Parakeet {
        bin: PathBuf,
        model: String,
        cache_dir: Option<PathBuf>,
        apple_fallback_reason: Option<String>,
    },
}

impl AsrEngine {
    fn kind(&self) -> TranscriptionEngine {
        match self {
            Self::Apple { .. } => TranscriptionEngine::Apple,
            Self::Whisper { .. } => TranscriptionEngine::Whisper,
            Self::Parakeet { .. } => TranscriptionEngine::Parakeet,
        }
    }

    fn model_label(&self) -> String {
        match self {
            Self::Apple { .. } => APPLE_SPEECH_MODEL_LABEL.to_string(),
            Self::Whisper { model, .. } => model.display().to_string(),
            Self::Parakeet { model, .. } => model.clone(),
        }
    }

    fn fallback_note(&self) -> Option<String> {
        match self {
            Self::Parakeet {
                apple_fallback_reason: Some(reason),
                ..
            } => Some(format!(
                "Apple SpeechAnalyzer unavailable; falling back to Parakeet. {reason}"
            )),
            Self::Whisper {
                apple_fallback_reason: Some(reason),
                fallback_from_parakeet: true,
                ..
            } => Some(format!(
                "Apple SpeechAnalyzer unavailable and Parakeet CLI missing; falling back to Whisper. {reason} {PARAKEET_INSTALL_HINT}"
            )),
            Self::Whisper {
                fallback_from_parakeet: true,
                ..
            } => Some(format!(
                "Parakeet CLI missing; falling back to Whisper. {PARAKEET_INSTALL_HINT}"
            )),
            _ => None,
        }
    }

    /// Gives the place of the files with the words.
    fn transcribe_chunk(&self, wav: &Path, output_base: &Path) -> io::Result<PathBuf> {
        match self {
            Self::Apple { helper } => run_apple_transcribe(helper, wav, output_base)
                .map_err(|error| io::Error::other(AppleTranscribeFailed(error.to_string())))?,
            Self::Whisper { bin, model, .. } => return run_whisper(bin, model, wav, output_base),
            Self::Parakeet {
                bin,
                model,
                cache_dir,
                ..
            } => {
                let output_dir = output_base.parent().unwrap_or(Path::new("."));
                run_parakeet(
                    bin,
                    model,
                    &[wav.to_path_buf()],
                    output_dir,
                    cache_dir.as_deref(),
                    |_| {},
                )?
            }
        }
        Ok(output_base.to_path_buf())
    }

    fn transcribe_track<F>(&self, chunks: &[AudioChunk], progress: F) -> io::Result<()>
    where
        F: FnMut(TranscriptionProgress),
    {
        match self {
            Self::Apple { .. } | Self::Whisper { .. } => Ok(()),
            Self::Parakeet {
                bin,
                model,
                cache_dir,
                ..
            } => {
                let Some(first) = chunks.first() else {
                    return Ok(());
                };
                let output_dir = first.output_base.parent().unwrap_or(Path::new("."));
                let wavs = chunks
                    .iter()
                    .map(|chunk| chunk.wav_path.clone())
                    .collect::<Vec<_>>();
                run_parakeet(
                    bin,
                    model,
                    &wavs,
                    output_dir,
                    cache_dir.as_deref(),
                    progress,
                )
            }
        }
    }
}

pub fn transcribe_with_progress<F>(
    options: &TranscribeOptions,
    mut progress: F,
) -> io::Result<TranscribeResult>
where
    F: FnMut(TranscriptionProgress),
{
    // Resolve once, so a retry cannot pick up a newer `latest` session.
    let options = &TranscribeOptions {
        target: TranscribeTarget::Session(resolve_session_path(options)?),
        ..options.clone()
    };
    match transcribe_with_engine(options, None, &mut progress) {
        // The default engine passed its readiness check and then failed on
        // real audio. Run again on the fallback instead of losing the transcript.
        Err(error) if apple_failure_can_fall_back(options, &error) => {
            let reason = apple_fallback_reason(&format!("It failed while transcribing: {error}"));
            match resolve_parakeet_engine(options, Some(reason)) {
                Ok(fallback) => transcribe_with_engine(options, Some(fallback), &mut progress),
                Err(_) => Err(error),
            }
        }
        result => result,
    }
}

/// An Apple engine failure while transcribing, as opposed to at the readiness check.
#[derive(Debug)]
struct AppleTranscribeFailed(String);

impl std::fmt::Display for AppleTranscribeFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for AppleTranscribeFailed {}

fn apple_failure_can_fall_back(options: &TranscribeOptions, error: &io::Error) -> bool {
    !options.require_apple
        && error
            .get_ref()
            .is_some_and(|inner| inner.is::<AppleTranscribeFailed>())
}

fn transcribe_with_engine<F>(
    options: &TranscribeOptions,
    forced_engine: Option<AsrEngine>,
    progress: &mut F,
) -> io::Result<TranscribeResult>
where
    F: FnMut(TranscriptionProgress),
{
    let started = Instant::now();
    let mut stages: Vec<(String, Duration)> = Vec::new();
    let mut stage_started = started;
    let mark_stage =
        |name: &str, stages: &mut Vec<(String, Duration)>, stage_started: &mut Instant| {
            let now = Instant::now();
            stages.push((
                name.to_string(),
                now.saturating_duration_since(*stage_started),
            ));
            *stage_started = now;
        };
    let elapsed_secs = || started.elapsed().as_secs();

    let session_path = resolve_session_path(options)?;
    if transcription_generation_is_stale(&session_path, options.generation) {
        return Ok(stale_transcribe_result(&session_path));
    }
    let ffmpeg = resolve_ffmpeg_binary(options)?;
    let engine = match forced_engine {
        Some(engine) => engine,
        None => resolve_asr_engine(options)?,
    };
    // A take that ends while this runs is not in this transcript.
    let captured = read_capture_progress(&session_path);
    let (old, run) = {
        let _lock = lock_session(&session_path)?;
        clean_up_after_a_stop(&session_path)?;
        let old = Transcript::read(&session_path)?;
        if old.was_stopped {
            confirm(&session_path, old.run)?;
        }
        (old, Run::start(&session_path)?)
    };
    let options = &TranscribeOptions {
        keep_audio: options.keep_audio || old.was_stopped,
        ..options.clone()
    };
    mark_stage("setup", &mut stages, &mut stage_started);

    let parakeet_cache_dir = match &engine {
        AsrEngine::Parakeet { cache_dir, .. } => cache_dir.clone(),
        AsrEngine::Apple { .. } | AsrEngine::Whisper { .. } => None,
    };
    let parakeet_needs_download = matches!(engine.kind(), TranscriptionEngine::Parakeet)
        && !parakeet_model_is_cached(&engine.model_label(), parakeet_cache_dir.as_deref());

    progress(TranscriptionProgress::Started {
        session_path: session_path.clone(),
        engine: engine.kind(),
        model: engine.model_label(),
        note: engine.fallback_note(),
    });
    if parakeet_needs_download {
        let model = engine.model_label();
        progress(TranscriptionProgress::ModelDownloadStarted {
            model: short_model_label(&model),
            cache_path: parakeet_model_cache_location(&model, parakeet_cache_dir.as_deref()),
            expected_bytes: expected_parakeet_model_bytes(&model),
        });
    }

    let mut sections = Vec::new();
    let mut segments = Vec::new();
    let mut track_results = Vec::new();
    let mut joined = Vec::new();
    let mut notes = Vec::new();
    if old.was_stopped {
        notes.push(
            "The last transcription was stopped before it was done. Its transcript is in place, and this transcription deletes no audio."
                .to_string(),
        );
    }

    // From here on Recall works on copies, so nothing that happens to the
    // files meanwhile can change what is read.
    let found = FoundAudio::all(&ffmpeg, &session_path, &run.work, options.generation)?;
    let there: Vec<(u32, String)> = found
        .iter()
        .map(|file| (file.take, file.check.clone()))
        .collect();
    let mut kept = KeptTranscript::find(&old, &there, captured.transcribed_take);
    let (known, to_read): (Vec<FoundAudio>, Vec<FoundAudio>) = found
        .into_iter()
        .partition(|file| kept.as_ref().is_some_and(|kept| kept.covers(&file.check)));
    for file in to_read.iter().filter(|file| !file.can_be_read) {
        notes.push(format!(
            "Recall could not read {}, so the transcript has no words from it.",
            file.name
        ));
    }
    let tracks = options.track.tracks();
    let has_known = |track: Track| known.iter().any(|file| file.track == track);
    let can_add = |track: Track| {
        to_read
            .iter()
            .any(|file| file.track == track && file.can_be_read)
    };
    if tracks.iter().any(|track| has_known(*track)) && !tracks.iter().any(|track| can_add(*track)) {
        let labels: Vec<&str> = tracks.iter().map(|track| track.label()).collect();
        notes.push(format!(
            "The transcript has the lines of all {} audio that Recall can read. It was not changed.",
            labels.join(" and ")
        ));
        let lock = lock_session(&session_path)?;
        if transcription_generation_is_stale(&session_path, options.generation) {
            return Ok(stale_transcribe_result(&session_path));
        }
        progress(TranscriptionProgress::Finished {
            transcript_path: session_path.join("transcript.md"),
            elapsed_secs: elapsed_secs(),
        });
        let finished_take = captured.completed_take;
        return finish(
            &session_path,
            options,
            &lock,
            finished_take,
            Vec::new(),
            notes,
        );
    }
    let parts = MeasuredFile::all(&ffmpeg, &to_read)?;
    let timeline = TimelinePlan::for_files(&parts);
    let mut tracks_read = Vec::new();
    // The lines with a time that is inside the audio they were heard in.
    let mut lines_in_audio = Vec::new();
    let mut call_loudness = None;
    let mut mic_loudness = None;
    let mut call_audio = None;
    let mut mic_audio_path = None;

    for track in tracks.iter().copied() {
        let on_track = || to_read.iter().filter(|file| file.track == track);
        if on_track().next().is_none() || (has_known(track) && !can_add(track)) {
            continue;
        }
        let placement = timeline.placement(track);
        let sources: Vec<&MeasuredFile> = parts
            .iter()
            .filter(|part| part.found.track == track)
            .collect();
        let audio_segments: Vec<PathBuf> =
            sources.iter().map(|part| part.found.copy.clone()).collect();
        let (audio_path, sound, mut has_all_sound) = resolve_track_audio(
            &ffmpeg,
            &run.work,
            track,
            &sources,
            &placement.gap_lengths_ms(),
        )?;
        if audio_segments.len() > 1 {
            joined.push(JoinedCopy {
                check: file_check(&audio_path)?,
                sources: sources
                    .iter()
                    .map(|part| part.found.check.clone())
                    .collect(),
            });
        }
        // The same audio the lines are timed against. Without it the cleanup
        // falls back to the words alone.
        let heard = Loudness::from_audio(&ffmpeg, &audio_path).ok();
        match track {
            Track::Call => {
                call_loudness = heard.clone();
                call_audio = Some(audio_path.clone());
            }
            Track::Mic => {
                mic_loudness = heard.clone();
                mic_audio_path = Some(audio_path.clone());
            }
        }

        let chunks_dir = run.work.join(format!("{}-chunks", track.label()));
        let (mut chunks, has_no_error) = convert_to_wav_chunks(
            &ffmpeg,
            &audio_path,
            &chunks_dir,
            &run.heard.join(track.label()),
            options.chunk_seconds,
        )?;
        let got = Sound {
            samples: chunks.iter().map(|chunk| chunk.sound.samples).sum(),
            rate: CHUNK_RATE,
        };
        has_all_sound &= has_no_error && got.has_all_of(sound);
        mark_stage(
            &format!("{} ffmpeg", track.label()),
            &mut stages,
            &mut stage_started,
        );
        let mut track_text_parts = Vec::new();
        let mut heard = Heard {
            run: run.number,
            files: Vec::new(),
        };
        let mut has_lost_words = false;

        match engine.kind() {
            TranscriptionEngine::Parakeet => {
                let mut download_finished =
                    parakeet_model_is_cached(&engine.model_label(), parakeet_cache_dir.as_deref());
                if download_finished {
                    progress(TranscriptionProgress::TrackStarted {
                        track: track.label(),
                        chunks: chunks.len(),
                        elapsed_secs: elapsed_secs(),
                    });
                    progress(TranscriptionProgress::ChunkStarted {
                        track: track.label(),
                        index: 1,
                        total: chunks.len(),
                        elapsed_secs: elapsed_secs(),
                    });
                }
                engine.transcribe_track(&chunks, |event| {
                    let finished_download =
                        matches!(event, TranscriptionProgress::ModelDownloadFinished { .. });
                    progress(event);
                    if finished_download && !download_finished {
                        download_finished = true;
                        progress(TranscriptionProgress::TrackStarted {
                            track: track.label(),
                            chunks: chunks.len(),
                            elapsed_secs: elapsed_secs(),
                        });
                        progress(TranscriptionProgress::ChunkStarted {
                            track: track.label(),
                            index: 1,
                            total: chunks.len(),
                            elapsed_secs: elapsed_secs(),
                        });
                    }
                })?;
                if !download_finished {
                    progress(TranscriptionProgress::TrackStarted {
                        track: track.label(),
                        chunks: chunks.len(),
                        elapsed_secs: elapsed_secs(),
                    });
                }
                mark_stage(
                    &format!("{} parakeet-mlx ({} file(s))", track.label(), chunks.len()),
                    &mut stages,
                    &mut stage_started,
                );
            }
            TranscriptionEngine::Whisper | TranscriptionEngine::Apple => {
                let engine_name = engine.kind().as_str();
                let total = chunks.len();
                for (index, chunk) in chunks.iter_mut().enumerate() {
                    progress(TranscriptionProgress::ChunkStarted {
                        track: track.label(),
                        index: index + 1,
                        total,
                        elapsed_secs: elapsed_secs(),
                    });
                    chunk.output_base =
                        engine.transcribe_chunk(&chunk.wav_path, &chunk.output_base)?;
                    mark_stage(
                        &format!(
                            "{} {engine_name} chunk {}/{total}",
                            track.label(),
                            index + 1
                        ),
                        &mut stages,
                        &mut stage_started,
                    );
                }
            }
        }

        for chunk in &chunks {
            let output = Output::read(&run.heard, &chunk.output_base)?;
            let text = clean_whisper_text_block(&output.text);
            if !text.is_empty() {
                track_text_parts.push(text.clone());
            }
            heard.files.extend(output.files);
            let chunk_start_ms = chunk.start_ms + placement.offset_ms;
            let timed = parse_vtt_segments_with_offset(track.label(), &output.vtt, chunk_start_ms)?;
            let latest_end_ms = chunk_start_ms + chunk.sound.ms() + LINE_OVERRUN_MS;
            lines_in_audio.extend(
                timed
                    .iter()
                    .filter(|line| line.end_ms <= latest_end_ms)
                    .cloned(),
            );
            if timed.is_empty() && !text.is_empty() && !options.keep_audio {
                // The transcript is made of timed lines, so this text would
                // not be in it.
                return Err(io::Error::other(format!(
                    "The recognizer gave words without times for the {} track, so they cannot go into the transcript. The transcript was not changed and no audio was deleted",
                    track.label()
                )));
            }
            let timed_text = timed.iter().map(|segment| segment.text.as_str());
            has_lost_words |= !letters(&text).eq(letters(&timed_text.collect::<String>()));
            segments.extend(timed);

            if !options.keep_wav {
                let _ = fs::remove_file(&chunk.wav_path);
            }
        }

        if !has_all_sound {
            notes.push(format!(
                "Some sound of the {} track may not have reached the recognizer. Words may be missing.",
                track.label()
            ));
        }
        if has_lost_words {
            notes.push(format!(
                "Some words of the {} track have no usable time and are not in the transcript. They are in {}.",
                track.label(),
                run.heard.display()
            ));
        }
        tracks_read.push(TrackRead {
            track,
            heard,
            is_whole: !has_lost_words && has_all_sound,
        });

        let clean_text = track_text_parts.join("\n");
        let source_label = track_source_label(&audio_segments, track);

        sections.push(format!(
            "## {}\n\nSource: {source_label}\n\n{}\n",
            track.heading(),
            if clean_text.is_empty() {
                "_No transcript text returned._"
            } else {
                &clean_text
            }
        ));
        track_results.push(TrackResult {
            label: track.label(),
            audio_path: audio_path.clone(),
            text_len: clean_text.len(),
            chunk_count: chunks.len(),
            has_all_sound,
        });
        progress(TranscriptionProgress::TrackFinished {
            track: track.label(),
            text_len: clean_text.len(),
            chunks: chunks.len(),
            elapsed_secs: elapsed_secs(),
        });
    }

    if track_results.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!(
                "No audio files found for requested track selection under {}",
                session_path.join("audio").display()
            ),
        ));
    }

    // The slow part, a pass over both tracks, runs before the publish lock is
    // taken: the recorder writes its progress under that lock.
    // What is left of the mic once the call's sound is cancelled out of it.
    // Only tracks that share a clock can be cancelled against each other.
    let mic_without_call = match (&call_audio, &mic_audio_path) {
        (Some(call), Some(mic)) if timeline.fallback.is_none() => {
            let mic_after_call_ms = timeline.mic.offset_ms as i64 - timeline.call.offset_ms as i64;
            Loudness::of_mic_without_call(&ffmpeg, call, mic, mic_after_call_ms).ok()
        }
        _ => None,
    };
    mark_stage("compare tracks", &mut stages, &mut stage_started);
    let mut mic_audio = MicAudio::measure(
        &segments,
        &timeline,
        mic_loudness.as_ref(),
        call_loudness.as_ref(),
        mic_without_call.as_ref(),
    );
    // Saved before looking whether this run still counts: another run can have
    // missed what this one heard.
    run.save_heard()?;
    let lock = lock_session(&session_path)?;
    if transcription_generation_is_stale(&session_path, options.generation) {
        return Ok(stale_transcribe_result(&session_path));
    }
    let now = Transcript::read(&session_path)?;
    let files_of = |transcript: &Transcript| transcript.record.clone().map(|record| record.files);
    if files_of(&now) != files_of(&old) {
        return Ok(TranscribeResult {
            notes: vec![format!(
                "Another transcription of this session finished first, so the transcript was not changed. What this one heard is in {}.",
                run.heard.display()
            )],
            ..stale_transcribe_result(&session_path)
        });
    }
    if let Some(kept) = &mut kept {
        kept.set_lines(now.old_text().unwrap_or_default());
    }

    let shifts_ms = kept.as_ref().map_or_else(
        || vec![0; timeline.files.len()],
        |kept| kept.shifts_ms(&timeline.files, timeline.fallback.is_none()),
    );
    for part in &parts {
        if tracks.contains(&part.found.track) && !part.decoded.is_whole {
            notes.push(format!(
                "Recall could not read all of {}. Words may be missing.",
                part.found.name
            ));
        }
    }
    let mut record = Record {
        transcript: String::new(),
        through_take: timeline.through_take(captured.completed_take),
        end_ms: timeline.end_ms(&shifts_ms),
        has_untraced_lines: false,
        files: timeline.file_records(&parts, &lines_in_audio, &shifts_ms, &tracks_read),
        joined,
    };
    if let Some(kept) = &kept {
        let late = kept.out_of_order(&timeline.files);
        if !late.is_empty() {
            notes.push(format!(
                "The lines from {} are at the end, because their place among the older ones is not known.",
                late.join(", ")
            ));
        }
        kept.add_to(&mut record);
    }
    notes.extend(record.missing_takes_note());
    let old_joined = now.record.iter().flat_map(|old| &old.joined);
    for copy in old_joined {
        if !record.joined.contains(copy) {
            record.joined.push(copy.clone());
        }
    }

    let is_adding = kept.is_some();
    let kept = kept.unwrap_or_default();
    let dropped_as_bleed = clean_conversation_segments(&segments, &mic_audio).bleed;
    let timeline_note = timeline.note(&segments, dropped_as_bleed);
    let segments = timeline.move_into_transcript(&shifts_ms, segments, &mut mic_audio);
    let title = read_session_title(&session_path)?;
    let render = |earlier: &[String]| {
        transcript_markdown(
            &title,
            engine.kind(),
            &engine.model_label(),
            &Conversation {
                segments: &segments,
                audio: &mic_audio,
                kept: &kept,
                earlier,
            },
        )
    };
    let mut earlier = visible_copies(&session_path)?;
    let mut transcript = render(&earlier);
    let is_same = now.is_as_written
        && now
            .record
            .as_ref()
            .is_some_and(|old| old.is_same_result(&record) && old.is_intact(&session_path))
        && now.text.as_deref().map(without_time) == Some(without_time(&transcript));
    if let Some(text) = now.old_text().filter(|_| !now.is_as_written) {
        let name = save_visible_copy(&session_path, text.as_bytes())?;
        notes.push(format!(
            "transcript.md was changed by hand or written by an older version. It is saved as {name}."
        ));
        earlier = visible_copies(&session_path)?;
        transcript = render(&earlier);
    }
    // Debug output only, ahead of the raw tracks: how the tracks were placed,
    // and what the audio said about each mic line.
    sections.insert(0, mic_audio.debug_section(&segments));
    sections.insert(
        0,
        format!("## Timeline\n\n{}{}\n", kept_note(&kept), timeline_note),
    );
    let debug_dir = transcription_dir(&session_path);
    if !is_same {
        run.keep_older(&debug_dir, "debug")?;
        write_debug_outputs(
            &debug_dir,
            &title,
            engine.kind(),
            &engine.model_label(),
            &Conversation {
                segments: &segments,
                audio: &mic_audio,
                kept: &kept,
                earlier: &earlier,
            },
            &sections,
        )?;
    }
    let mut keep_audio = options.keep_audio;
    if is_same {
        if let Some(old) = &now.record {
            record = old.clone();
        }
    } else {
        record.transcript = check_value(transcript.as_bytes());
        let published = publish(&session_path, &run, &transcript, &now, Some(&record))?;
        if let Some(name) = published.late_edit {
            notes.push(format!(
                "transcript.md was changed just before it was replaced. That text is in {name}."
            ));
        }
        if let Some(reason) = published.unconfirmed {
            keep_audio = true;
            notes.push(format!(
                "Recall could not make sure that the transcript is on disk ({reason}). No audio was deleted."
            ));
        }
    }
    mark_stage("write outputs", &mut stages, &mut stage_started);
    if !is_same {
        write_transcription_timing(
            &debug_dir,
            engine.kind(),
            &engine.model_label(),
            &stages,
            started.elapsed(),
        )?;
    }
    if is_adding {
        // What was read is only the new part of each track.
        for result in &mut track_results {
            result.audio_path = audio_dir(&session_path);
        }
    } else {
        notes.extend(refresh_published_aliases(
            &session_path,
            &mut track_results,
            &record,
        ));
    }
    if options.keep_wav {
        keep_wav_chunks(&session_path, &run, &track_results)?;
    }
    if is_same {
        run.discard(tracks_read.iter().flat_map(|read| &read.heard.files));
    }

    progress(TranscriptionProgress::Finished {
        transcript_path: session_path.join("transcript.md"),
        elapsed_secs: elapsed_secs(),
    });
    let options = &TranscribeOptions {
        keep_audio,
        ..options.clone()
    };
    finish(
        &session_path,
        options,
        &lock,
        captured.completed_take,
        track_results,
        notes,
    )
}

/// The last steps, once the transcript is in place.
fn finish(
    session_path: &Path,
    options: &TranscribeOptions,
    lock: &SessionLock,
    finished_take: u32,
    tracks: Vec<TrackResult>,
    mut notes: Vec<String>,
) -> io::Result<TranscribeResult> {
    mark_transcript_ready(session_path)?;
    mark_audio_transcribed(session_path, finished_take)?;
    if !options.keep_audio && !options.session_is_open {
        notes.extend(discard_transcribed_audio(session_path, lock)?.notes(session_path));
    }
    Ok(TranscribeResult {
        session_path: session_path.to_path_buf(),
        transcript_path: session_path.join("transcript.md"),
        tracks,
        published: true,
        notes,
    })
}

/// The transcript without the one thing that differs between two equal runs.
fn without_time(transcript: &str) -> String {
    let Some((before, after)) = transcript.split_once(" at Unix time ") else {
        return transcript.to_string();
    };
    format!(
        "{before}{}",
        after.trim_start_matches(|digit: char| digit.is_ascii_digit())
    )
}

fn transcription_generation_is_stale(session_path: &Path, generation: Option<u32>) -> bool {
    match generation {
        Some(generation) => !generation_is_current(session_path, generation),
        None => false,
    }
}

fn stale_transcribe_result(session_path: &Path) -> TranscribeResult {
    TranscribeResult {
        transcript_path: session_path.join("transcript.md"),
        session_path: session_path.to_path_buf(),
        tracks: Vec::new(),
        published: false,
        notes: Vec::new(),
    }
}

/// Where the call and mic tracks sit on the shared timeline, or why their
/// parts are joined back to back as they were before start times existed.
#[derive(Default)]
struct TimelinePlan {
    call: TrackPlacement,
    mic: TrackPlacement,
    fallback: Option<String>,
    /// Where each mic part begins and ends in the mic track's own audio.
    /// Empty when the parts could not be measured.
    mic_part_spans: Vec<(u64, u64)>,
    /// Every file this run reads, on both tracks.
    files: Vec<AudioFile>,
}

/// An audio file of the session, and the copy of it that this run works on.
struct FoundAudio {
    name: String,
    track: Track,
    take: u32,
    start_ns: Option<u64>,
    copy: PathBuf,
    check: String,
    can_be_read: bool,
}

impl FoundAudio {
    fn all(
        ffmpeg: &Path,
        session_path: &Path,
        work: &Path,
        generation: Option<u32>,
    ) -> io::Result<Vec<Self>> {
        let copies = work.join("audio");
        fs::create_dir_all(&copies)?;
        let mut found = Vec::new();
        for track in [Track::Call, Track::Mic] {
            for path in discover_track_segments(session_path, track.audio_track(), generation) {
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into_owned();
                let copy = copies.join(&name);
                fs::copy(&path, &copy)?;
                found.push(Self {
                    name,
                    track,
                    take: segment_take_index(&path).unwrap_or(1),
                    start_ns: part_start_ns(&path),
                    check: file_check(&copy)?,
                    can_be_read: audio_segment_is_readable(ffmpeg, &copy),
                    copy,
                });
            }
        }
        Ok(found)
    }
}

/// A track that the recognizer got.
struct TrackRead {
    track: Track,
    heard: Heard,
    /// All of its sound got there, and all its words have a time.
    is_whole: bool,
}

/// A readable audio file, with its length when ffmpeg gives one.
struct MeasuredFile<'a> {
    found: &'a FoundAudio,
    duration_ms: Option<u64>,
    decoded: Decoded,
}

impl<'a> MeasuredFile<'a> {
    fn all(ffmpeg: &Path, files: &'a [FoundAudio]) -> io::Result<Vec<Self>> {
        files
            .iter()
            .filter(|file| file.can_be_read)
            .map(|found| {
                let duration_ms = audio_duration_ms(ffmpeg, &found.copy);
                Ok(Self {
                    found,
                    duration_ms,
                    decoded: decode_to_the_end(ffmpeg, &found.copy, duration_ms)?,
                })
            })
            .collect()
    }
}

/// Where each file of a track starts. After a file of unknown length, where the
/// next one starts is not known.
fn placed_files(
    files: &[&MeasuredFile],
    track: Track,
    placement: &TrackPlacement,
) -> Vec<AudioFile> {
    let gaps_ms = placement.gap_lengths_ms();
    let mut placed = Vec::new();
    let mut next_start = Some(placement.offset_ms);
    for (index, file) in files.iter().enumerate() {
        let start_ms = next_start;
        let end_ms = start_ms
            .zip(file.duration_ms)
            .map(|(start, duration)| start + duration);
        next_start = end_ms.map(|end| end + gaps_ms.get(index).copied().unwrap_or(0));
        placed.push(AudioFile {
            name: file.found.name.clone(),
            track: track.label(),
            take: file.found.take,
            check: file.found.check.clone(),
            start_ms,
            end_ms,
        });
    }
    placed
}

/// The span of each part in a track's joined audio: parts in order, with the
/// silence that was kept before each one after the first.
fn part_spans(durations_ms: &[u64], gaps_ms: &[u64]) -> Vec<(u64, u64)> {
    let mut next_start = 0;
    durations_ms
        .iter()
        .enumerate()
        .map(|(index, duration)| {
            if let Some(before) = index.checked_sub(1) {
                next_start += gaps_ms.get(before).copied().unwrap_or(0);
            }
            let span = (next_start, next_start + duration);
            next_start += duration;
            span
        })
        .collect()
}

impl TimelinePlan {
    /// `files` has the call's files first, each track in the order of its parts.
    fn for_files(files: &[MeasuredFile]) -> Self {
        let on_track = |track: Track| -> Vec<&MeasuredFile> {
            files
                .iter()
                .filter(|file| file.found.track == track)
                .collect()
        };
        let parts = |files: &[&MeasuredFile]| -> Result<Vec<Part>, String> {
            files
                .iter()
                .map(|file| {
                    Ok(Part {
                        take: file.found.take,
                        start_ns: file.found.start_ns,
                        duration_ms: file.duration_ms.ok_or_else(|| {
                            format!("ffmpeg gave no duration for {}", file.found.name)
                        })?,
                    })
                })
                .collect()
        };
        let call_files = on_track(Track::Call);
        let mic_files = on_track(Track::Mic);
        let mic_parts = parts(&mic_files);
        let mic_durations: Vec<u64> = mic_parts
            .as_ref()
            .map(|parts| parts.iter().map(|part| part.duration_ms).collect())
            .unwrap_or_default();
        let placed = parts(&call_files)
            .and_then(|call| Ok((call, mic_parts?)))
            .and_then(|(call, mic)| place(&[call, mic]));
        let (call, mic, fallback) = match placed {
            Ok(mut placements) => {
                let mic = placements.pop().unwrap_or_default();
                let call = placements.pop().unwrap_or_default();
                (call, mic, None)
            }
            Err(reason) => (
                TrackPlacement::default(),
                TrackPlacement::default(),
                Some(reason),
            ),
        };
        let mut files = placed_files(&call_files, Track::Call, &call);
        files.extend(placed_files(&mic_files, Track::Mic, &mic));
        Self {
            mic_part_spans: part_spans(&mic_durations, &mic.gap_lengths_ms()),
            files,
            call,
            mic,
            fallback,
        }
    }

    /// What the record says about each file of this run.
    fn file_records(
        &self,
        parts: &[MeasuredFile],
        segments: &[TranscriptSegment],
        shifts_ms: &[i64],
        tracks_read: &[TrackRead],
    ) -> Vec<FileRecord> {
        let files = self.files.iter().zip(parts).zip(shifts_ms).enumerate();
        files
            .map(|(index, ((file, part), shift_ms))| {
                let track = part.found.track;
                let read = tracks_read.iter().find(|read| read.track == track);
                FileRecord {
                    file: file.name.clone(),
                    take: file.take,
                    check: file.check.clone(),
                    start_ms: file
                        .start_ms
                        .and_then(|ms| ms.checked_add_signed(*shift_ms)),
                    heard: read.map(|read| read.heard.clone()),
                    has_words: self.has_words(index, segments),
                    is_silent: part.decoded.is_silent,
                    is_whole: part.decoded.is_whole && read.is_some_and(|read| read.is_whole),
                }
            })
            .collect()
    }

    /// True when a line with words belongs to this file, and not to the pause
    /// after it.
    fn has_words(&self, index: usize, segments: &[TranscriptSegment]) -> bool {
        let file = &self.files[index];
        let is_last = !self.files[index + 1..]
            .iter()
            .any(|later| later.track == file.track);
        segments
            .iter()
            .filter(|line| has_spoken_words(&line.text) && self.file_of(line) == Some(index))
            .any(|line| is_last || file.end_ms.is_some_and(|end| line.middle_ms() < end))
    }

    /// The audio file with the middle of a line. Recognizers can start a line
    /// some milliseconds before its file begins.
    fn file_of(&self, segment: &TranscriptSegment) -> Option<usize> {
        let on_track = || {
            self.files
                .iter()
                .enumerate()
                .filter(|(_, file)| file.track == segment.track && file.start_ms.is_some())
        };
        on_track()
            .take_while(|(_, file)| file.start_ms <= Some(segment.middle_ms()))
            .last()
            .or_else(|| on_track().next())
            .map(|(index, _)| index)
    }

    /// The lines at their times in the transcript, and what the audio says
    /// about each with them.
    fn move_into_transcript(
        &self,
        shifts_ms: &[i64],
        segments: Vec<TranscriptSegment>,
        mic_audio: &mut MicAudio,
    ) -> Vec<TranscriptSegment> {
        let mut measured = std::collections::HashMap::new();
        let moved = segments
            .into_iter()
            .map(|segment| {
                // Every line has a file, except when no file could be placed.
                let file = self.file_of(&segment);
                let shift_ms = file.and_then(|file| shifts_ms.get(file)).copied();
                let in_transcript = |ms: u64| ms.saturating_add_signed(shift_ms.unwrap_or(0));
                let start_ms = in_transcript(segment.start_ms);
                let end_ms = in_transcript(segment.end_ms);
                if segment.track == "mic" {
                    if let Some(line) = mic_audio.lines.get(&(segment.start_ms, segment.end_ms)) {
                        measured.insert((start_ms, end_ms), *line);
                    }
                }
                TranscriptSegment {
                    start_ms,
                    end_ms,
                    ..segment
                }
            })
            .collect();
        mic_audio.lines = measured;
        moved
    }

    /// The last take this transcript covers.
    fn through_take(&self, finished_take: u32) -> u32 {
        self.files
            .iter()
            .map(|file| file.take)
            .fold(finished_take, u32::max)
    }

    /// Where the last file ends in the transcript.
    fn end_ms(&self, shifts_ms: &[i64]) -> u64 {
        let files = self.files.iter().zip(shifts_ms);
        files
            .filter_map(|(file, shift_ms)| Some(file.end_ms?.saturating_add_signed(*shift_ms)))
            .max()
            .unwrap_or(0)
    }

    fn placement(&self, track: Track) -> &TrackPlacement {
        match track {
            Track::Call => &self.call,
            Track::Mic => &self.mic,
        }
    }

    /// One paragraph for the debug transcript: how the tracks were placed, how
    /// many mic lines were dropped as bleed, and how many the words alone
    /// would have dropped with and without the placement.
    fn note(&self, segments: &[TranscriptSegment], dropped_as_bleed: usize) -> String {
        if let Some(reason) = &self.fallback {
            return format!(
                "Timeline: parts are joined back to back and each track counts from its own start ({reason})."
            );
        }
        let unaligned: Vec<TranscriptSegment> = segments
            .iter()
            .map(|segment| {
                let placement = if segment.track == "mic" {
                    &self.mic
                } else {
                    &self.call
                };
                TranscriptSegment {
                    start_ms: placement.unaligned_ms(segment.start_ms),
                    end_ms: placement.unaligned_ms(segment.end_ms),
                    ..segment.clone()
                }
            })
            .collect();
        let silence =
            |placement: &TrackPlacement| -> u64 { placement.gap_lengths_ms().iter().sum() };
        let by_words = |lines: &[TranscriptSegment]| {
            clean_conversation_segments(lines, &MicAudio::default()).bleed
        };
        format!(
            "Timeline: both tracks are placed on one clock. The call track starts at {} and the mic track at {}. Time lost between parts and kept as silence: call {} ms, mic {} ms. Mic lines dropped as bleed: {dropped_as_bleed}. The words alone would drop {} with this placement and {} without.",
            format_timestamp(self.call.offset_ms),
            format_timestamp(self.mic.offset_ms),
            silence(&self.call),
            silence(&self.mic),
            by_words(segments),
            by_words(&unaligned),
        )
    }
}

/// Says in the debug transcript that it covers only part of the session.
fn kept_note(kept: &KeptTranscript) -> String {
    if kept.lines.is_empty() && kept.left_out.is_empty() {
        return String::new();
    }
    format!(
        "{} lines come from audio that is gone. They were kept as they were. The times in the next paragraph count from the start of the audio that is left.\n\n",
        kept.lines.len() + kept.left_out.len(),
    )
}

/// One file with all audio of a track, how much sound has to be in it, and
/// whether nothing is known to be lost on the way there.
fn resolve_track_audio(
    ffmpeg: &Path,
    work_dir: &Path,
    track: Track,
    sources: &[&MeasuredFile],
    gaps_ms: &[u64],
) -> io::Result<(PathBuf, Sound, bool)> {
    if sources.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("No readable {} audio segments", track.label()),
        ));
    }
    if let [only] = sources {
        return Ok((only.found.copy.clone(), only.decoded.sound, true));
    }
    let copies: Vec<PathBuf> = sources.iter().map(|part| part.found.copy.clone()).collect();
    let concat_path = work_dir.join(format!("{}-joined.m4a", track.label()));
    let joined = concat_audio_segments_with_gaps(ffmpeg, &copies, gaps_ms, &concat_path)?;
    let mut parts = joined.parts.iter().zip(sources);
    let has_all_sound =
        joined.has_no_error && parts.all(|(part, source)| part.has_all_of(source.decoded.sound));
    Ok((concat_path, joined.sound, has_all_sound))
}

fn track_source_label(segments: &[PathBuf], track: Track) -> String {
    if segments.len() <= 1 {
        return format!("`audio/{}`", track.file_name());
    }
    let names = segments
        .iter()
        .filter_map(|path| path.file_name()?.to_str())
        .map(|name| format!("`audio/{name}`"))
        .collect::<Vec<_>>();
    names.join(" + ")
}

/// Gives a file a name under which Recall does not read it, such as
/// `mic-earlier-1.m4a`.
fn set_aside(alias: &Path) -> io::Result<String> {
    let stem = alias.file_stem().unwrap_or_default().to_string_lossy();
    let mut number = 1;
    loop {
        let name = format!("{stem}-earlier-{number}.m4a");
        match move_to_free_name(alias, &alias.with_file_name(&name)) {
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => number += 1,
            moved => return moved.map(|()| name),
        }
    }
}

/// Brings `mic.m4a` and `call.m4a` up to date. The file that is there is first
/// moved to another name. It goes only when the new one has all sound and every
/// file in the old one is still there.
fn refresh_published_aliases(
    session_path: &Path,
    tracks: &mut [TrackResult],
    record: &Record,
) -> Vec<String> {
    let mut notes = Vec::new();
    for result in tracks {
        let track = if result.label == Track::Call.label() {
            AudioTrack::Call
        } else {
            AudioTrack::Mic
        };
        let source = std::mem::replace(
            &mut result.audio_path,
            audio_dir(session_path).join(track.alias_name()),
        );
        let alias = &result.audio_path;
        let name = track.alias_name();
        if !result.has_all_sound {
            notes.push(format!(
                "audio/{name} was not brought up to date, because the new copy may lack some sound."
            ));
            continue;
        }
        // Looks at what is there now, and not at what this run began with.
        let is_there_twice = |earlier: &Path| -> io::Result<bool> {
            let check = file_check(earlier)?;
            let others: Vec<String> = audio_files(session_path)?
                .iter()
                .filter(|path| *path != earlier)
                .filter_map(|path| file_check(path).ok())
                .collect();
            let is_there = |check: &String| others.contains(check);
            let mut joined = record.joined.iter();
            Ok(is_there(&check)
                || joined.any(|copy| copy.check == check && copy.sources.iter().all(is_there)))
        };
        let mut refresh = || -> io::Result<()> {
            if !alias.exists() || file_check(alias)? == file_check(&source)? {
                return refresh_track_alias(session_path, track, &source).map(|_| ());
            }
            let moved = set_aside(alias)?;
            let refreshed = refresh_track_alias(session_path, track, &source);
            let earlier = alias.with_file_name(&moved);
            if refreshed.is_ok() && is_there_twice(&earlier).unwrap_or(false) {
                return remove(&earlier);
            }
            notes.push(format!(
                "The old audio/{name} is now audio/{moved}. It may have audio that is nowhere else."
            ));
            refreshed.map(|_| ())
        };
        if let Err(error) = refresh() {
            notes.push(format!("audio/{name} was not brought up to date: {error}."));
        }
    }
    notes
}

/// Puts the converted audio where the user can find it after the run.
fn keep_wav_chunks(session_path: &Path, run: &Run, tracks: &[TrackResult]) -> io::Result<()> {
    for track in tracks {
        let name = format!("{}-chunks", track.label);
        let kept = transcription_work_dir(session_path).join(&name);
        for path in wav_chunks(&kept).unwrap_or_default() {
            remove(&path)?;
        }
        run.keep_older(&kept, &name)?;
        move_to_free_name(&run.work.join(&name), &kept)?;
    }
    Ok(())
}

fn resolve_session_path(options: &TranscribeOptions) -> io::Result<PathBuf> {
    let session = match &options.target {
        TranscribeTarget::Session(path) => Some(path.as_path()),
        TranscribeTarget::Latest => None,
    };
    resolve_named_or_latest(options.storage_dir.as_deref(), session)
}

fn resolve_ffmpeg_binary(options: &TranscribeOptions) -> io::Result<PathBuf> {
    if let Some(path) = &options.ffmpeg_bin {
        return Ok(path.clone());
    }

    if let Some(path) = env::var_os("RECALL_FFMPEG_BIN").map(PathBuf::from) {
        return Ok(path);
    }

    let candidates = [
        PathBuf::from("tools/ffmpeg/bin/ffmpeg"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tools/ffmpeg/bin/ffmpeg"),
    ];

    if let Some(path) = candidates.into_iter().find(|path| path.exists()) {
        return Ok(path);
    }

    find_required_binary(
        "ffmpeg",
        "Install ffmpeg, place it at tools/ffmpeg/bin/ffmpeg, or set RECALL_FFMPEG_BIN=/path/to/ffmpeg.",
    )
}

fn resolve_whisper_binary(options: &TranscribeOptions) -> io::Result<PathBuf> {
    if let Some(path) = &options.whisper_bin {
        return Ok(path.clone());
    }

    if let Some(path) = env::var_os("RECALL_WHISPER_BIN").map(PathBuf::from) {
        return Ok(path);
    }

    find_binary("whisper-cli")
        .or_else(|| find_binary("whisper-cpp"))
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                "Missing local Whisper CLI. Install whisper.cpp, then make `whisper-cli` available on PATH or set RECALL_WHISPER_BIN=/path/to/whisper-cli.",
            )
        })
}

fn resolve_model_path(options: &TranscribeOptions) -> io::Result<PathBuf> {
    if let Some(path) = &options.model_path {
        return Ok(path.clone());
    }

    if let Some(path) = env::var_os("RECALL_WHISPER_MODEL").map(PathBuf::from) {
        return Ok(path);
    }

    let mut candidates = vec![
        PathBuf::from("models/ggml-base.en.bin"),
        PathBuf::from("models/ggml-base.bin"),
        PathBuf::from("models/ggml-small.en.bin"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("models/ggml-base.en.bin"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("models/ggml-base.bin"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("models/ggml-small.en.bin"),
    ];

    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        candidates.push(home.join("Library/Application Support/recall/models/ggml-base.en.bin"));
        candidates.push(home.join("Library/Application Support/recall/models/ggml-base.bin"));
    }

    candidates.into_iter().find(|path| path.exists()).ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            "Missing Whisper model. Put a ggml model at `models/ggml-base.en.bin` or set RECALL_WHISPER_MODEL=/path/to/model.bin.",
        )
    })
}

fn resolve_asr_engine(options: &TranscribeOptions) -> io::Result<AsrEngine> {
    match options.engine {
        TranscriptionEngine::Whisper => resolve_whisper_engine(options, false, None),
        TranscriptionEngine::Parakeet => resolve_parakeet_engine(options, None),
        TranscriptionEngine::Apple => match resolve_apple_engine() {
            Ok(engine) => Ok(engine),
            Err(error) if options.require_apple => Err(error),
            Err(error) => {
                resolve_parakeet_engine(options, Some(apple_fallback_reason(&error.to_string())))
            }
        },
    }
}

fn resolve_whisper_engine(
    options: &TranscribeOptions,
    fallback_from_parakeet: bool,
    apple_fallback_reason: Option<String>,
) -> io::Result<AsrEngine> {
    Ok(AsrEngine::Whisper {
        bin: resolve_whisper_binary(options)?,
        model: resolve_model_path(options)?,
        fallback_from_parakeet,
        apple_fallback_reason,
    })
}

fn resolve_parakeet_engine(
    options: &TranscribeOptions,
    apple_fallback_reason: Option<String>,
) -> io::Result<AsrEngine> {
    if let Some(bin) = find_parakeet_binary(options.parakeet_bin.as_deref())
        .filter(|path| parakeet_binary_is_present(path))
    {
        return Ok(AsrEngine::Parakeet {
            bin,
            model: resolve_parakeet_model(options),
            cache_dir: resolve_parakeet_cache_dir(options),
            apple_fallback_reason,
        });
    }

    if options.require_parakeet {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("Missing Parakeet CLI (`{DEFAULT_PARAKEET_BIN}`). {PARAKEET_INSTALL_HINT}"),
        ));
    }

    match resolve_whisper_engine(options, true, apple_fallback_reason.clone()) {
        Ok(engine) => Ok(engine),
        Err(_) => Err(io::Error::new(
            io::ErrorKind::NotFound,
            if let Some(reason) = apple_fallback_reason {
                format!(
                    "Apple SpeechAnalyzer unavailable, Parakeet CLI (`{DEFAULT_PARAKEET_BIN}`) missing, and Whisper is not available either. {reason} {PARAKEET_INSTALL_HINT}"
                )
            } else {
                format!(
                    "Missing Parakeet CLI (`{DEFAULT_PARAKEET_BIN}`) and Whisper is not available either. {PARAKEET_INSTALL_HINT}"
                )
            },
        )),
    }
}

fn resolve_apple_engine() -> io::Result<AsrEngine> {
    let helper = resolve_capture_helper().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::NotFound,
            format!("Missing recall-capture helper for Apple SpeechAnalyzer. {APPLE_SPEECH_HINT}"),
        )
    })?;
    let status = apple_speech_status_from_helper(&helper)?;
    if status.available {
        Ok(AsrEngine::Apple { helper })
    } else {
        let detail = status
            .message
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| APPLE_SPEECH_HINT.to_string());
        Err(io::Error::new(io::ErrorKind::NotFound, detail))
    }
}

/// Helper failures can be multi-line stderr; keep the fallback note to one short sentence.
fn apple_fallback_reason(error: &str) -> String {
    const MAX_CHARS: usize = 240;
    let mut reason = error.split_whitespace().collect::<Vec<_>>().join(" ");
    if reason.chars().count() > MAX_CHARS {
        reason = reason.chars().take(MAX_CHARS).collect::<String>() + "…";
    } else if !reason.ends_with(['.', '!', '?']) {
        reason.push('.');
    }
    reason
}

#[derive(Debug, Clone, Deserialize)]
struct AppleTranscribeStatus {
    available: bool,
    locale: Option<String>,
    #[serde(rename = "installedLocales", default)]
    installed_locales: Vec<String>,
    #[serde(rename = "installRequestPending", default)]
    install_request_pending: Option<bool>,
    message: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct HelperErrorMessage {
    message: Option<String>,
}

#[derive(Debug, Clone)]
pub struct AppleSpeechDoctorStatus {
    pub available: bool,
    pub locale: Option<String>,
    pub installed_locales: Vec<String>,
    /// Whether macOS reports a speech-asset install request for the locale.
    /// `None` when the helper could not tell.
    pub install_request_pending: Option<bool>,
    pub message: Option<String>,
    pub helper_path: Option<PathBuf>,
}

pub fn probe_apple_speech_status() -> AppleSpeechDoctorStatus {
    match resolve_capture_helper() {
        Some(helper) => match apple_speech_status_from_helper(&helper) {
            Ok(status) => AppleSpeechDoctorStatus {
                available: status.available,
                locale: status.locale,
                installed_locales: status.installed_locales,
                install_request_pending: status.install_request_pending,
                message: status.message,
                helper_path: Some(helper),
            },
            Err(error) => AppleSpeechDoctorStatus {
                available: false,
                locale: None,
                installed_locales: Vec::new(),
                install_request_pending: None,
                message: Some(error.to_string()),
                helper_path: Some(helper),
            },
        },
        None => AppleSpeechDoctorStatus {
            available: false,
            locale: None,
            installed_locales: Vec::new(),
            install_request_pending: None,
            message: Some(format!(
                "Missing recall-capture helper for Apple SpeechAnalyzer. {APPLE_SPEECH_HINT}"
            )),
            helper_path: None,
        },
    }
}

fn resolve_capture_helper() -> Option<PathBuf> {
    let helper_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("capture-helper");
    helper_binary(&helper_dir).or_else(|| {
        find_binary("swift")?;
        Some(helper_dir)
    })
}

fn capture_helper_command(helper: &Path) -> Command {
    if helper
        .file_name()
        .is_some_and(|name| name == "recall-capture")
        && helper.exists()
    {
        Command::new(helper)
    } else {
        let mut command = Command::new("swift");
        command.arg("run").arg("recall-capture").current_dir(helper);
        command
    }
}

fn apple_speech_status_from_helper(helper: &Path) -> io::Result<AppleTranscribeStatus> {
    let output = capture_helper_command(helper)
        .arg("transcribe-status")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;
    match parse_json_from_helper_output(&output.stdout) {
        Ok(status) => Ok(status),
        Err(_) if output.status.success() => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "recall-capture transcribe-status returned no JSON status",
        )),
        Err(_) => Err(helper_command_error(
            "transcribe-status",
            &output.stdout,
            &output.stderr,
        )),
    }
}

fn absolute_helper_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        return path.to_path_buf();
    }
    std::env::current_dir()
        .map(|cwd| cwd.join(path))
        .unwrap_or_else(|_| path.to_path_buf())
}

fn run_apple_transcribe(helper: &Path, wav: &Path, output_base: &Path) -> io::Result<()> {
    let wav = absolute_helper_path(wav);
    let output_base = absolute_helper_path(output_base);
    if let Some(parent) = output_base.parent() {
        fs::create_dir_all(parent)?;
    }

    let output = capture_helper_command(helper)
        .arg("transcribe-file")
        .arg("--audio")
        .arg(&wav)
        .arg("--out")
        .arg(&output_base)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;

    if output.status.success() {
        Ok(())
    } else {
        Err(helper_command_error(
            "transcribe-file",
            &output.stdout,
            &output.stderr,
        ))
    }
}

fn helper_command_error(command: &str, stdout: &[u8], stderr: &[u8]) -> io::Error {
    if let Ok(parsed) = parse_json_from_helper_output::<HelperErrorMessage>(stdout) {
        if let Some(message) = parsed.message.filter(|value| !value.trim().is_empty()) {
            return io::Error::other(message);
        }
    }
    let stderr_text = String::from_utf8_lossy(stderr).trim().to_string();
    let stdout_text = String::from_utf8_lossy(stdout).trim().to_string();
    let detail = if !stderr_text.is_empty() {
        stderr_text
    } else if !stdout_text.is_empty() {
        stdout_text
    } else {
        format!("recall-capture {command} failed")
    };
    io::Error::other(detail)
}

fn parse_json_from_helper_output<T>(stdout: &[u8]) -> io::Result<T>
where
    T: for<'de> Deserialize<'de>,
{
    let text = String::from_utf8_lossy(stdout);
    if let Ok(value) = serde_json::from_str(text.trim()) {
        return Ok(value);
    }
    let start = text.find('{').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "recall-capture produced no JSON object",
        )
    })?;
    let end = text.rfind('}').ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "recall-capture produced incomplete JSON",
        )
    })?;
    serde_json::from_str(&text[start..=end]).map_err(|error| {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("failed to parse recall-capture JSON: {error}"),
        )
    })
}

pub fn find_parakeet_binary(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }

    if let Some(path) = env::var_os("RECALL_PARAKEET_BIN").map(PathBuf::from) {
        return Some(path);
    }

    find_binary(DEFAULT_PARAKEET_BIN)
}

pub fn resolve_parakeet_model_id(explicit: Option<&str>, configured: Option<&str>) -> String {
    if let Some(model) = explicit.filter(|value| !value.trim().is_empty()) {
        return model.to_string();
    }
    if let Some(model) = configured.filter(|value| !value.trim().is_empty()) {
        return model.to_string();
    }
    DEFAULT_PARAKEET_MODEL.to_string()
}

fn env_parakeet_model() -> Option<String> {
    env::var("RECALL_PARAKEET_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn resolve_parakeet_model(options: &TranscribeOptions) -> String {
    resolve_parakeet_model_id(
        options.parakeet_model.as_deref(),
        env_parakeet_model().as_deref(),
    )
}

pub fn resolve_parakeet_cache_dir_for_options(
    explicit: Option<&Path>,
    configured: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(path) = explicit {
        return Some(path.to_path_buf());
    }
    if let Some(path) = env::var_os("RECALL_PARAKEET_CACHE").map(PathBuf::from) {
        return Some(path);
    }
    if let Some(path) = configured {
        return Some(path.to_path_buf());
    }

    let local_candidates = [
        PathBuf::from("models/parakeet"),
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("models/parakeet"),
    ];
    if let Some(path) = local_candidates.into_iter().find(|path| path.exists()) {
        return Some(path);
    }

    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let default = home.join("Library/Application Support/recall/models/parakeet");
        if default.exists() {
            return Some(default);
        }
    }

    None
}

fn resolve_parakeet_cache_dir(options: &TranscribeOptions) -> Option<PathBuf> {
    resolve_parakeet_cache_dir_for_options(options.parakeet_cache_dir.as_deref(), None)
}

pub fn parakeet_binary_doctor_level(
    explicit: Option<&Path>,
    selected_engine: TranscriptionEngine,
) -> DoctorCheckLevel {
    match find_parakeet_binary(explicit) {
        Some(path) if parakeet_binary_is_present(&path) => DoctorCheckLevel::Ok,
        _ if selected_engine == TranscriptionEngine::Parakeet => DoctorCheckLevel::Miss,
        _ => DoctorCheckLevel::Warn,
    }
}

fn parakeet_binary_is_present(path: &Path) -> bool {
    path.exists()
        || (path.components().count() == 1 && find_binary(&path.to_string_lossy()).is_some())
}

pub fn parakeet_model_is_cached(model: &str, cache_dir: Option<&Path>) -> bool {
    parakeet_model_cache_roots(cache_dir)
        .into_iter()
        .any(|root| huggingface_snapshot_present(&root, model))
}

fn parakeet_model_cache_roots(cache_dir: Option<&Path>) -> Vec<PathBuf> {
    let mut roots = Vec::new();
    if let Some(dir) = cache_dir {
        roots.push(dir.to_path_buf());
        roots.push(dir.join("hub"));
    }
    if let Some(hf_home) = env::var_os("HF_HOME").map(PathBuf::from) {
        roots.push(hf_home.join("hub"));
        roots.push(hf_home);
    }
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        roots.push(home.join("Library/Application Support/recall/models/parakeet"));
        roots.push(home.join(".cache/huggingface/hub"));
        roots.push(home.join(".cache/huggingface"));
    }
    roots
}

fn huggingface_repo_dir_name(model: &str) -> String {
    format!("models--{}", model.replace('/', "--"))
}

fn huggingface_snapshot_present(root: &Path, model: &str) -> bool {
    let snapshots = root
        .join(huggingface_repo_dir_name(model))
        .join("snapshots");
    snapshots.is_dir()
        && fs::read_dir(&snapshots)
            .map(|entries| {
                entries.filter_map(Result::ok).any(|entry| {
                    let path = entry.path();
                    path.is_dir()
                        && (path.join("config.json").exists()
                            || path.join("model.safetensors").exists()
                            || fs::read_dir(&path)
                                .map(|mut files| files.next().is_some())
                                .unwrap_or(false))
                })
            })
            .unwrap_or(false)
}

pub fn parakeet_model_cache_location(model: &str, cache_dir: Option<&Path>) -> PathBuf {
    let encoded = huggingface_repo_dir_name(model);
    for root in parakeet_model_cache_roots(cache_dir) {
        let path = root.join(&encoded);
        if path.exists() {
            return path;
        }
    }
    parakeet_model_cache_roots(cache_dir)
        .into_iter()
        .next()
        .unwrap_or_else(default_hf_hub_dir)
        .join(encoded)
}

fn default_hf_hub_dir() -> PathBuf {
    if let Some(hf_home) = env::var_os("HF_HOME").map(PathBuf::from) {
        return hf_home.join("hub");
    }
    env::var_os("HOME")
        .map(|home| PathBuf::from(home).join(".cache/huggingface/hub"))
        .unwrap_or_else(|| PathBuf::from(".cache/huggingface/hub"))
}

fn expected_parakeet_model_bytes(_model: &str) -> u64 {
    PARAKEET_TDT_V3_EXPECTED_BYTES
}

pub(crate) fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1_000_000_000.0)
    } else if bytes >= 1_000_000 {
        format!("{} MB", bytes.div_ceil(1_000_000))
    } else if bytes >= 1_000 {
        format!("{} KB", bytes.div_ceil(1_000))
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn format_model_download_label(
    model: &str,
    downloaded_bytes: u64,
    total_bytes: u64,
    bytes_per_sec: Option<u64>,
) -> String {
    let mut label = format!(
        "Downloading Parakeet model ({model}, ~{}) — one-time: {} / {}",
        format_bytes(total_bytes),
        format_bytes(downloaded_bytes),
        format_bytes(total_bytes)
    );
    if let Some(rate) = bytes_per_sec.filter(|rate| *rate > 0) {
        label.push_str(&format!(" ({}/s)", format_bytes(rate)));
    }
    label
}

fn parse_hf_progress_line(line: &str) -> Option<HfByteProgress> {
    let cleaned = strip_ansi(line.trim());
    if cleaned.is_empty() || cleaned.contains("it/s") && cleaned.contains("Fetching") {
        return None;
    }
    let (downloaded, total) = parse_size_pair(&cleaned)?;
    let bytes_per_sec = parse_rate(&cleaned);
    Some(HfByteProgress {
        downloaded,
        total,
        bytes_per_sec,
    })
}

#[derive(Debug, Clone, Copy)]
struct HfByteProgress {
    downloaded: u64,
    total: u64,
    bytes_per_sec: Option<u64>,
}

fn parse_size_pair(line: &str) -> Option<(u64, u64)> {
    for (index, ch) in line.char_indices() {
        if ch != '/' {
            continue;
        }
        let left = line[..index]
            .rsplit(|ch: char| ch.is_whitespace() || ch == '|')
            .next()?;
        let right = line[index + 1..]
            .split(|ch: char| ch.is_whitespace() || ch == '[' || ch == ',')
            .next()?;
        if let (Some(downloaded), Some(total)) = (parse_size_token(left), parse_size_token(right)) {
            if total > 0 {
                return Some((downloaded.min(total), total));
            }
        }
    }
    None
}

fn parse_size_token(raw: &str) -> Option<u64> {
    let raw = raw
        .trim()
        .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '.');
    if raw.is_empty() {
        return None;
    }
    let split = raw
        .char_indices()
        .find(|(_, ch)| ch.is_ascii_alphabetic())
        .map(|(index, _)| index)
        .unwrap_or(raw.len());
    let (number, unit) = raw.split_at(split);
    let value: f64 = number.parse().ok()?;
    let multiplier = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1_000.0,
        "ki" | "kib" => 1024.0,
        "m" | "mb" => 1_000_000.0,
        "mi" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" => 1_000_000_000.0,
        "gi" | "gib" => 1024.0 * 1024.0 * 1024.0,
        _ => return None,
    };
    Some((value * multiplier).round() as u64)
}

fn parse_rate(line: &str) -> Option<u64> {
    let lower = line.to_ascii_lowercase();
    let index = lower.find("/s")?;
    let prefix = line[..index]
        .rsplit(|ch: char| ch.is_whitespace() || ch == ',' || ch == '[')
        .next()?;
    parse_size_token(prefix)
}

fn strip_ansi(input: &str) -> String {
    let mut output = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\u{1b}' {
            if chars.peek() == Some(&'[') {
                chars.next();
                for next in chars.by_ref() {
                    if next.is_ascii_alphabetic() {
                        break;
                    }
                }
            }
            continue;
        }
        output.push(ch);
    }
    output
}

fn directory_size(path: &Path) -> u64 {
    let Ok(entries) = fs::read_dir(path) else {
        return 0;
    };
    let mut total = 0;
    for entry in entries.flatten() {
        let child = entry.path();
        if child.is_dir() {
            total += directory_size(&child);
        } else if let Ok(metadata) = entry.metadata() {
            total += metadata.len();
        }
    }
    total
}

fn looks_like_download_failure(detail: &str) -> bool {
    let lower = detail.to_ascii_lowercase();
    [
        "couldn't connect",
        "connection",
        "nameresolutionerror",
        "maxretryerror",
        "offline",
        "localentrynotfounderror",
        "failed to download",
        "huggingface.co",
        "network is unreachable",
        "proxy",
        "ssl",
        "timed out",
        "timeout",
    ]
    .into_iter()
    .any(|needle| lower.contains(needle))
}

fn find_required_binary(name: &str, hint: &str) -> io::Result<PathBuf> {
    find_binary(name)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, format!("Missing `{name}`. {hint}")))
}

fn find_binary(name: &str) -> Option<PathBuf> {
    let path = Path::new(name);
    if path.components().count() > 1 && path.exists() {
        return Some(path.to_path_buf());
    }

    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|path| path.exists())
}

/// How many samples in a second the recognizer gets.
const CHUNK_RATE: u64 = 16_000;

/// The pieces of audio for the recognizer, and false when ffmpeg reported an
/// error on the way.
fn convert_to_wav_chunks(
    ffmpeg: &Path,
    input: &Path,
    chunks_dir: &Path,
    output_dir: &Path,
    chunk_seconds: u64,
) -> io::Result<(Vec<AudioChunk>, bool)> {
    fs::create_dir_all(chunks_dir)?;
    fs::create_dir_all(output_dir)?;

    let output_pattern = chunks_dir.join("chunk-%05d.wav");
    let has_no_error = converts_without_error(
        Command::new(ffmpeg)
            .args(["-nostdin", "-y", "-v", "error", "-i"])
            .arg(input)
            .args(["-vn", "-af"])
            .arg(crate::audio::mono_downmix_filter())
            .args(["-ar", &CHUNK_RATE.to_string(), "-ac", "1"])
            .args(["-c:a", "pcm_s16le", "-f", "segment", "-segment_time"])
            .arg(chunk_seconds.to_string())
            .args(["-reset_timestamps", "1"])
            .arg(output_pattern),
        &format!("chunk {}", input.display()),
    )?;

    let wav_paths = wav_chunks(chunks_dir)?;
    if wav_paths.is_empty() {
        return Err(io::Error::other(format!(
            "ffmpeg produced no chunks for {}",
            input.display()
        )));
    }

    let chunks = wav_paths
        .into_iter()
        .enumerate()
        .map(|(index, wav_path)| {
            Ok(AudioChunk {
                output_base: output_dir.join(format!("chunk-{index:05}")),
                start_ms: index as u64 * chunk_seconds * 1000,
                sound: wav_sound(&wav_path)?,
                wav_path,
            })
        })
        .collect::<io::Result<_>>()?;
    Ok((chunks, has_no_error))
}

fn wav_chunks(folder: &Path) -> io::Result<Vec<PathBuf>> {
    let mut wav_paths = fs::read_dir(folder)?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|extension| extension == "wav"))
        .filter(|path| !is_side_file(path))
        .collect::<Vec<_>>();
    wav_paths.sort();
    Ok(wav_paths)
}

/// Each try writes into a new folder of its own, so the second one does not
/// replace what the first one heard. Gives the files of the one that succeeds.
fn run_whisper(
    whisper: &Path,
    model: &Path,
    wav: &Path,
    output_base: &Path,
) -> io::Result<PathBuf> {
    for (folder, no_gpu) in [("try-1", false), ("try-2", true)] {
        let folder = path_with_added_extension(output_base, folder);
        fs::create_dir(&folder)?;
        let output_base = folder.join(output_base.file_name().unwrap_or_default());
        if run_whisper_once(whisper, model, wav, &output_base, no_gpu)? {
            return Ok(output_base);
        }
    }

    Err(io::Error::other(format!(
        "Whisper transcription failed for {}",
        wav.display()
    )))
}

fn run_whisper_once(
    whisper: &Path,
    model: &Path,
    wav: &Path,
    output_base: &Path,
    no_gpu: bool,
) -> io::Result<bool> {
    let status = Command::new(whisper)
        .arg("-m")
        .arg(model)
        .arg("-otxt")
        .arg("-ovtt")
        .arg("-of")
        .arg(output_base)
        .arg("-np")
        .args(no_gpu.then_some("--no-gpu"))
        .arg(wav)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?;

    Ok(status.success())
}

fn run_parakeet<F>(
    parakeet: &Path,
    model: &str,
    wavs: &[PathBuf],
    output_dir: &Path,
    cache_dir: Option<&Path>,
    mut progress: F,
) -> io::Result<()>
where
    F: FnMut(TranscriptionProgress),
{
    if wavs.is_empty() {
        return Ok(());
    }
    if let Some(cache_dir) = cache_dir {
        fs::create_dir_all(cache_dir)?;
    }

    let cache_path = parakeet_model_cache_location(model, cache_dir);
    let expected_bytes = expected_parakeet_model_bytes(model);
    let started_uncached = !parakeet_model_is_cached(model, cache_dir);
    let mut download_announced = !started_uncached;

    let mut command = Command::new(parakeet);
    for wav in wavs {
        command.arg(wav);
    }
    command
        .arg("--output-format")
        .arg("vtt")
        .arg("--output-dir")
        .arg(output_dir)
        .arg("--model")
        .arg(model)
        .arg("--chunk-duration")
        .arg(PARAKEET_CHUNK_SECONDS.to_string())
        .arg("--overlap-duration")
        .arg(PARAKEET_OVERLAP_SECONDS.to_string())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(cache_dir) = cache_dir {
        command.arg("--cache-dir").arg(cache_dir);
    }

    let mut child = command.spawn().map_err(|error| {
        if error.kind() == io::ErrorKind::NotFound {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("Missing Parakeet CLI (`{DEFAULT_PARAKEET_BIN}`). {PARAKEET_INSTALL_HINT}"),
            )
        } else {
            error
        }
    })?;

    let stdout = child.stdout.take();
    let stderr = child.stderr.take();
    let (line_sender, line_receiver) = mpsc::channel::<String>();
    let (stdout_sender, stdout_receiver) = mpsc::channel::<String>();
    if let Some(stderr) = stderr {
        let sender = line_sender.clone();
        thread::spawn(move || drain_progress_stream(stderr, sender));
    }
    if let Some(stdout) = stdout {
        thread::spawn(move || {
            let mut buf = String::new();
            let mut reader = BufReader::new(stdout);
            let _ = reader.read_to_string(&mut buf);
            let _ = stdout_sender.send(buf);
        });
    }
    drop(line_sender);

    let mut last_bytes = directory_size(&cache_path);
    let mut last_mark = Instant::now();
    let mut last_rate = None;
    let mut stderr_tail = String::new();

    loop {
        while let Ok(line) = line_receiver.try_recv() {
            push_stderr_tail(&mut stderr_tail, &line);
            if started_uncached {
                if let Some(parsed) = parse_hf_progress_line(&line) {
                    last_bytes = parsed.downloaded;
                    last_rate = parsed.bytes_per_sec;
                    last_mark = Instant::now();
                    progress(TranscriptionProgress::ModelDownloadProgress {
                        model: short_model_label(model),
                        cache_path: cache_path.clone(),
                        downloaded_bytes: parsed.downloaded,
                        total_bytes: parsed.total.max(expected_bytes),
                        bytes_per_sec: parsed.bytes_per_sec,
                    });
                }
            }
        }

        if started_uncached && !parakeet_model_is_cached(model, cache_dir) {
            let downloaded = directory_size(&cache_path).max(last_bytes);
            let now = Instant::now();
            let elapsed = now.saturating_duration_since(last_mark).as_secs_f64();
            if elapsed >= 0.2 && downloaded > last_bytes {
                last_rate = Some(((downloaded - last_bytes) as f64 / elapsed).round() as u64);
                last_bytes = downloaded;
                last_mark = now;
            }
            progress(TranscriptionProgress::ModelDownloadProgress {
                model: short_model_label(model),
                cache_path: cache_path.clone(),
                downloaded_bytes: downloaded.min(expected_bytes),
                total_bytes: expected_bytes,
                bytes_per_sec: last_rate,
            });
        } else if started_uncached
            && !download_announced
            && parakeet_model_is_cached(model, cache_dir)
        {
            download_announced = true;
            progress(TranscriptionProgress::ModelDownloadFinished {
                model: short_model_label(model),
                cache_path: cache_path.clone(),
            });
        }

        match child.try_wait()? {
            Some(status) => {
                let stdout = stdout_receiver.try_recv().unwrap_or_default();
                while let Ok(line) = line_receiver.try_recv() {
                    push_stderr_tail(&mut stderr_tail, &line);
                }
                if status.success() {
                    if started_uncached && !download_announced {
                        progress(TranscriptionProgress::ModelDownloadFinished {
                            model: short_model_label(model),
                            cache_path: cache_path.clone(),
                        });
                    }
                    return Ok(());
                }
                return Err(parakeet_failure(
                    wavs,
                    model,
                    &cache_path,
                    started_uncached && !parakeet_model_is_cached(model, cache_dir),
                    &stderr_tail,
                    &stdout,
                ));
            }
            None => thread::sleep(Duration::from_millis(200)),
        }
    }
}

fn drain_progress_stream<R: Read>(reader: R, sender: mpsc::Sender<String>) {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                if byte[0] == b'\n' || byte[0] == b'\r' {
                    if !buf.is_empty() {
                        let _ = sender.send(String::from_utf8_lossy(&buf).into_owned());
                        buf.clear();
                    }
                } else {
                    buf.push(byte[0]);
                    if buf.len() > 8_192 {
                        let _ = sender.send(String::from_utf8_lossy(&buf).into_owned());
                        buf.clear();
                    }
                }
            }
            Err(_) => break,
        }
    }
    if !buf.is_empty() {
        let _ = sender.send(String::from_utf8_lossy(&buf).into_owned());
    }
}

fn push_stderr_tail(tail: &mut String, line: &str) {
    if line.trim().is_empty() {
        return;
    }
    if !tail.is_empty() {
        tail.push('\n');
    }
    tail.push_str(line.trim());
    if tail.len() > 4_000 {
        let extra = tail.len() - 4_000;
        tail.drain(..extra);
    }
}

fn parakeet_failure(
    wavs: &[PathBuf],
    model: &str,
    cache_path: &Path,
    download_failed: bool,
    stderr: &str,
    stdout: &str,
) -> io::Error {
    let mut detail = [stderr.trim(), stdout.trim()]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n");
    if detail.len() > 4_000 {
        detail.truncate(4_000);
        detail.push('…');
    }
    let labels = wavs
        .iter()
        .map(|path| path.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    if download_failed || looks_like_download_failure(&detail) {
        let mut message = format!(
            "Parakeet model download failed for {} (~{} one-time cache at {}).",
            short_model_label(model),
            format_bytes(expected_parakeet_model_bytes(model)),
            cache_path.display()
        );
        if detail.is_empty() {
            message.push_str(" Check the network or proxy, then retry.");
        } else {
            message.push_str(": ");
            message.push_str(&detail);
        }
        return io::Error::other(message);
    }
    if detail.is_empty() {
        io::Error::other(format!("Parakeet transcription failed for {labels}"))
    } else {
        io::Error::other(format!(
            "Parakeet transcription failed for {labels}: {detail}"
        ))
    }
}

/// What the recognizer gave for one piece of audio.
struct Output {
    text: String,
    vtt: String,
    /// The files with it. Their check values come from the bytes that were
    /// read, so a file that changes or goes afterwards is noticed.
    files: Vec<SavedFile>,
}

impl Output {
    fn read(heard: &Path, output_base: &Path) -> io::Result<Self> {
        let mut files = Vec::new();
        let mut read = |extension| -> io::Result<Option<String>> {
            let path = path_with_added_extension(output_base, extension);
            let bytes = match fs::read(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                bytes => bytes?,
            };
            let file = path.strip_prefix(heard).unwrap_or(&path);
            files.push(SavedFile {
                file: file.to_string_lossy().into_owned(),
                check: check_value(&bytes),
            });
            let text = String::from_utf8(bytes);
            text.map(Some)
                .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))
        };
        let (text, vtt, _) = (read("txt")?, read("vtt")?, read("json")?);
        let text = text
            .or_else(|| vtt.as_deref().map(vtt_text))
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    "The recognizer finished, but it wrote no .txt or .vtt file.",
                )
            })?;
        Ok(Self {
            text,
            vtt: vtt.unwrap_or_default(),
            files,
        })
    }
}

/// Every word of a VTT file, also under a line with a time that cannot be read.
fn vtt_text(content: &str) -> String {
    content
        .lines()
        .filter(|line| !line.starts_with("WEBVTT") && !line.contains("-->"))
        .map(strip_vtt_markup)
        .collect::<Vec<_>>()
        .join("\n")
}

/// What is compared to see whether two forms of a text have the same words.
fn letters(text: &str) -> impl Iterator<Item = char> + '_ {
    text.chars().filter(|letter| letter.is_alphanumeric())
}

/// False for a sign such as `[BLANK_AUDIO]` or `(music)`.
fn has_spoken_words(text: &str) -> bool {
    let text = text.trim();
    let is_sign = (text.starts_with('[') && text.ends_with(']'))
        || (text.starts_with('(') && text.ends_with(')'));
    !is_sign && letters(text).next().is_some()
}

fn parse_vtt_segments_with_offset(
    track: &'static str,
    content: &str,
    offset_ms: u64,
) -> io::Result<Vec<TranscriptSegment>> {
    let mut segments = Vec::new();
    let mut lines = content.lines().peekable();

    while let Some(line) = lines.next() {
        let Some((start, end)) = parse_vtt_timing(line) else {
            continue;
        };

        let mut text_lines = Vec::new();
        while let Some(next) = lines.peek() {
            if next.trim().is_empty() {
                let _ = lines.next();
                break;
            }
            text_lines.push(lines.next().unwrap_or_default().trim().to_string());
        }

        let text = clean_transcript_text(&strip_vtt_markup(&text_lines.join(" ")));
        if text.is_empty() || end < start {
            continue;
        }
        let (Some(start_ms), Some(end_ms)) =
            (start.checked_add(offset_ms), end.checked_add(offset_ms))
        else {
            continue;
        };
        segments.push(TranscriptSegment {
            start_ms,
            end_ms,
            track,
            text,
        });
    }

    Ok(segments)
}

fn clean_transcript_text(text: &str) -> String {
    let mut clean = text.trim();
    while let Some(stripped) = clean.strip_prefix(">>") {
        clean = stripped.trim_start();
    }
    clean.to_string()
}

fn strip_vtt_markup(text: &str) -> String {
    let mut stripped = String::with_capacity(text.len());
    let mut in_tag = false;
    for ch in text.chars() {
        match ch {
            '<' => in_tag = true,
            '>' => in_tag = false,
            _ if !in_tag => stripped.push(ch),
            _ => {}
        }
    }
    stripped
}

fn clean_whisper_text_block(text: &str) -> String {
    text.lines()
        .map(clean_transcript_text)
        .filter(|line| !line.is_empty())
        .collect::<Vec<_>>()
        .join("\n")
}

fn parse_vtt_timing(line: &str) -> Option<(u64, u64)> {
    let (start, rest) = line.split_once(" --> ")?;
    let end = rest.split_whitespace().next()?;
    Some((parse_vtt_time(start)?, parse_vtt_time(end)?))
}

fn parse_vtt_time(value: &str) -> Option<u64> {
    let mut parts = value.trim().split(':').collect::<Vec<_>>();
    if parts.len() == 2 {
        parts.insert(0, "0");
    }
    if parts.len() != 3 {
        return None;
    }

    let hours: u64 = parts[0].parse().ok()?;
    let minutes: u64 = parts[1].parse().ok()?;
    let (seconds, fraction) = parts[2].split_once('.')?;
    let seconds: u64 = seconds.parse().ok()?;
    let millis = fractional_seconds_to_millis(fraction)?;

    hours
        .checked_mul(3_600_000)?
        .checked_add(minutes.checked_mul(60_000)?)?
        .checked_add(seconds.checked_mul(1_000)?)?
        .checked_add(millis)
}

/// A WebVTT fraction is a fraction of a second. `5` is 500 ms, `50` is 500 ms,
/// and `500` is 500 ms. Extra digits round to the nearest millisecond.
fn fractional_seconds_to_millis(fraction: &str) -> Option<u64> {
    if fraction.is_empty() || !fraction.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    if fraction.len() <= 3 {
        let value: u64 = fraction.parse().ok()?;
        return Some(value * 10u64.pow((3 - fraction.len()) as u32));
    }
    let millis: u64 = fraction.get(..3)?.parse().ok()?;
    let round_up = fraction.as_bytes().get(3).is_some_and(|byte| *byte >= b'5');
    Some(millis + u64::from(round_up))
}

fn path_with_added_extension(path: &Path, extension: &str) -> PathBuf {
    let mut value = OsString::from(path.as_os_str());
    value.push(".");
    value.push(extension);
    PathBuf::from(value)
}

fn write_debug_outputs(
    debug_dir: &Path,
    title: &str,
    engine: TranscriptionEngine,
    model_label: &str,
    conversation: &Conversation,
    sections: &[String],
) -> io::Result<()> {
    let segments = conversation.segments;
    fs::create_dir_all(debug_dir)?;

    fs::write(
        debug_dir.join("combined-timeline.md"),
        combined_timeline_debug_markdown(title, engine, model_label, segments),
    )?;
    fs::write(
        debug_dir.join("raw-tracks.md"),
        raw_tracks_debug_markdown(title, engine, model_label, sections),
    )?;
    fs::write(
        debug_dir.join("full-debug-transcript.md"),
        full_debug_transcript_markdown(title, engine, model_label, conversation, sections),
    )?;

    Ok(())
}

fn write_transcription_timing(
    debug_dir: &Path,
    engine: TranscriptionEngine,
    model_label: &str,
    stages: &[(String, Duration)],
    total: Duration,
) -> io::Result<()> {
    let mut markdown = format!(
        "# Transcription timing\n\nEngine: `{}`\nModel: `{model_label}`\n\n",
        engine.as_str()
    );
    for (name, duration) in stages {
        markdown.push_str(&format!("- {name}: {}\n", format_duration(*duration)));
    }
    markdown.push_str(&format!("- total: {}\n", format_duration(total)));
    fs::write(debug_dir.join("timing.md"), markdown)
}

fn format_duration(duration: Duration) -> String {
    let millis = duration.as_millis();
    if millis >= 10_000 {
        format!("{:.1}s", duration.as_secs_f64())
    } else {
        format!("{millis}ms")
    }
}

fn transcript_header(engine: TranscriptionEngine, model_label: &str) -> String {
    let mut header = format!(
        "Generated by local {} transcription at Unix time {}.\n\nEngine: `{}`\nModel: `{model_label}`",
        engine.display_name(),
        unix_timestamp(),
        engine.as_str(),
    );
    if let Some(line) = parakeet_attribution_line(engine, model_label) {
        header.push('\n');
        header.push_str(line);
    }
    header
}

fn parakeet_attribution_line(
    engine: TranscriptionEngine,
    model_label: &str,
) -> Option<&'static str> {
    if !matches!(engine, TranscriptionEngine::Parakeet) {
        return None;
    }
    let id = model_label.trim();
    if id.contains("parakeet-tdt-0.6b-v3") {
        Some("Attribution: NVIDIA Parakeet TDT 0.6B v3 (CC-BY-4.0)")
    } else if id.starts_with("nvidia/parakeet") || id.starts_with("mlx-community/parakeet") {
        Some("Attribution: NVIDIA Parakeet weights (CC-BY-4.0)")
    } else {
        None
    }
}

fn transcript_markdown(
    title: &str,
    engine: TranscriptionEngine,
    model_label: &str,
    conversation: &Conversation,
) -> String {
    let clean_timeline = clean_conversation_markdown(conversation);
    format!(
        "# Transcript: {title}\n\n{}\n\n{}{}",
        transcript_header(engine, model_label),
        earlier_note(conversation.earlier),
        if clean_timeline.is_empty() {
            "_No clean transcript text returned._\n"
        } else {
            &clean_timeline
        }
    )
}

fn earlier_note(files: &[String]) -> String {
    if files.is_empty() {
        return String::new();
    }
    let names: Vec<String> = files.iter().map(|name| format!("`{name}`")).collect();
    format!("{EARLIER_NOTE_START}{}._\n\n", names.join(", "))
}

fn combined_timeline_debug_markdown(
    title: &str,
    engine: TranscriptionEngine,
    model_label: &str,
    segments: &[TranscriptSegment],
) -> String {
    format!(
        "# Combined Timeline Debug: {title}\n\n{}\n\n{}",
        transcript_header(engine, model_label),
        combined_timeline_markdown(segments)
    )
}

fn raw_tracks_debug_markdown(
    title: &str,
    engine: TranscriptionEngine,
    model_label: &str,
    sections: &[String],
) -> String {
    format!(
        "# Raw Track Transcripts: {title}\n\n{}\n\n{}\n",
        transcript_header(engine, model_label),
        sections.join("\n")
    )
}

fn full_debug_transcript_markdown(
    title: &str,
    engine: TranscriptionEngine,
    model_label: &str,
    conversation: &Conversation,
    sections: &[String],
) -> String {
    let clean_timeline = clean_conversation_markdown(conversation);
    let timeline = combined_timeline_markdown(conversation.segments);
    format!(
        "# Full Debug Transcript: {title}\n\n{}\n\n{}{}{}\n",
        transcript_header(engine, model_label),
        clean_timeline,
        timeline,
        sections.join("\n")
    )
}

fn clean_conversation_markdown(conversation: &Conversation) -> String {
    let kept = conversation.kept;
    let CleanConversation {
        kept: clean_segments,
        bleed: suppressed_count,
        left_out,
    } = clean_conversation_segments(conversation.segments, conversation.audio);
    // Lines that were left out are still shown, even when nothing else is.
    if clean_segments.is_empty()
        && left_out.is_empty()
        && kept.lines.is_empty()
        && kept.left_out.is_empty()
    {
        return String::new();
    }

    let mut markdown = String::from("## Clean Conversation\n\n");
    if clean_segments.is_empty() && kept.lines.is_empty() {
        markdown.push_str("_No conversation lines remain._\n");
    }
    let new_line = |segment: TranscriptSegment, speaker: &str| NewLine {
        span_ms: (segment.start_ms, segment.end_ms),
        track: segment.track,
        text: format!(
            "- [{} - {}] {speaker}{}",
            format_timestamp(segment.start_ms),
            format_timestamp(segment.end_ms),
            segment.text
        ),
    };
    let new_lines = clean_segments
        .into_iter()
        .map(|segment| {
            let speaker = format!("**{}:** ", segment.track);
            new_line(segment, &speaker)
        })
        .collect();
    for line in merge(&kept.lines, new_lines) {
        markdown.push_str(&format!("{line}\n"));
    }

    if suppressed_count > 0 {
        markdown.push_str(&format!(
            "\n_Suppressed {suppressed_count} likely duplicate mic segment"
        ));
        if suppressed_count == 1 {
            markdown.push_str(" caused by speaker bleed._\n");
        } else {
            markdown.push_str("s caused by speaker bleed._\n");
        }
    }
    let left_out = merge(
        &kept.left_out,
        left_out
            .into_iter()
            .map(|segment| new_line(segment, ""))
            .collect(),
    );
    let left_out_count = left_out.len();
    if left_out_count > 0 {
        // Listed, not only counted: a very quiet voice measures the same as
        // words made up from room noise, and nothing should vanish unseen.
        // No speaker label, so these are not read as lines of the conversation.
        let lines = if left_out_count == 1 { "line" } else { "lines" };
        markdown.push_str(&format!(
            "\n{LEFT_OUT_NOTE_START}{left_out_count} mic {lines} with no speech under them. Most likely the recognizer made the words up from room noise; a very quiet voice is the other possibility:_\n\n"
        ));
        for line in &left_out {
            markdown.push_str(&format!("{line}\n"));
        }
    }

    markdown.push('\n');
    markdown
}

/// How far a line can go past the end of its audio and still belong to it.
/// Whisper can round the end of a line up to the next full second.
const LINE_OVERRUN_MS: u64 = 1_000;

/// The timed lines of a session, with what the audio says about the mic's, and
/// the lines kept from takes whose audio is gone.
struct Conversation<'a> {
    segments: &'a [TranscriptSegment],
    audio: &'a MicAudio,
    kept: &'a KeptTranscript,
    /// The files with the text of earlier versions.
    earlier: &'a [String],
}

/// What the audio says about one mic line.
#[derive(Debug, Clone, Copy, PartialEq)]
enum AudioVerdict {
    /// The mic's audio never rises above the room, or the line has no words.
    NoSpeech,
    /// The call side is silent during the line, so the mic heard the user.
    CallSilent,
    /// The mic's loudness follows the call's: the far side, from the speakers.
    Bleed,
    /// The mic heard something that is not the call.
    OwnVoice,
    /// The audio cannot say. The words decide, as they did before.
    Unsure,
}

/// A mic line whose loudness follows the call's this closely may be bleed...
const BLEED_FOLLOW: f32 = 0.55;
/// ...when no more than this share of it is left after the call's sound is
/// cancelled out. More than that, and something else was heard: the user.
const BLEED_LEFT_OVER: f32 = 0.30;
/// Under this the mic heard something other than the call.
const OWN_VOICE_FOLLOW: f32 = 0.30;
/// A line is made up from silence when less than this share of it is loud...
const NO_SPEECH_LOUD_SHARE: f32 = 0.15;
/// ...and its level is less than this far over the quiet level of its part.
const NO_SPEECH_OVER_QUIET_DB: f32 = 6.0;

/// How closely a mic line follows the call: with the mic where the timeline
/// put it, and in a wider search that finds a track placed wrong.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Follows {
    near: f32,
    wide: f32,
}

/// Decides one mic line from what was measured. `call_silent`, `follows`,
/// and `left_over` are None when the tracks could not be compared.
///
/// A line is dropped as bleed only when two measurements agree: its loudness
/// follows the call's, and cancelling the call's sound leaves little of it.
/// The first alone is fooled when loud speakers drown the user's voice.
fn audio_verdict(
    words: usize,
    rise: Option<Rise>,
    call_silent: Option<bool>,
    follows: Option<Follows>,
    left_over: Option<f32>,
) -> AudioVerdict {
    let never_rises = rise.is_some_and(|rise| {
        rise.loud_share < NO_SPEECH_LOUD_SHARE && rise.over_quiet_db < NO_SPEECH_OVER_QUIET_DB
    });
    if words == 0 || never_rises {
        return AudioVerdict::NoSpeech;
    }
    match (call_silent, follows) {
        (Some(true), _) => AudioVerdict::CallSilent,
        (Some(false), Some(follows)) if follows.near >= BLEED_FOLLOW => {
            if left_over.is_some_and(|share| share <= BLEED_LEFT_OVER) {
                AudioVerdict::Bleed
            } else {
                // The line sounds like the call, and something else is in
                // it too, or the cancelling could not tell. Let the words
                // trim the call's phrases and keep the rest.
                AudioVerdict::Unsure
            }
        }
        // The same sound, but not where the timeline put it: the placement
        // is off, so the audio cannot speak for this line.
        (Some(false), Some(follows)) if follows.wide >= BLEED_FOLLOW => AudioVerdict::Unsure,
        (Some(false), Some(follows)) if follows.near < OWN_VOICE_FOLLOW => AudioVerdict::OwnVoice,
        _ => AudioVerdict::Unsure,
    }
}

#[derive(Debug, Clone, Copy)]
struct LineAudio {
    verdict: AudioVerdict,
    rise: Option<Rise>,
    call_silent: Option<bool>,
    follows: Option<Follows>,
    left_over: Option<f32>,
}

/// What the audio says about each mic line, keyed by the line's times.
/// Empty when nothing could be measured; every line is then `Unsure`.
#[derive(Debug, Default)]
struct MicAudio {
    lines: std::collections::HashMap<(u64, u64), LineAudio>,
}

impl MicAudio {
    fn measure(
        segments: &[TranscriptSegment],
        timeline: &TimelinePlan,
        mic: Option<&Loudness>,
        call: Option<&Loudness>,
        mic_without_call: Option<&Loudness>,
    ) -> Self {
        let Some(mic) = mic else {
            return Self::default();
        };
        // The two tracks can be compared only when they share a clock.
        let call = call.filter(|_| timeline.fallback.is_none());
        let quiet_levels: Vec<Option<f32>> = timeline
            .mic_part_spans
            .iter()
            .map(|(start, end)| mic.quiet_level(*start, *end))
            .collect();

        let mut lines = std::collections::HashMap::new();
        for segment in segments.iter().filter(|segment| segment.track == "mic") {
            if segment.end_ms < segment.start_ms {
                continue;
            }
            // The line's times on the mic track's own audio.
            let start = segment.start_ms.saturating_sub(timeline.mic.offset_ms);
            let end = segment.end_ms.saturating_sub(timeline.mic.offset_ms);
            let middle = start + (end - start) / 2;
            let quiet = timeline
                .mic_part_spans
                .iter()
                .position(|(part_start, part_end)| (*part_start..*part_end).contains(&middle))
                .and_then(|part| quiet_levels[part]);
            let rise = quiet.and_then(|quiet| mic.rise(start, end, quiet));
            let left_over = quiet
                .zip(mic_without_call)
                .and_then(|(quiet, cancelled)| left_over_share(mic, cancelled, start, end, quiet));
            let (call_silent, follows) = match call {
                // The call track had not started when the line ended.
                Some(_) if segment.end_ms <= timeline.call.offset_ms => (Some(true), None),
                // The line began before the call track did. The two windows
                // would not cover the same moments, so the audio does not
                // speak for this line and the words decide.
                Some(_) if segment.start_ms < timeline.call.offset_ms => (None, None),
                Some(call) => {
                    let call_start = segment.start_ms - timeline.call.offset_ms;
                    let call_end = segment.end_ms - timeline.call.offset_ms;
                    let length = call_end - call_start;
                    let near = follow(mic, start, call, call_start, length, NEAR_LAG_MS);
                    let wide = follow(mic, start, call, call_start, length, WIDE_LAG_MS);
                    (
                        Some(call.is_silent(call_start, call_end)),
                        near.zip(wide).map(|(near, wide)| Follows { near, wide }),
                    )
                }
                None => (None, None),
            };
            // Any script counts: the word tokenizer of the text rules keeps
            // only ASCII and would call a line of Chinese or Russian empty.
            let words = segment
                .text
                .split_whitespace()
                .filter(|word| word.chars().any(char::is_alphanumeric))
                .count();
            lines.insert(
                (segment.start_ms, segment.end_ms),
                LineAudio {
                    verdict: audio_verdict(words, rise, call_silent, follows, left_over),
                    rise,
                    call_silent,
                    follows,
                    left_over,
                },
            );
        }
        Self { lines }
    }

    fn verdict(&self, segment: &TranscriptSegment) -> AudioVerdict {
        if segment.track != "mic" {
            return AudioVerdict::Unsure;
        }
        self.lines
            .get(&(segment.start_ms, segment.end_ms))
            .map_or(AudioVerdict::Unsure, |line| line.verdict)
    }

    /// One line per mic line for the debug transcript: what was measured and
    /// which rule decided.
    fn debug_section(&self, segments: &[TranscriptSegment]) -> String {
        let mut section = String::from("## Mic Lines and the Audio\n\n");
        if self.lines.is_empty() {
            section.push_str("The mic audio was not measured. The words alone decided.\n");
            return section;
        }
        let mut mic_lines: Vec<&TranscriptSegment> = segments
            .iter()
            .filter(|segment| segment.track == "mic")
            .collect();
        mic_lines.sort_by_key(|segment| (segment.start_ms, segment.end_ms));
        for segment in mic_lines {
            let Some(line) = self.lines.get(&(segment.start_ms, segment.end_ms)) else {
                continue;
            };
            let decision = match line.verdict {
                AudioVerdict::NoSpeech => "left out, no speech under it",
                AudioVerdict::CallSilent => "kept, the call side is silent",
                AudioVerdict::Bleed => "dropped as bleed",
                AudioVerdict::OwnVoice => "kept, not the call's sound",
                AudioVerdict::Unsure => "the words decide",
            };
            let left_over = line.left_over.map_or("not measured".to_string(), |share| {
                format!("{:.0}%", share * 100.0)
            });
            let follows = line.follows.map_or("not compared".to_string(), |value| {
                format!("{:.2} (wide search {:.2})", value.near, value.wide)
            });
            let rise = line.rise.map_or("not measured".to_string(), |rise| {
                format!(
                    "{:.0}% loud, {:.1} dB over quiet",
                    rise.loud_share * 100.0,
                    rise.over_quiet_db
                )
            });
            let call = match line.call_silent {
                Some(true) => "silent",
                Some(false) => "speaking",
                None => "not compared",
            };
            section.push_str(&format!(
                "- [{} - {}] {decision}. Follows the call: {follows}. Left after cancelling the call: {left_over}. Call side: {call}. Mic: {rise}.\n",
                format_timestamp(segment.start_ms),
                format_timestamp(segment.end_ms),
            ));
        }
        section
    }
}

/// How the note above the left-out lines begins in transcript.md. The
/// analysis prompt finds the list by it and leaves the list out.
pub(crate) const LEFT_OUT_NOTE_START: &str = "_Left out ";

/// The lines that stay, how many mic lines went as bleed, and the mic lines
/// left out because no speech was found under them. Those are listed in the
/// transcript: a very quiet voice measures the same as made-up words.
struct CleanConversation {
    kept: Vec<TranscriptSegment>,
    bleed: usize,
    left_out: Vec<TranscriptSegment>,
}

fn clean_conversation_segments(
    segments: &[TranscriptSegment],
    audio: &MicAudio,
) -> CleanConversation {
    // The word thresholds were tuned on Whisper segment sizes. They decide
    // only where the audio cannot.
    let mut sorted = segments.to_vec();
    sorted.sort_by_key(|segment| (segment.start_ms, segment.end_ms, segment.track));

    let mut kept = Vec::new();
    let mut bleed = 0;
    let mut left_out = Vec::new();
    for segment in &sorted {
        let candidate = clean_segment_text(segment, &sorted);
        match audio.verdict(segment) {
            AudioVerdict::NoSpeech => left_out.push(segment.clone()),
            AudioVerdict::Bleed => bleed += 1,
            // The user spoke. Keep the line as it was heard, whatever its
            // words are: no trimming of phrases the call also said.
            AudioVerdict::CallSilent | AudioVerdict::OwnVoice => kept.push(segment.clone()),
            AudioVerdict::Unsure => {
                if is_likely_duplicate_mic_segment(segment, &sorted)
                    || is_low_value_mic_filler(&candidate, &sorted)
                    || is_repeated_mic_loop(&candidate, &kept)
                {
                    bleed += 1;
                } else {
                    kept.push(candidate);
                }
            }
        }
    }

    CleanConversation {
        kept,
        bleed,
        left_out,
    }
}

fn clean_segment_text(
    segment: &TranscriptSegment,
    all_segments: &[TranscriptSegment],
) -> TranscriptSegment {
    if segment.track != "mic" {
        return segment.clone();
    }

    let Some(call_context) = call_context_for_mic_segment(segment, all_segments) else {
        return segment.clone();
    };

    let Some(clean_text) = mic_text_without_call_context(&segment.text, &call_context) else {
        return segment.clone();
    };

    TranscriptSegment {
        text: clean_text,
        ..segment.clone()
    }
}

fn is_likely_duplicate_mic_segment(
    segment: &TranscriptSegment,
    all_segments: &[TranscriptSegment],
) -> bool {
    if segment.track != "mic" {
        return false;
    }

    let Some(call_context) = call_context_for_mic_segment(segment, all_segments) else {
        return false;
    };

    if !is_likely_duplicate_text(&segment.text, &call_context) {
        return false;
    }

    mic_text_without_call_context(&segment.text, &call_context)
        .map(|text| meaningful_token_count(&text) < 2 || normalized_tokens(&text).len() < 6)
        .unwrap_or(true)
}

fn is_low_value_mic_filler(
    segment: &TranscriptSegment,
    all_segments: &[TranscriptSegment],
) -> bool {
    if segment.track != "mic" || !has_nearby_call_segment(segment, all_segments) {
        return false;
    }

    let tokens = normalized_tokens(&segment.text);
    if tokens.is_empty() || tokens.len() > 3 {
        return false;
    }

    tokens.iter().all(|token| {
        matches!(
            token.as_str(),
            "yeah" | "yes" | "yep" | "ok" | "okay" | "right" | "sure" | "mm" | "hmm"
        )
    })
}

fn is_repeated_mic_loop(segment: &TranscriptSegment, clean_segments: &[TranscriptSegment]) -> bool {
    if segment.track != "mic" {
        return false;
    }

    let segment_tokens = normalized_tokens(&segment.text);
    if segment_tokens.len() < 4 {
        return false;
    }

    clean_segments
        .iter()
        .rev()
        .filter(|candidate| candidate.track == "mic")
        .take(8)
        .any(|candidate| {
            let within_loop_window = segment.start_ms.saturating_sub(candidate.end_ms) <= 45_000;
            within_loop_window && is_likely_duplicate_text(&segment.text, &candidate.text)
        })
}

fn call_context_for_mic_segment(
    segment: &TranscriptSegment,
    all_segments: &[TranscriptSegment],
) -> Option<String> {
    let has_overlapping_call_segment = all_segments
        .iter()
        .filter(|candidate| candidate.track == "call")
        .any(|candidate| segments_temporally_overlap(segment, candidate));

    if !has_overlapping_call_segment {
        return None;
    }

    let nearby_call_segments = all_segments
        .iter()
        .filter(|candidate| candidate.track == "call")
        .filter(|candidate| segments_are_near(segment, candidate))
        .collect::<Vec<_>>();

    if nearby_call_segments.is_empty() {
        return None;
    }

    Some(
        nearby_call_segments
            .iter()
            .map(|candidate| candidate.text.as_str())
            .collect::<Vec<_>>()
            .join(" "),
    )
}

fn has_nearby_call_segment(
    segment: &TranscriptSegment,
    all_segments: &[TranscriptSegment],
) -> bool {
    all_segments
        .iter()
        .filter(|candidate| candidate.track == "call")
        .any(|candidate| segments_are_near(segment, candidate))
}

fn segments_temporally_overlap(a: &TranscriptSegment, b: &TranscriptSegment) -> bool {
    let overlap_start = a.start_ms.max(b.start_ms);
    let overlap_end = a.end_ms.min(b.end_ms);
    if overlap_end <= overlap_start {
        return false;
    }

    let overlap = overlap_end - overlap_start;
    let shortest = segment_duration(a).min(segment_duration(b));
    if shortest == 0 {
        return false;
    }

    overlap >= 500 && (overlap as f64 / shortest as f64) >= 0.40
}

fn segments_are_near(a: &TranscriptSegment, b: &TranscriptSegment) -> bool {
    const CONTEXT_WINDOW_MS: u64 = 1_500;

    let a_start = a.start_ms.saturating_sub(CONTEXT_WINDOW_MS);
    let a_end = a.end_ms.saturating_add(CONTEXT_WINDOW_MS);

    a_start <= b.end_ms && b.start_ms <= a_end
}

fn segment_duration(segment: &TranscriptSegment) -> u64 {
    segment.end_ms.saturating_sub(segment.start_ms)
}

fn is_likely_duplicate_text(mic_text: &str, call_text: &str) -> bool {
    let mic_tokens = normalized_tokens(mic_text);
    let call_tokens = normalized_tokens(call_text);

    if mic_tokens.len() < 4 || call_tokens.len() < 4 {
        return false;
    }

    let intersection = multiset_intersection_count(&mic_tokens, &call_tokens);
    let f1_similarity = (2.0 * intersection as f64) / (mic_tokens.len() + call_tokens.len()) as f64;
    let mic_containment = intersection as f64 / mic_tokens.len() as f64;
    let mic_unique_count = mic_tokens.len().saturating_sub(intersection);

    f1_similarity >= 0.82 || (mic_containment >= 0.80 && mic_unique_count <= 3)
}

fn mic_text_without_call_context(mic_text: &str, call_text: &str) -> Option<String> {
    let mic_tokens = text_tokens(mic_text);
    let call_tokens = normalized_tokens(call_text);

    if mic_tokens.len() < 4 || call_tokens.len() < 4 {
        return None;
    }

    let mut removed = vec![false; mic_tokens.len()];
    let mut removed_count = 0;

    while let Some((start, len)) =
        longest_common_unremoved_block(&mic_tokens, &call_tokens, &removed)
    {
        if len < 4 {
            break;
        }

        for was_removed in removed.iter_mut().skip(start).take(len) {
            *was_removed = true;
            removed_count += 1;
        }
    }

    let kept = mic_tokens
        .into_iter()
        .enumerate()
        .filter_map(|(index, token)| (!removed[index]).then_some(token.original))
        .collect::<Vec<_>>();

    if removed_count == 0 || kept.len() < 3 {
        return None;
    }

    let clean_text = kept.join(" ").trim().to_string();
    if clean_text.is_empty() || clean_text == mic_text.trim() {
        None
    } else {
        Some(clean_text)
    }
}

fn longest_common_unremoved_block(
    mic_tokens: &[TextToken],
    call_tokens: &[String],
    removed: &[bool],
) -> Option<(usize, usize)> {
    let mut best_start = 0;
    let mut best_len = 0;

    for mic_start in 0..mic_tokens.len() {
        if removed[mic_start] {
            continue;
        }

        for call_start in 0..call_tokens.len() {
            let mut len = 0;
            while mic_start + len < mic_tokens.len()
                && call_start + len < call_tokens.len()
                && !removed[mic_start + len]
                && mic_tokens[mic_start + len].normalized == call_tokens[call_start + len]
            {
                len += 1;
            }

            if len > best_len {
                best_start = mic_start;
                best_len = len;
            }
        }
    }

    (best_len > 0).then_some((best_start, best_len))
}

pub(crate) fn normalized_tokens(text: &str) -> Vec<String> {
    text_tokens(text)
        .into_iter()
        .map(|token| token.normalized)
        .collect()
}

#[derive(Debug)]
struct TextToken {
    normalized: String,
    original: String,
}

fn text_tokens(text: &str) -> Vec<TextToken> {
    text.split_whitespace()
        .filter_map(|token| {
            let normalized = normalize_token(token)?;
            Some(TextToken {
                normalized,
                original: token.to_string(),
            })
        })
        .collect()
}

fn normalize_token(token: &str) -> Option<String> {
    let normalized = token
        .trim_matches(|ch: char| !ch.is_ascii_alphanumeric() && ch != '\'')
        .to_ascii_lowercase();

    if normalized.is_empty() {
        None
    } else {
        Some(normalized)
    }
}

fn meaningful_token_count(text: &str) -> usize {
    const STOPWORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "did", "for", "he", "i", "in", "is", "it", "me",
        "of", "or", "so", "that", "the", "then", "there", "to", "um", "we", "what", "with", "you",
    ];

    normalized_tokens(text)
        .into_iter()
        .filter(|token| !STOPWORDS.contains(&token.as_str()))
        .count()
}

pub(crate) fn multiset_intersection_count(left: &[String], right: &[String]) -> usize {
    let mut right_tokens = right.to_vec();
    let mut count = 0;

    for token in left {
        if let Some(index) = right_tokens.iter().position(|candidate| candidate == token) {
            right_tokens.swap_remove(index);
            count += 1;
        }
    }

    count
}

fn combined_timeline_markdown(segments: &[TranscriptSegment]) -> String {
    if segments.is_empty() {
        return String::new();
    }

    let mut sorted = segments.to_vec();
    sorted.sort_by_key(|segment| (segment.start_ms, segment.end_ms, segment.track));

    let mut markdown = String::from("## Combined Timeline\n\n");
    for segment in sorted {
        markdown.push_str(&format!(
            "- [{} - {}] **{}:** {}\n",
            format_timestamp(segment.start_ms),
            format_timestamp(segment.end_ms),
            segment.track,
            segment.text
        ));
    }
    markdown.push('\n');
    markdown
}

fn format_timestamp(ms: u64) -> String {
    let total_seconds = ms / 1000;
    let millis = ms % 1000;
    let minutes = total_seconds / 60;
    let seconds = total_seconds % 60;
    format!("{minutes:02}:{seconds:02}.{millis:03}")
}

fn unix_timestamp() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::{
        apple_fallback_reason, clean_conversation_segments, clean_transcript_text,
        clean_whisper_text_block, format_bytes, format_model_download_label, format_timestamp,
        huggingface_repo_dir_name, parakeet_binary_doctor_level, parse_hf_progress_line,
        parse_vtt_segments_with_offset, path_with_added_extension, resolve_parakeet_model_id,
        DoctorCheckLevel, TrackSelection, TranscriptSegment, TranscriptionEngine,
        APPLE_SPEECH_MODEL_LABEL, DEFAULT_PARAKEET_MODEL,
    };
    use std::path::Path;
    use std::time::Duration;

    #[cfg(unix)]
    #[test]
    fn a_default_run_falls_back_when_apple_fails_on_audio() {
        use std::os::unix::fs::PermissionsExt;

        let dir =
            std::env::temp_dir().join(format!("recall-apple-chunk-failure-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // Stands in for the helper: passes nothing back and exits non-zero.
        let helper = dir.join("recall-capture");
        std::fs::write(
            &helper,
            "#!/bin/sh\necho 'speech assets unusable' >&2\nexit 1\n",
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o755)).unwrap();

        let engine = super::AsrEngine::Apple { helper };
        let error = engine
            .transcribe_chunk(&dir.join("chunk.wav"), &dir.join("out/chunk"))
            .unwrap_err();
        assert_eq!(error.to_string(), "speech assets unusable");

        let mut options = super::TranscribeOptions {
            target: super::TranscribeTarget::Latest,
            track: TrackSelection::Both,
            storage_dir: None,
            engine: TranscriptionEngine::Apple,
            ffmpeg_bin: None,
            model_path: None,
            whisper_bin: None,
            parakeet_bin: None,
            parakeet_model: None,
            parakeet_cache_dir: None,
            chunk_seconds: 600,
            keep_wav: false,
            require_parakeet: false,
            require_apple: false,
            generation: None,
            keep_audio: true,
            session_is_open: false,
        };
        assert!(super::apple_failure_can_fall_back(&options, &error));
        // `--engine apple` asked for Apple and nothing else.
        options.require_apple = true;
        assert!(!super::apple_failure_can_fall_back(&options, &error));
        // Other failures, such as a missing ffmpeg, are not a reason to switch engines.
        options.require_apple = false;
        let unrelated = std::io::Error::other("ffmpeg failed");
        assert!(!super::apple_failure_can_fall_back(&options, &unrelated));

        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn the_audio_decides_a_mic_line_before_the_words_do() {
        use super::{audio_verdict, AudioVerdict, Follows};
        use crate::loudness::Rise;
        let speech = Some(Rise {
            loud_share: 0.6,
            over_quiet_db: 12.0,
        });
        // Cancelling the call left little of the line: nothing else was heard.
        const CLEAN: Option<f32> = Some(0.1);
        // The same score near and wide: the tracks are placed right.
        let follows = |score: f32| {
            Some(Follows {
                near: score,
                wide: score,
            })
        };
        // The call side is silent: the user spoke, whatever the match says.
        assert_eq!(
            audio_verdict(3, speech, Some(true), follows(0.9), CLEAN),
            AudioVerdict::CallSilent
        );
        // The mic follows the call: bleed, however short or garbled the words.
        assert_eq!(
            audio_verdict(1, speech, Some(false), follows(0.55), CLEAN),
            AudioVerdict::Bleed
        );
        // The mic heard something else while the call spoke.
        assert_eq!(
            audio_verdict(5, speech, Some(false), follows(0.29), CLEAN),
            AudioVerdict::OwnVoice
        );
        // In between, or not compared: the words decide.
        assert_eq!(
            audio_verdict(5, speech, Some(false), follows(0.4), CLEAN),
            AudioVerdict::Unsure
        );
        // The line follows the call, yet much of it is left once the call is
        // cancelled: the user spoke over loud speakers. The measured case:
        // "Aaron Rogers." followed at 0.86 with 71% left over. Not bleed.
        assert_eq!(
            audio_verdict(2, speech, Some(false), follows(0.86), Some(0.71)),
            AudioVerdict::Unsure
        );
        // At the limit it is still bleed; with no cancelling at all, never.
        assert_eq!(
            audio_verdict(2, speech, Some(false), follows(0.86), Some(0.30)),
            AudioVerdict::Bleed
        );
        assert_eq!(
            audio_verdict(2, speech, Some(false), follows(0.86), None),
            AudioVerdict::Unsure
        );
        // The mic follows the call only in the wide search: the tracks are
        // placed wrong, and a low near score must not be read as the user.
        let misplaced = Some(Follows {
            near: 0.1,
            wide: 0.8,
        });
        assert_eq!(
            audio_verdict(5, speech, Some(false), misplaced, CLEAN),
            AudioVerdict::Unsure
        );
        assert_eq!(
            audio_verdict(5, speech, Some(false), None, CLEAN),
            AudioVerdict::Unsure
        );
        assert_eq!(
            audio_verdict(5, speech, None, None, None),
            AudioVerdict::Unsure
        );
        assert_eq!(
            audio_verdict(5, None, None, None, None),
            AudioVerdict::Unsure
        );
    }

    #[test]
    fn a_line_with_no_speech_under_it_is_made_up() {
        use super::{audio_verdict, AudioVerdict};
        use crate::loudness::Rise;
        let rise = |loud_share, over_quiet_db| {
            Some(Rise {
                loud_share,
                over_quiet_db,
            })
        };
        // The room only: the numbers of the made-up lines in the test call.
        assert_eq!(
            audio_verdict(1, rise(0.02, 3.0), Some(true), None, None),
            AudioVerdict::NoSpeech
        );
        assert_eq!(
            audio_verdict(20, rise(0.11, 4.0), Some(false), None, None),
            AudioVerdict::NoSpeech
        );
        // Both must hold. A few loud moments, or a raised level, is speech.
        assert_eq!(
            audio_verdict(2, rise(0.27, 7.7), Some(true), None, None),
            AudioVerdict::CallSilent
        );
        assert_eq!(
            audio_verdict(2, rise(0.10, 6.5), Some(true), None, None),
            AudioVerdict::CallSilent
        );
        assert_eq!(
            audio_verdict(2, rise(0.20, 4.0), Some(true), None, None),
            AudioVerdict::CallSilent
        );
        // A line with no words in it, such as a lone full stop.
        assert_eq!(
            audio_verdict(0, rise(0.9, 30.0), Some(true), None, None),
            AudioVerdict::NoSpeech
        );
    }

    fn mic_line(start_ms: u64, end_ms: u64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            start_ms,
            end_ms,
            track: "mic",
            text: text.to_string(),
        }
    }

    fn call_line(start_ms: u64, end_ms: u64, text: &str) -> TranscriptSegment {
        TranscriptSegment {
            start_ms,
            end_ms,
            track: "call",
            text: text.to_string(),
        }
    }

    fn mic_audio(verdicts: &[((u64, u64), super::AudioVerdict)]) -> super::MicAudio {
        super::MicAudio {
            lines: verdicts
                .iter()
                .map(|(times, verdict)| {
                    (
                        *times,
                        super::LineAudio {
                            verdict: *verdict,
                            rise: None,
                            call_silent: None,
                            follows: None,
                            left_over: None,
                        },
                    )
                })
                .collect(),
        }
    }

    #[test]
    fn the_clean_conversation_follows_the_audio_verdicts() {
        use super::AudioVerdict;
        let segments = vec![
            mic_line(500, 3_000, "you."),
            call_line(
                10_000,
                14_000,
                "Second, trick or treating evolved from a medieval practice.",
            ),
            // Garbled bleed: the words alone would keep this.
            mic_line(
                10_100,
                14_200,
                "Second, stripper treating evolved from a medieval polling.",
            ),
            call_line(15_000, 15_800, "You got it."),
            mic_line(15_100, 15_700, "Got it."),
            // The user's own short reply beside a call line: the words alone
            // would drop it as filler.
            mic_line(16_000, 16_400, "Yeah."),
            // The user repeats the call's words while it speaks.
            call_line(20_000, 22_000, "light kept all night no ships lost"),
            mic_line(20_500, 22_500, "light kept all night no ships lost"),
            // The user answers with the call's phrase and more of their own.
            call_line(30_000, 32_000, "I think the window is open"),
            mic_line(31_000, 34_000, "the window is open but it is cold in here"),
            // Speech in a script the word rules cannot read.
            mic_line(40_000, 41_000, "你好"),
        ];
        let audio = mic_audio(&[
            ((500, 3_000), AudioVerdict::NoSpeech),
            ((10_100, 14_200), AudioVerdict::Bleed),
            ((15_100, 15_700), AudioVerdict::Bleed),
            ((16_000, 16_400), AudioVerdict::CallSilent),
            ((20_500, 22_500), AudioVerdict::OwnVoice),
            ((31_000, 34_000), AudioVerdict::OwnVoice),
            ((40_000, 41_000), AudioVerdict::CallSilent),
        ]);

        let cleaned = clean_conversation_segments(&segments, &audio);
        let mic_kept: Vec<&str> = cleaned
            .kept
            .iter()
            .filter(|segment| segment.track == "mic")
            .map(|segment| segment.text.as_str())
            .collect();
        assert_eq!(
            mic_kept,
            [
                "Yeah.",
                "light kept all night no ships lost",
                // Kept whole: the audio said the user spoke, so nothing is trimmed.
                "the window is open but it is cold in here",
                "你好",
            ]
        );
        assert_eq!(cleaned.bleed, 2);
        assert_eq!(cleaned.left_out.len(), 1);
        assert_eq!(cleaned.left_out[0].text, "you.");

        // With no audio to go on, the words decide as they did before: the
        // made-up line and "Got it." stay, the garbled bleed stays with the
        // call's phrases trimmed out of it, and both real replies are dropped.
        let by_words = clean_conversation_segments(&segments, &super::MicAudio::default());
        let mic_kept: Vec<&str> = by_words
            .kept
            .iter()
            .filter(|segment| segment.track == "mic")
            .map(|segment| segment.text.as_str())
            .collect();
        assert_eq!(
            mic_kept,
            [
                "you.",
                "Second, stripper polling.",
                "Got it.",
                // The words trim the call's phrase out of the reply.
                "but it is cold in here",
                "你好",
            ]
        );
        assert!(by_words.left_out.is_empty());

        let markdown = super::transcript_markdown(
            "Test",
            TranscriptionEngine::Apple,
            "SpeechAnalyzer",
            &super::Conversation {
                segments: &segments,
                audio: &audio,
                kept: &Default::default(),
                earlier: &[],
            },
        );
        assert!(markdown
            .contains("_Suppressed 2 likely duplicate mic segments caused by speaker bleed._"));
        // The left-out line is shown with its time and words, and without a
        // speaker label, so it is not taken for a line of the conversation.
        assert!(markdown.contains("_Left out 1 mic line with no speech under them."));
        assert!(markdown.contains("\n- [00:00.500 - 00:03.000] you.\n"));
        assert!(!markdown.contains("**mic:** you."));
        assert_eq!(
            crate::citations::timed_lines(&markdown)
                .iter()
                .filter(|line| line.text == "you.")
                .count(),
            0
        );
        assert!(audio.debug_section(&segments).contains("dropped as bleed"));

        // A session where every line was left out still shows them.
        let only_made_up = vec![mic_line(500, 3_000, "you.")];
        let markdown = super::transcript_markdown(
            "Test",
            TranscriptionEngine::Apple,
            "SpeechAnalyzer",
            &super::Conversation {
                segments: &only_made_up,
                audio: &audio,
                kept: &Default::default(),
                earlier: &[],
            },
        );
        assert!(markdown.contains("_No conversation lines remain._"));
        assert!(markdown.contains("\n- [00:00.500 - 00:03.000] you.\n"));
    }

    #[test]
    fn kept_lines_come_first_in_both_lists() {
        let segments = vec![
            mic_line(20_000, 22_000, "a new line"),
            mic_line(23_000, 24_000, "you."),
        ];
        let audio = mic_audio(&[((23_000, 24_000), super::AudioVerdict::NoSpeech)]);
        let old_line = |text: &str, span_ms| crate::old_transcript::OldLine {
            text: text.to_string(),
            span_ms: Some(span_ms),
        };
        let mut kept = crate::kept_transcript::KeptTranscript::default();
        kept.lines = vec![old_line(
            "- [00:01.000 - 00:02.000] **call:** an old line",
            (1_000, 2_000),
        )];
        kept.left_out = vec![old_line("- [00:03.000 - 00:04.000] bye.", (3_000, 4_000))];
        let markdown = super::clean_conversation_markdown(&super::Conversation {
            segments: &segments,
            audio: &audio,
            kept: &kept,
            earlier: &[],
        });
        assert!(markdown.starts_with(
            "## Clean Conversation\n\n- [00:01.000 - 00:02.000] **call:** an old line\n- [00:20.000 - 00:22.000] **mic:** a new line\n\n_Left out 2 mic lines "
        ), "{markdown}");
        assert!(
            markdown.ends_with(
                "\n\n- [00:03.000 - 00:04.000] bye.\n- [00:23.000 - 00:24.000] you.\n\n"
            ),
            "{markdown}"
        );
    }

    #[test]
    fn a_line_from_before_the_call_track_started_is_not_compared_against_it() {
        use super::{AudioVerdict, MicAudio, TimelinePlan};
        use crate::loudness::Loudness;
        use crate::timeline::TrackPlacement;
        // The call recorder started 2 s after the mic. Both tracks carry the
        // same steady pattern, so any line that is compared would look like bleed.
        let pattern: Vec<f32> = (0..1_000)
            .map(|i| if i % 9 < 5 { 0.05 } else { 0.002 })
            .collect();
        let mic = Loudness::from_frames(pattern.clone());
        let call = Loudness::from_frames(pattern[200..].to_vec());
        let timeline = TimelinePlan {
            call: TrackPlacement {
                offset_ms: 2_000,
                gaps: Vec::new(),
            },
            mic: TrackPlacement::default(),
            fallback: None,
            mic_part_spans: vec![(0, 10_000)],
            ..TimelinePlan::default()
        };
        let segments = vec![
            mic_line(200, 1_800, "said before the call track began"),
            mic_line(1_000, 4_000, "began before the call track did"),
            mic_line(4_000, 7_000, "wholly inside the call track"),
        ];
        // Cancelling explained everything, so only the alignment is in question.
        let cancelled = Loudness::from_frames(vec![0.002; 1_000]);
        let audio = MicAudio::measure(
            &segments,
            &timeline,
            Some(&mic),
            Some(&call),
            Some(&cancelled),
        );

        assert_eq!(audio.verdict(&segments[0]), AudioVerdict::CallSilent);
        assert_eq!(audio.verdict(&segments[1]), AudioVerdict::Unsure);
        assert_eq!(audio.verdict(&segments[2]), AudioVerdict::Bleed);
    }

    #[test]
    fn a_line_belongs_to_the_file_with_the_middle_of_it() {
        use crate::kept_transcript::AudioFile;
        let file = |name: &str, start_ms, end_ms| AudioFile {
            name: name.to_string(),
            track: "mic",
            take: 1,
            check: name.to_string(),
            start_ms: Some(start_ms),
            end_ms: Some(end_ms),
        };
        // Two seconds were lost between the second file and the third.
        let plan = super::TimelinePlan {
            files: vec![
                file("a", 0, 5_000),
                file("b", 5_000, 9_000),
                file("c", 11_000, 15_000),
            ],
            ..Default::default()
        };
        let with_words = |start_ms, end_ms, text| {
            let line = [mic_line(start_ms, end_ms, text)];
            [0, 1, 2].map(|index| plan.has_words(index, &line))
        };
        assert_eq!(with_words(1_000, 5_100, "first"), [true, false, false]);
        assert_eq!(with_words(4_980, 7_000, "early"), [false, true, false]);
        assert_eq!(with_words(9_100, 10_900, "pause"), [false; 3]);
        assert_eq!(with_words(14_000, 16_500, "last"), [false, false, true]);
        assert_eq!(with_words(1_000, 2_000, "[BLANK_AUDIO]"), [false; 3]);
    }

    #[test]
    fn part_spans_leave_room_for_the_silence_kept_between_parts() {
        assert_eq!(
            super::part_spans(&[19_820, 95_910, 5_160], &[1_499, 819]),
            [(0, 19_820), (21_319, 117_229), (118_048, 123_208)]
        );
        assert_eq!(
            super::part_spans(&[5_000, 2_000], &[]),
            [(0, 5_000), (5_000, 7_000)]
        );
        assert!(super::part_spans(&[], &[100]).is_empty());
    }

    #[test]
    fn apple_fallback_note_reports_the_helper_reason() {
        let reason = apple_fallback_reason(
            "error: build failed\n  Rebuild capture-helper with Xcode 26 or later for Apple SpeechAnalyzer\n",
        );
        assert_eq!(
            reason,
            "error: build failed Rebuild capture-helper with Xcode 26 or later for Apple SpeechAnalyzer."
        );

        let engine = super::AsrEngine::Parakeet {
            bin: "parakeet-mlx".into(),
            model: DEFAULT_PARAKEET_MODEL.to_string(),
            cache_dir: None,
            apple_fallback_reason: Some(reason.clone()),
        };
        assert_eq!(
            engine.fallback_note().unwrap(),
            format!("Apple SpeechAnalyzer unavailable; falling back to Parakeet. {reason}")
        );

        let long = apple_fallback_reason(&"x".repeat(400));
        assert_eq!(long.chars().count(), 241);
        assert!(long.ends_with('…'));
    }

    #[test]
    fn huggingface_repo_dir_uses_hub_encoding() {
        assert_eq!(
            huggingface_repo_dir_name("mlx-community/parakeet-tdt-0.6b-v3"),
            "models--mlx-community--parakeet-tdt-0.6b-v3"
        );
    }

    #[test]
    fn parses_huggingface_tqdm_byte_progress() {
        let parsed = parse_hf_progress_line(
            "model.safetensors:  45%|████      | 540M/1.20G [00:12<00:14, 45.3MB/s]",
        )
        .unwrap();
        assert_eq!(parsed.downloaded, 540_000_000);
        assert_eq!(parsed.total, 1_200_000_000);
        assert_eq!(parsed.bytes_per_sec, Some(45_300_000));
    }

    #[test]
    fn download_label_is_definite_and_includes_size_and_rate() {
        let label = format_model_download_label(
            "parakeet-tdt-0.6b-v3",
            540_000_000,
            1_200_000_000,
            Some(45_000_000),
        );
        assert!(
            label.contains("Downloading Parakeet model (parakeet-tdt-0.6b-v3, ~1.2 GB) — one-time")
        );
        assert!(label.contains("540 MB / 1.2 GB"));
        assert!(label.contains("45 MB/s"));
        assert_eq!(format_bytes(1_200_000_000), "1.2 GB");
    }

    #[test]
    fn engine_status_parts_shorten_model_ids() {
        let (engine, model) = super::engine_status_parts(TranscriptionEngine::Parakeet, None, None);
        assert_eq!(engine, "parakeet");
        assert_eq!(model, "parakeet-tdt-0.6b-v3");

        let (engine, model) = super::engine_status_parts(
            TranscriptionEngine::Whisper,
            None,
            Some(Path::new(
                "/Users/me/Models/whisper.cpp/ggml-large-v3-turbo.bin",
            )),
        );
        assert_eq!(engine, "whisper");
        assert_eq!(model, "ggml-large-v3-turbo.bin");

        let (engine, model) = super::engine_status_parts(TranscriptionEngine::Apple, None, None);
        assert_eq!(engine, "apple");
        assert_eq!(model, APPLE_SPEECH_MODEL_LABEL);
    }

    #[test]
    fn apple_is_the_default_transcription_engine_on_apple_silicon() {
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(TranscriptionEngine::default(), TranscriptionEngine::Apple);
        } else {
            assert_eq!(TranscriptionEngine::default(), TranscriptionEngine::Whisper);
        }
        assert_eq!(
            TranscriptionEngine::parse("apple"),
            Some(TranscriptionEngine::Apple)
        );
        assert_eq!(
            TranscriptionEngine::parse("whisper"),
            Some(TranscriptionEngine::Whisper)
        );
        assert_eq!(
            TranscriptionEngine::parse("PARAKEET"),
            Some(TranscriptionEngine::Parakeet)
        );
        assert!(TranscriptionEngine::parse("nemo").is_none());
        assert_eq!(TranscriptionEngine::Apple.as_str(), "apple");
        assert_eq!(TranscriptionEngine::Apple.display_name(), "Apple Speech");
        assert_eq!(TranscriptionEngine::Whisper.as_str(), "whisper");
        assert_eq!(TranscriptionEngine::Parakeet.as_str(), "parakeet");
    }

    #[test]
    fn parakeet_model_defaults_to_mlx_v3() {
        assert_eq!(
            resolve_parakeet_model_id(None, None),
            DEFAULT_PARAKEET_MODEL
        );
        assert_eq!(
            resolve_parakeet_model_id(Some("mlx-community/custom"), None),
            "mlx-community/custom"
        );
    }

    #[test]
    fn missing_parakeet_binary_is_a_miss_when_it_is_the_selected_engine() {
        let missing = Path::new("/definitely-missing-recall-parakeet-mlx");
        assert_eq!(
            parakeet_binary_doctor_level(Some(missing), TranscriptionEngine::Parakeet),
            DoctorCheckLevel::Miss
        );
        assert_eq!(
            parakeet_binary_doctor_level(Some(missing), TranscriptionEngine::Whisper),
            DoctorCheckLevel::Warn
        );
        assert_eq!(
            parakeet_binary_doctor_level(Some(missing), TranscriptionEngine::Apple),
            DoctorCheckLevel::Warn
        );
    }

    #[test]
    fn parses_track_selection_aliases() {
        assert!(matches!(
            TrackSelection::parse("both"),
            Some(TrackSelection::Both)
        ));
        assert!(matches!(
            TrackSelection::parse("remote"),
            Some(TrackSelection::Call)
        ));
        assert!(matches!(
            TrackSelection::parse("microphone"),
            Some(TrackSelection::Mic)
        ));
        assert!(TrackSelection::parse("other").is_none());
    }

    #[test]
    fn adds_extensions_without_replacing_existing_one() {
        assert_eq!(
            path_with_added_extension(Path::new("work/call.wav"), "txt"),
            Path::new("work/call.wav.txt")
        );
    }

    #[test]
    fn one_source_cue_times_stay_ordered_across_fraction_widths() {
        let segments = parse_vtt_segments_with_offset(
            "mic",
            "WEBVTT\n\n\
00:00:01.5000 --> 00:00:01.600\n\
scaled\n\n\
00:00:01.900 --> 00:00:01.950\n\
earlier\n\n\
00:00:01.95 --> 00:00:02.1\n\
later\n",
            0,
        )
        .unwrap();
        let times: Vec<(u64, u64)> = segments
            .iter()
            .map(|segment| (segment.start_ms, segment.end_ms))
            .collect();
        assert_eq!(times, vec![(1_500, 1_600), (1_900, 1_950), (1_950, 2_100)]);
        assert!(
            times.windows(2).all(|pair| pair[0].0 <= pair[1].0),
            "{times:?}"
        );
        assert!(times.iter().all(|(start, end)| end >= start), "{times:?}");
    }

    #[test]
    fn a_cue_that_ends_before_it_starts_is_left_out() {
        let segments = parse_vtt_segments_with_offset(
            "mic",
            "WEBVTT\n\n00:00:05.000 --> 00:00:01.000\nnope\n\n00:00:06.000 --> 00:00:07.000\nkept\n",
            0,
        )
        .unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(segments[0].text, "kept");
        assert!(segments[0].end_ms >= segments[0].start_ms);
    }

    #[test]
    fn a_vtt_hour_that_does_not_fit_is_skipped() {
        let segments = parse_vtt_segments_with_offset(
            "mic",
            "WEBVTT\n\n18446744073709551615:00:00.000 --> 18446744073709551615:00:01.000\nHi\n",
            0,
        )
        .unwrap();
        assert!(segments.is_empty());
    }

    #[test]
    fn an_inverted_mic_line_does_not_rewind_the_measure() {
        use super::{AudioVerdict, MicAudio, TimelinePlan};
        use crate::loudness::Loudness;
        use crate::timeline::TrackPlacement;

        let mic = Loudness::from_frames(vec![0.1; 100]);
        let timeline = TimelinePlan {
            call: TrackPlacement::default(),
            mic: TrackPlacement::default(),
            fallback: None,
            mic_part_spans: vec![(0, 10_000)],
            ..TimelinePlan::default()
        };
        let segments = vec![TranscriptSegment {
            start_ms: 5_000,
            end_ms: 1_000,
            track: "mic",
            text: "backwards".to_string(),
        }];
        let audio = MicAudio::measure(&segments, &timeline, Some(&mic), None, None);
        assert_eq!(audio.verdict(&segments[0]), AudioVerdict::Unsure);
    }

    #[test]
    fn parses_vtt_segments() {
        let segments = parse_vtt_segments_with_offset(
            "mic",
            "WEBVTT\n\n00:00:01.250 --> 00:00:03.500\n>> Hello there.\n\n00:00:04.000 --> 00:00:05.000\nNext line.\n",
            0,
        )
        .unwrap();

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].start_ms, 1250);
        assert_eq!(segments[0].end_ms, 3500);
        assert_eq!(segments[0].track, "mic");
        assert_eq!(segments[0].text, "Hello there.");
    }

    #[test]
    fn removes_whisper_turn_markers_from_text() {
        assert_eq!(clean_transcript_text(">> Yeah."), "Yeah.");
        assert_eq!(clean_transcript_text(">> >> Hello?"), "Hello?");
        assert_eq!(
            clean_whisper_text_block(" >> Hello?\n\n>> Yeah.\n"),
            "Hello?\nYeah."
        );
    }

    #[test]
    fn parses_vtt_segments_with_chunk_offset() {
        let segments = parse_vtt_segments_with_offset(
            "call",
            "WEBVTT\n\n00:00:01.250 --> 00:00:03.500\nHello there.\n",
            600_000,
        )
        .unwrap();

        assert_eq!(segments[0].start_ms, 601_250);
        assert_eq!(segments[0].end_ms, 603_500);
        assert_eq!(segments[0].track, "call");
    }

    #[test]
    fn parses_parakeet_sentence_vtt_with_chunk_offset() {
        let fixture = "WEBVTT\n\n\
00:00:00.080 --> 00:00:02.320\n\
Hello there, this is a test.\n\n\
00:00:02.400 --> 00:00:04.160\n\
How are you today?\n";
        let segments = parse_vtt_segments_with_offset("call", fixture, 600_000).unwrap();

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].start_ms, 600_080);
        assert_eq!(segments[0].end_ms, 602_320);
        assert_eq!(segments[0].text, "Hello there, this is a test.");
        assert_eq!(segments[1].start_ms, 602_400);
        assert_eq!(segments[1].text, "How are you today?");
    }

    #[test]
    fn parses_parakeet_word_highlight_vtt() {
        let fixture = "WEBVTT\n\n\
00:00:00.080 --> 00:00:00.280\n\
<b>Hello</b> there.\n\n\
00:00:00.280 --> 00:00:00.520\n\
Hello <b>there.</b>\n";
        let segments = parse_vtt_segments_with_offset("mic", fixture, 1_000).unwrap();

        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].start_ms, 1_080);
        assert_eq!(segments[0].text, "Hello there.");
        assert_eq!(segments[1].text, "Hello there.");
    }

    #[test]
    fn formats_timestamps() {
        assert_eq!(format_timestamp(65_432), "01:05.432");
        assert_eq!(super::format_duration(Duration::from_millis(250)), "250ms");
        assert_eq!(super::format_duration(Duration::from_secs(12)), "12.0s");
    }

    #[test]
    fn clean_conversation_suppresses_duplicate_mic_bleed() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 4_000,
                track: "call",
                text: "We got coffee and then went to the flower store.".to_string(),
            },
            TranscriptSegment {
                start_ms: 1_100,
                end_ms: 4_100,
                track: "mic",
                text: "we got coffee and then went to the flower store".to_string(),
            },
        ];

        let super::CleanConversation {
            kept: clean,
            bleed: suppressed_count,
            ..
        } = clean_conversation_segments(&segments, &super::MicAudio::default());

        assert_eq!(suppressed_count, 1);
        assert_eq!(clean.len(), 1);
        assert_eq!(clean[0].track, "call");
    }

    #[test]
    fn clean_conversation_keeps_mic_segments_with_local_speech() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 8_000,
                track: "call",
                text: "Well I went with my son and we got coffee.".to_string(),
            },
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 8_000,
                track: "mic",
                text: "Okay can you hear me now tell me a story about what you did today well I went with my son.".to_string(),
            },
        ];

        let super::CleanConversation {
            kept: clean,
            bleed: suppressed_count,
            ..
        } = clean_conversation_segments(&segments, &super::MicAudio::default());

        assert_eq!(suppressed_count, 0);
        assert_eq!(clean.len(), 2);
        assert_eq!(
            clean[1].text,
            "Okay can you hear me now tell me a story about what you did today"
        );
    }

    #[test]
    fn clean_conversation_compares_mic_against_overlapping_call_context() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 10_000,
                end_ms: 12_000,
                track: "call",
                text: "He bought me a beautiful plant.".to_string(),
            },
            TranscriptSegment {
                start_ms: 12_000,
                end_ms: 16_000,
                track: "call",
                text: "Then we drove back and made supper.".to_string(),
            },
            TranscriptSegment {
                start_ms: 11_000,
                end_ms: 15_000,
                track: "mic",
                text: "a beautiful plant then we drove back and made supper".to_string(),
            },
        ];

        let super::CleanConversation {
            kept: clean,
            bleed: suppressed_count,
            ..
        } = clean_conversation_segments(&segments, &super::MicAudio::default());

        assert_eq!(suppressed_count, 1);
        assert_eq!(clean.len(), 2);
        assert!(clean.iter().all(|segment| segment.track == "call"));
    }

    #[test]
    fn clean_conversation_removes_call_words_from_mixed_mic_segments() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 4_000,
                track: "call",
                text: "Then we drove back and made supper.".to_string(),
            },
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 5_000,
                track: "mic",
                text: "Then we drove back and made supper. Cool. Thank you. Hang on before we end."
                    .to_string(),
            },
        ];

        let super::CleanConversation {
            kept: clean,
            bleed: suppressed_count,
            ..
        } = clean_conversation_segments(&segments, &super::MicAudio::default());

        assert_eq!(suppressed_count, 0);
        assert_eq!(clean.len(), 2);
        assert_eq!(clean[1].text, "Cool. Thank you. Hang on before we end.");
    }

    #[test]
    fn clean_conversation_suppresses_repeated_mic_loops() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 5_000,
                track: "mic",
                text: "I'm going to put it on the other side.".to_string(),
            },
            TranscriptSegment {
                start_ms: 8_000,
                end_ms: 12_000,
                track: "mic",
                text: "I'm going to put it on the other side.".to_string(),
            },
            TranscriptSegment {
                start_ms: 15_000,
                end_ms: 18_000,
                track: "mic",
                text: "All right, should I watch this video?".to_string(),
            },
        ];

        let super::CleanConversation {
            kept: clean,
            bleed: suppressed_count,
            ..
        } = clean_conversation_segments(&segments, &super::MicAudio::default());

        assert_eq!(suppressed_count, 1);
        assert_eq!(clean.len(), 2);
        assert_eq!(clean[0].text, "I'm going to put it on the other side.");
        assert_eq!(clean[1].text, "All right, should I watch this video?");
    }

    #[test]
    fn clean_conversation_suppresses_short_mic_fillers_near_call_audio() {
        let segments = vec![
            TranscriptSegment {
                start_ms: 1_000,
                end_ms: 5_000,
                track: "call",
                text: "We should go get ice cream.".to_string(),
            },
            TranscriptSegment {
                start_ms: 2_000,
                end_ms: 3_000,
                track: "mic",
                text: "Yeah.".to_string(),
            },
        ];

        let super::CleanConversation {
            kept: clean,
            bleed: suppressed_count,
            ..
        } = clean_conversation_segments(&segments, &super::MicAudio::default());

        assert_eq!(suppressed_count, 1);
        assert_eq!(clean.len(), 1);
        assert_eq!(clean[0].track, "call");
    }

    #[test]
    fn primary_transcript_excludes_debug_sections() {
        let segments = vec![TranscriptSegment {
            start_ms: 1_000,
            end_ms: 2_000,
            track: "call",
            text: "Clean line.".to_string(),
        }];

        let markdown = super::transcript_markdown(
            "Test",
            TranscriptionEngine::Whisper,
            "models/test.bin",
            &super::Conversation {
                segments: &segments,
                audio: &super::MicAudio::default(),
                kept: &Default::default(),
                earlier: &[],
            },
        );

        assert!(markdown.contains("## Clean Conversation"));
        assert!(markdown.contains("Clean line."));
        assert!(markdown.contains("Engine: `whisper`"));
        assert!(markdown.contains("Model: `models/test.bin`"));
        assert!(!markdown.contains("## Combined Timeline"));
        assert!(!markdown.contains("## Call Audio"));
        assert!(!markdown.contains("## Microphone"));
        assert!(!markdown.contains("CC-BY-4.0"));
    }

    #[test]
    fn parakeet_transcript_header_includes_engine_and_attribution() {
        let segments = vec![TranscriptSegment {
            start_ms: 1_000,
            end_ms: 2_000,
            track: "call",
            text: "Clean line.".to_string(),
        }];

        let markdown = super::transcript_markdown(
            "Test",
            TranscriptionEngine::Parakeet,
            DEFAULT_PARAKEET_MODEL,
            &super::Conversation {
                segments: &segments,
                audio: &super::MicAudio::default(),
                kept: &Default::default(),
                earlier: &[],
            },
        );

        assert!(markdown.contains("Engine: `parakeet`"));
        assert!(markdown.contains(DEFAULT_PARAKEET_MODEL));
        assert!(markdown.contains("NVIDIA Parakeet TDT 0.6B v3 (CC-BY-4.0)"));
    }

    #[test]
    fn parakeet_attribution_does_not_pin_v3_for_other_model_ids() {
        let segments = vec![TranscriptSegment {
            start_ms: 1_000,
            end_ms: 2_000,
            track: "call",
            text: "Clean line.".to_string(),
        }];

        let markdown = super::transcript_markdown(
            "Test",
            TranscriptionEngine::Parakeet,
            "acme/custom-asr",
            &super::Conversation {
                segments: &segments,
                audio: &super::MicAudio::default(),
                kept: &Default::default(),
                earlier: &[],
            },
        );

        assert!(!markdown.contains("CC-BY-4.0"));
        assert!(!markdown.contains("NVIDIA Parakeet"));
    }

    #[test]
    fn apple_transcript_header_has_no_nvidia_attribution() {
        let segments = vec![TranscriptSegment {
            start_ms: 1_000,
            end_ms: 2_000,
            track: "call",
            text: "Clean line.".to_string(),
        }];

        let markdown = super::transcript_markdown(
            "Test",
            TranscriptionEngine::Apple,
            APPLE_SPEECH_MODEL_LABEL,
            &super::Conversation {
                segments: &segments,
                audio: &super::MicAudio::default(),
                kept: &Default::default(),
                earlier: &[],
            },
        );

        assert!(markdown.contains("Engine: `apple`"));
        assert!(markdown.contains("Model: `SpeechAnalyzer`"));
        assert!(markdown.contains("Apple Speech"));
        assert!(!markdown.contains("CC-BY-4.0"));
        assert!(!markdown.contains("NVIDIA"));
    }
}
