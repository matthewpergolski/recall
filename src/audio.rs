use std::fs;
use std::io::{self, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::audio_removal::{clean_up_after_a_stop, remove_transcribed_audio, Removal};
use crate::history::{file_check, Transcript};
use crate::replace_file::{move_to_free_name, replace_file};
use crate::session::state_dir;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioTrack {
    Mic,
    Call,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContinuedTake {
    pub take_index: u32,
    pub mic_name: String,
    pub call_name: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CaptureProgress {
    pub take_count: u32,
    pub completed_take: u32,
    #[serde(default)]
    pub elapsed_ms: u64,
    #[serde(default)]
    pub transcribed_take: u32,
}

impl CaptureProgress {
    pub fn take_in_progress(self) -> bool {
        self.take_count > self.completed_take
    }
}

impl AudioTrack {
    pub fn label(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::Call => "call",
        }
    }

    pub fn alias_name(self) -> &'static str {
        match self {
            Self::Mic => "mic.m4a",
            Self::Call => "call.m4a",
        }
    }

    pub fn segment_name(self, take: u32) -> String {
        format!("{}-{take:03}.m4a", self.label())
    }

    pub fn part_segment_name(self, take: u32, part: u32) -> String {
        if part <= 1 {
            self.segment_name(take)
        } else {
            format!("{}-{take:03}-part-{part:02}.m4a", self.label())
        }
    }
}

pub const MAX_HELPER_RESTARTS: u32 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct SegmentRef {
    take: u32,
    part: u32,
}

pub fn helper_restart_allowed(
    is_recording: bool,
    stop_requested: bool,
    restarts_used: u32,
) -> bool {
    is_recording && !stop_requested && restarts_used < MAX_HELPER_RESTARTS
}

pub fn next_helper_part_name(track: AudioTrack, take: u32, restarts_used: u32) -> Option<String> {
    if !helper_restart_allowed(true, false, restarts_used) {
        return None;
    }
    Some(track.part_segment_name(take, restarts_used + 2))
}

pub fn audio_dir(session_path: &Path) -> PathBuf {
    session_path.join("audio")
}

pub fn capture_progress_path(session_path: &Path) -> PathBuf {
    state_dir(session_path).join("capture.json")
}

pub fn capture_lock_path(session_path: &Path) -> PathBuf {
    state_dir(session_path).join("capture.lock")
}

pub struct CaptureLock {
    path: PathBuf,
    contents: String,
}

pub fn acquire_capture_lock(session_path: &Path) -> io::Result<CaptureLock> {
    let path = capture_lock_path(session_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }

    for _ in 0..3 {
        match fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
        {
            Ok(mut file) => {
                let contents = new_capture_lock_contents();
                file.write_all(contents.as_bytes())?;
                return Ok(CaptureLock { path, contents });
            }
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                if lock_holder_is_dead(&path) && try_remove_stale_lock(&path) {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    live_capture_lock_message(session_path, &path),
                ));
            }
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        live_capture_lock_message(session_path, &path),
    ))
}

impl Drop for CaptureLock {
    fn drop(&mut self) {
        // Only unlink if this file is still the instance we created. A stale
        // cleanup race must not let our Drop delete another process's lock.
        if lock_file_matches(&self.path, &self.contents) {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Refuse chat (or resume) when another Recall process holds a live capture lock.
pub fn live_capture_block_reason(session_path: &Path) -> Option<String> {
    let lock_path = capture_lock_path(session_path);
    if lock_path.exists() && !lock_holder_is_dead(&lock_path) {
        return Some(live_capture_lock_message(session_path, &lock_path));
    }
    None
}

pub fn resume_block_reason(session_path: &Path) -> Option<String> {
    if let Some(reason) = live_capture_block_reason(session_path) {
        return Some(reason);
    }
    // Leave stale lock files in place. Acquire reclaims them with an identity
    // check so resume inspection cannot unlink a lock another process just created.
    let progress = read_capture_progress(session_path);
    if progress.take_in_progress() {
        return Some(unfinished_take_message(session_path));
    }
    None
}

fn new_capture_lock_contents() -> String {
    let token = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_nanos())
        .unwrap_or(0);
    format!("{}\n{token}\n", std::process::id())
}

fn try_remove_stale_lock(path: &Path) -> bool {
    let Ok(observed) = fs::read_to_string(path) else {
        return true;
    };
    if !lock_contents_holder_is_dead(&observed) {
        return false;
    }
    remove_lock_if_identity_matches(path, &observed)
}

pub(crate) fn remove_lock_if_identity_matches(path: &Path, observed: &str) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let Ok(file) = fs::File::open(path) else {
            return !path.exists();
        };
        let Ok(fd_meta) = file.metadata() else {
            return false;
        };
        let Ok(path_meta) = fs::metadata(path) else {
            return !path.exists();
        };
        if fd_meta.dev() != path_meta.dev() || fd_meta.ino() != path_meta.ino() {
            return false;
        }
    }
    if !lock_file_matches(path, observed) {
        return false;
    }
    fs::remove_file(path).is_ok()
}

fn lock_file_matches(path: &Path, observed: &str) -> bool {
    fs::read_to_string(path).is_ok_and(|current| current == observed)
}

fn live_capture_lock_message(session_path: &Path, lock_path: &Path) -> String {
    let id = session_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("this session");
    match lock_pid(lock_path) {
        Some(pid) => {
            format!("Session {id} is already recording in another Recall process (pid {pid}).")
        }
        None => format!("Session {id} is already recording in another Recall process."),
    }
}

fn unfinished_take_message(session_path: &Path) -> String {
    let id = session_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("this session");
    format!(
        "Session {id} has an unfinished take. Crash resume is not supported; refuse rather than attach a second recorder."
    )
}

fn lock_pid(path: &Path) -> Option<u32> {
    lock_pid_from_contents(&fs::read_to_string(path).ok()?)
}

fn lock_pid_from_contents(contents: &str) -> Option<u32> {
    contents.lines().next()?.trim().parse().ok()
}

fn lock_contents_holder_is_dead(contents: &str) -> bool {
    let Some(pid) = lock_pid_from_contents(contents) else {
        return true;
    };
    !process_is_alive(pid)
}

fn process_is_alive(pid: u32) -> bool {
    Command::new("kill")
        .arg("-0")
        .arg(pid.to_string())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

pub fn read_capture_progress(session_path: &Path) -> CaptureProgress {
    let path = capture_progress_path(session_path);
    let Ok(contents) = fs::read_to_string(path) else {
        return CaptureProgress::default();
    };
    serde_json::from_str(&contents).unwrap_or_default()
}

pub fn write_capture_progress(
    session_path: &Path,
    progress: CaptureProgress,
) -> io::Result<CaptureProgress> {
    let _lock = lock_session(session_path)?;
    write_capture_progress_unlocked(session_path, progress)
}

fn write_capture_progress_unlocked(
    session_path: &Path,
    progress: CaptureProgress,
) -> io::Result<CaptureProgress> {
    let path = capture_progress_path(session_path);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    debug_assert!(
        progress.completed_take <= progress.take_count,
        "completed take {} is ahead of take count {}",
        progress.completed_take,
        progress.take_count
    );
    debug_assert!(
        progress.transcribed_take <= progress.completed_take,
        "transcribed take {} is ahead of completed take {}",
        progress.transcribed_take,
        progress.completed_take
    );
    // Without this file the next take would get the number of an earlier one.
    replace_file(&path, &serde_json::to_string_pretty(&progress)?)?;
    Ok(progress)
}

/// One Recall at a time changes the transcript, its history, or the audio. The
/// system frees the lock when its holder ends, however it ends.
pub struct SessionLock {
    file: Option<fs::File>,
}

impl SessionLock {
    /// False on a disk that has no locks. No audio may go then.
    pub fn is_held(&self) -> bool {
        self.file.is_some()
    }
}

pub fn lock_session(session_path: &Path) -> io::Result<SessionLock> {
    lock_session_within(session_path, Duration::from_secs(10))
}

fn lock_session_within(session_path: &Path, patience: Duration) -> io::Result<SessionLock> {
    let folder = state_dir(session_path);
    fs::create_dir_all(&folder)?;
    let path = folder.join("session.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(false)
        .open(&path)?;
    let deadline = Instant::now() + patience;
    let wait = |message: String| {
        if Instant::now() >= deadline {
            return Err(io::Error::new(io::ErrorKind::TimedOut, message));
        }
        thread::sleep(Duration::from_millis(20));
        Ok(())
    };
    let file = loop {
        match file.try_lock() {
            Ok(()) => break Some(file),
            Err(fs::TryLockError::Error(_)) => break None,
            Err(fs::TryLockError::WouldBlock) => wait(format!(
                "Another Recall is busy with this session ({}). Try again when it is done",
                path.display()
            ))?,
        }
    };
    // Version 0.7.19 and older do not know this lock. Theirs is a file with a
    // process number.
    let older = folder.join("publish.lock");
    while older.exists() && !(lock_holder_is_dead(&older) && try_remove_stale_lock(&older)) {
        wait(format!(
            "An older version of Recall is busy with this session. Quit it and try again. If none is running, delete {}",
            older.display()
        ))?;
    }
    Ok(SessionLock { file })
}

fn lock_holder_is_dead(path: &Path) -> bool {
    let Ok(contents) = fs::read_to_string(path) else {
        return true;
    };
    lock_contents_holder_is_dead(&contents)
}

pub fn generation_is_current(session_path: &Path, generation: u32) -> bool {
    read_capture_progress(session_path).completed_take == generation
}

pub fn session_folder_is_sticky(session_path: &Path) -> bool {
    read_capture_progress(session_path).take_count > 1
}

pub fn prepare_continued_take(session_path: &Path) -> io::Result<ContinuedTake> {
    promote_legacy_aliases_to_take1(session_path)?;
    // A take number counts as free only when Recall can see all names.
    fs::read_dir(audio_dir(session_path))?;
    let take_index = next_take_index(session_path);
    Ok(ContinuedTake {
        take_index,
        mic_name: AudioTrack::Mic.segment_name(take_index),
        call_name: AudioTrack::Call.segment_name(take_index),
    })
}

pub fn promote_legacy_aliases_to_take1(session_path: &Path) -> io::Result<()> {
    let audio_dir = audio_dir(session_path);
    if !audio_dir.exists() {
        fs::create_dir_all(&audio_dir)?;
        return Ok(());
    }

    for track in [AudioTrack::Mic, AudioTrack::Call] {
        if !discover_numbered_segments(&audio_dir, track, None).is_empty() {
            continue;
        }
        let alias = audio_dir.join(track.alias_name());
        if !alias.exists() {
            continue;
        }
        let take1 = audio_dir.join(track.segment_name(1));
        copy_to_free_name(&alias, &take1)?;
    }
    Ok(())
}

pub fn next_take_index(session_path: &Path) -> u32 {
    let audio_dir = audio_dir(session_path);
    let max_numbered = [AudioTrack::Mic, AudioTrack::Call]
        .into_iter()
        .flat_map(|track| discover_numbered_segments(&audio_dir, track, None))
        .filter_map(|path| segment_take_index(&path))
        .max()
        .unwrap_or(0);
    let from_progress = read_capture_progress(session_path).take_count;
    // capture.json can be lost. The transcript still covers its takes.
    let from_transcript = Transcript::read(session_path)
        .ok()
        .and_then(|transcript| transcript.record)
        .map_or(0, |record| record.through_take)
        .max(u32::from(session_has_successful_transcript(session_path)));
    let max_numbered = max_numbered.max(from_progress).max(from_transcript);
    if max_numbered > 0 {
        return max_numbered + 1;
    }
    let has_alias = [AudioTrack::Mic, AudioTrack::Call]
        .into_iter()
        .any(|track| audio_dir.join(track.alias_name()).exists());
    if has_alias {
        2
    } else {
        1
    }
}

pub fn discover_track_segments(
    session_path: &Path,
    track: AudioTrack,
    max_take: Option<u32>,
) -> Vec<PathBuf> {
    let audio_dir = audio_dir(session_path);
    let numbered = discover_numbered_segments(&audio_dir, track, max_take);
    if !numbered.is_empty() {
        return numbered;
    }
    let alias = audio_dir.join(track.alias_name());
    if alias.exists() {
        vec![alias]
    } else {
        Vec::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AudioRetention {
    pub keep_audio: bool,
    pub is_recording: bool,
    pub is_open_session: bool,
}

pub fn session_has_successful_transcript(session_path: &Path) -> bool {
    let path = session_path.join("transcript.md");
    fs::read_to_string(path).is_ok_and(|contents| {
        !contents.trim().is_empty()
            && !contents.contains("Transcript will appear here after audio capture")
    })
}

/// `finished_take` is the last take that was finished when the transcription
/// started. A later one is not in the transcript.
pub fn mark_audio_transcribed(
    session_path: &Path,
    finished_take: u32,
) -> io::Result<CaptureProgress> {
    let mut progress = read_capture_progress(session_path);
    progress.transcribed_take = progress
        .transcribed_take
        .max(finished_take.min(progress.completed_take));
    // Caller (transcribe) already holds SessionPublishLock; do not reacquire.
    write_capture_progress_unlocked(session_path, progress)
}

fn transcript_covers_latest_take(session_path: &Path) -> bool {
    if !session_has_successful_transcript(session_path) {
        return false;
    }
    let progress = read_capture_progress(session_path);
    if progress.take_in_progress() {
        return false;
    }
    let latest = progress.completed_take.max(progress.take_count);
    if progress.transcribed_take > 0 {
        return progress.transcribed_take >= latest;
    }
    latest <= 1
}

/// Removes the audio of a session the user has left, if they do not want it.
pub fn maybe_discard_session_audio(
    session_path: &Path,
    retention: AudioRetention,
) -> io::Result<Removal> {
    if retention.keep_audio || retention.is_recording || retention.is_open_session {
        return Ok(Removal::default());
    }
    let lock = lock_session(session_path)?;
    clean_up_after_a_stop(session_path)?;
    discard_transcribed_audio(session_path, &lock)
}

/// The same, for a caller that holds the lock.
pub fn discard_transcribed_audio(session_path: &Path, lock: &SessionLock) -> io::Result<Removal> {
    if !transcript_covers_latest_take(session_path) {
        return Ok(Removal::default());
    }
    remove_transcribed_audio(session_path, lock)
}

pub fn earlier_takes_are_transcript_only(session_path: &Path) -> bool {
    let progress = read_capture_progress(session_path);
    let completed = progress.completed_take.max(progress.take_count);
    if completed == 0 {
        return false;
    }
    let dir = audio_dir(session_path);
    for take in 1..=completed {
        if take_has_audio(&dir, take) {
            continue;
        }
        if take == 1 {
            let mic_alias = dir.join(AudioTrack::Mic.alias_name());
            let call_alias = dir.join(AudioTrack::Call.alias_name());
            if mic_alias.exists() || call_alias.exists() {
                continue;
            }
        }
        return true;
    }
    false
}

fn take_has_audio(audio_dir: &Path, take: u32) -> bool {
    [AudioTrack::Mic, AudioTrack::Call]
        .into_iter()
        .any(|track| {
            discover_numbered_segments(audio_dir, track, Some(take))
                .iter()
                .any(|path| segment_ref(path).is_some_and(|segment| segment.take == take))
        })
}

pub fn audio_segment_is_readable(ffmpeg: &Path, path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if meta.len() < 64 {
        return false;
    }
    Command::new(ffmpeg)
        .arg("-v")
        .arg("error")
        .arg("-i")
        .arg(path)
        .arg("-t")
        .arg("0.05")
        .arg("-f")
        .arg("null")
        .arg("-")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Length of an audio file in milliseconds, as its container states it.
pub fn audio_duration_ms(ffmpeg: &Path, path: &Path) -> Option<u64> {
    let output = Command::new(ffmpeg)
        .args(["-nostdin", "-hide_banner", "-i"])
        .arg(path)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .ok()?;
    parse_ffmpeg_duration_ms(&String::from_utf8_lossy(&output.stderr))
}

/// Reads `Duration: 00:05:13.40, start: ...` from ffmpeg's description of a file.
fn parse_ffmpeg_duration_ms(description: &str) -> Option<u64> {
    let stamp = description.split("Duration: ").nth(1)?.split(',').next()?;
    let mut fields = stamp.trim().split(':');
    let hours: u64 = fields.next()?.parse().ok()?;
    let minutes: u64 = fields.next()?.parse().ok()?;
    let seconds: f64 = fields.next()?.parse().ok()?;
    Some(hours * 3_600_000 + minutes * 60_000 + (seconds * 1000.0).round() as u64)
}

/// What a pass over every sample of a file found.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Decoded {
    /// ffmpeg had nothing to complain about, and the sound is as long as the
    /// file says. ffmpeg skips damaged sound and still reports success.
    pub is_whole: bool,
    /// Every sample of every channel is zero.
    pub is_silent: bool,
    pub sound: Sound,
}

/// How much sound there is: samples of each channel, and how many make a second.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sound {
    pub samples: u64,
    pub rate: u64,
}

impl Sound {
    /// True when a conversion of `source` gave this. A conversion to another
    /// rate rounds to whole samples, so it may lack less than one.
    pub fn has_all_of(self, source: Self) -> bool {
        (self.samples + 1) * source.rate > source.samples * self.rate
    }

    pub fn ms(self) -> u64 {
        (self.samples * 1000).checked_div(self.rate).unwrap_or(0)
    }
}

/// The stated length of an AAC file counts up to four packets of 1024 samples
/// that are not sound: the encoder's run-in and the rest of the last packet.
const SAMPLES_WITHOUT_SOUND: u64 = 4 * 1024;

/// Decodes a file to its end, each channel for itself.
pub fn decode_to_the_end(
    ffmpeg: &Path,
    path: &Path,
    stated_ms: Option<u64>,
) -> io::Result<Decoded> {
    let mut child = Command::new(ffmpeg)
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-c:a", "pcm_f32le", "-f", "wav", "-"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut complaints = child.stderr.take();
    let complaints = thread::spawn(move || {
        let mut text = Vec::new();
        complaints
            .as_mut()
            .map_or(Ok(0), |stderr| stderr.read_to_end(&mut text))
            .map(|_| text)
    });
    let measured = match child.stdout.take() {
        Some(stdout) => measure_wav(io::BufReader::with_capacity(1 << 16, stdout)),
        None => Ok(Measured::default()),
    };
    let has_ended_well = child.wait()?.success();
    let is_quiet_about_it = matches!(complaints.join(), Ok(Ok(text)) if text.is_empty());
    let Measured { sound, is_silent } = measured?;
    let most = Sound {
        samples: sound.samples + SAMPLES_WITHOUT_SOUND,
        ..sound
    };
    let is_whole = has_ended_well
        && is_quiet_about_it
        && sound.samples > 0
        && stated_ms.is_some_and(|stated| most.ms() >= stated);
    Ok(Decoded {
        is_whole,
        is_silent: is_whole && is_silent,
        sound,
    })
}

#[derive(Default)]
struct Measured {
    sound: Sound,
    is_silent: bool,
}

/// Reads up to the first sample. Gives the rate, and the bytes that one sample
/// of every channel takes. Both are zero when there is nothing to read.
fn read_wav_header(mut wav: impl Read) -> io::Result<(u64, u64)> {
    let (mut rate, mut bytes_per_sample) = (0, 0);
    if wav.read_exact(&mut [0; 12]).is_err() {
        return Ok((rate, bytes_per_sample));
    }
    loop {
        let mut chunk = [0; 8];
        wav.read_exact(&mut chunk)?;
        if chunk.starts_with(b"data") {
            return Ok((rate, bytes_per_sample));
        }
        let [.., a, b, c, d] = chunk;
        let mut body = Vec::new();
        let length = u64::from(u32::from_le_bytes([a, b, c, d]));
        wav.by_ref().take(length).read_to_end(&mut body)?;
        if let (true, [_, _, _, _, a, b, c, d, _, _, _, _, size, _, ..]) =
            (chunk.starts_with(b"fmt "), &body[..])
        {
            rate = u64::from(u32::from_le_bytes([*a, *b, *c, *d]));
            bytes_per_sample = u64::from(*size);
        }
    }
}

/// The sound in a WAV file, by the bytes that are there and not by what the
/// header says about them.
pub fn wav_sound(path: &Path) -> io::Result<Sound> {
    let mut wav = io::BufReader::new(fs::File::open(path)?);
    let (rate, bytes_per_sample) = read_wav_header(&mut wav)?;
    let bytes = fs::metadata(path)?.len() - wav.stream_position()?;
    Ok(Sound {
        samples: bytes.checked_div(bytes_per_sample).unwrap_or(0),
        rate,
    })
}

/// Reads a stream of 32-bit float WAV to its end.
fn measure_wav(mut wav: impl Read) -> io::Result<Measured> {
    let (rate, bytes_per_sample) = read_wav_header(&mut wav)?;
    let mut buffer = vec![0; 1 << 16];
    let (mut bytes, mut is_silent) = (0u64, true);
    loop {
        match wav.read(&mut buffer)? {
            0 => break,
            read => {
                // The last byte of a sample has its sign: minus zero is zero.
                is_silent &= (bytes..)
                    .zip(&buffer[..read])
                    .all(|(at, byte)| *byte == 0 || (at % 4 == 3 && *byte == 0x80));
                bytes += read as u64;
            }
        }
    }
    Ok(Measured {
        sound: Sound {
            samples: bytes.checked_div(bytes_per_sample).unwrap_or(0),
            rate,
        },
        is_silent,
    })
}

/// The longest silence written as one file. Longer gaps repeat this block.
const SILENCE_BLOCK_MS: u64 = 60_000;

/// Silence in the format the parts are normalized to: mono 48 kHz float.
/// `duration_ms` is at most one block, so the sizes fit a WAV header.
fn write_silence_wav(path: &Path, duration_ms: u64) -> io::Result<()> {
    const SAMPLE_RATE: u32 = 48_000;
    const BYTES_PER_FRAME: u32 = 4;
    let data_len = (duration_ms * u64::from(SAMPLE_RATE) / 1000) as u32 * BYTES_PER_FRAME;
    let mut file = io::BufWriter::new(fs::File::create(path)?);
    file.write_all(b"RIFF")?;
    file.write_all(&(36 + data_len).to_le_bytes())?;
    file.write_all(b"WAVEfmt ")?;
    file.write_all(&16u32.to_le_bytes())?;
    file.write_all(&3u16.to_le_bytes())?; // IEEE float
    file.write_all(&1u16.to_le_bytes())?; // mono
    file.write_all(&SAMPLE_RATE.to_le_bytes())?;
    file.write_all(&(SAMPLE_RATE * BYTES_PER_FRAME).to_le_bytes())?;
    file.write_all(&(BYTES_PER_FRAME as u16).to_le_bytes())?;
    file.write_all(&32u16.to_le_bytes())?;
    file.write_all(b"data")?;
    file.write_all(&data_len.to_le_bytes())?;
    let zeros = [0u8; 8192];
    let mut left = data_len as usize;
    while left > 0 {
        let count = left.min(zeros.len());
        file.write_all(&zeros[..count])?;
        left -= count;
    }
    file.flush()
}

/// Runs ffmpeg, which is told to report only errors. False when it reported
/// one: it skips damaged sound and still ends well.
pub fn converts_without_error(command: &mut Command, what: &str) -> io::Result<bool> {
    let output = command.stdin(Stdio::null()).output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!("ffmpeg failed to {what}")));
    }
    Ok(output.stderr.is_empty())
}

/// What joining gave at each of its steps.
#[derive(Debug)]
pub struct Joined {
    /// Each part, converted to the format they share.
    pub parts: Vec<Sound>,
    /// All parts with the silence between them, as they went into the join.
    pub sound: Sound,
    pub has_no_error: bool,
}

/// Joins the parts in order. `gaps_ms[i]` is the silence that belongs before
/// part `i + 1`: time the recorder lost between two parts. Gaps that do not
/// number one fewer than the parts are ignored. Fails when a part cannot be read.
pub fn concat_audio_segments_with_gaps(
    ffmpeg: &Path,
    segments: &[PathBuf],
    gaps_ms: &[u64],
    output: &Path,
) -> io::Result<Joined> {
    let gaps_ms = if gaps_ms.len() + 1 == segments.len() {
        gaps_ms
    } else {
        &[]
    };
    if segments.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            "No readable audio segments to concatenate",
        ));
    }
    if let Some(parent) = output.parent() {
        fs::create_dir_all(parent)?;
    }

    // Route changes can switch channel count, sample rate, and AAC/ALAC codec.
    // A successful packet-copy concat does not prove those packets decode correctly.
    let work = output.with_extension(format!(
        "concat-{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::create_dir(&work)?;
    let result = (|| {
        let mut normalized = Vec::new();
        let mut parts = Vec::new();
        let mut has_no_error = true;
        for (index, segment) in segments.iter().enumerate() {
            let path = work.join(format!("{index:05}.wav"));
            has_no_error &= converts_without_error(
                Command::new(ffmpeg)
                    .args(["-nostdin", "-y", "-v", "error", "-i"])
                    .arg(segment)
                    .args(["-map", "0:a:0", "-af"])
                    .arg(mono_downmix_filter())
                    .args(["-ar", "48000", "-c:a", "pcm_f32le"])
                    .arg(&path),
                &format!("normalize {}", segment.display()),
            )?;
            parts.push(wav_sound(&path)?);
            let gap_ms = index
                .checked_sub(1)
                .and_then(|before| gaps_ms.get(before))
                .copied()
                .unwrap_or(0);
            // A long gap is one short block listed many times, so a track that
            // sat out a whole take costs seconds of disk, not hours.
            let blocks = gap_ms / SILENCE_BLOCK_MS;
            if blocks > 0 {
                let block = work.join("silence-block.wav");
                if !block.exists() {
                    write_silence_wav(&block, SILENCE_BLOCK_MS)?;
                }
                normalized.extend((0..blocks).map(|_| block.clone()));
            }
            let rest_ms = gap_ms % SILENCE_BLOCK_MS;
            if rest_ms > 0 {
                let silence = work.join(format!("{index:05}-gap.wav"));
                write_silence_wav(&silence, rest_ms)?;
                normalized.push(silence);
            }
            normalized.push(path);
        }
        let list_path = work.join("concat.txt");
        write_ffmpeg_concat_list(&list_path, &normalized)?;
        has_no_error &= converts_without_error(
            Command::new(ffmpeg)
                .args(["-nostdin", "-y", "-v", "error"])
                .args(["-f", "concat", "-safe", "0", "-i"])
                .arg(&list_path)
                .args(["-c:a", "aac", "-b:a", "192k"])
                .arg(output),
            &format!("concatenate {}", output.display()),
        )?;
        let mut sound = Sound {
            samples: 0,
            rate: 48_000,
        };
        for path in &normalized {
            sound.samples += wav_sound(path)?.samples;
        }
        Ok(Joined {
            parts,
            sound,
            has_no_error,
        })
    })();
    let _ = fs::remove_dir_all(work);
    result
}

pub(crate) fn mono_downmix_filter() -> String {
    // Use channel indices, not surround labels: a mic-array channel is not LFE.
    // '<' normalizes over channels actually present, preserving mono gain.
    format!(
        "pan=mono|c0<{}",
        (0..32)
            .map(|i| format!("c{i}"))
            .collect::<Vec<_>>()
            .join("+")
    )
}

/// Puts a copy of `source` at `mic.m4a` or `call.m4a`. Fails when a file with
/// other content has that name.
pub fn refresh_track_alias(
    session_path: &Path,
    track: AudioTrack,
    source: &Path,
) -> io::Result<PathBuf> {
    let alias = audio_dir(session_path).join(track.alias_name());
    if !source.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("audio source {} is not a file yet", source.display()),
        ));
    }
    if source == alias || (alias.exists() && file_check(&alias)? == file_check(source)?) {
        return Ok(alias);
    }
    if let Some(parent) = alias.parent() {
        fs::create_dir_all(parent)?;
    }
    copy_to_free_name(source, &alias)?;
    Ok(alias)
}

/// Copies audio, and fails when the new name is taken. The name is given in
/// one step, so a stop leaves no half copy there.
fn copy_to_free_name(source: &Path, to: &Path) -> io::Result<()> {
    let name = to.file_name().unwrap_or_default().to_string_lossy();
    let draft = to.with_file_name(format!("{HALF_A_COPY}{name}"));
    fs::copy(source, &draft)
        .and_then(|_| move_to_free_name(&draft, to))
        .inspect_err(|_| {
            let _ = crate::audio_removal::remove(&draft);
        })
}

/// How the names of files begin that Recall is still copying. It is removed
/// after a stop, so no other program should use it.
pub const HALF_A_COPY: &str = ".copying-";

pub fn copy_take1_aliases(session_path: &Path) -> io::Result<()> {
    let audio_dir = audio_dir(session_path);
    for track in [AudioTrack::Mic, AudioTrack::Call] {
        let take1 = audio_dir.join(track.segment_name(1));
        if take1.exists() {
            refresh_track_alias(session_path, track, &take1)?;
        }
    }
    Ok(())
}

pub fn ffmpeg_concat_list(segments: &[PathBuf]) -> String {
    segments
        .iter()
        .map(|path| {
            let absolute = if path.is_absolute() {
                path.clone()
            } else {
                std::env::current_dir()
                    .map(|cwd| cwd.join(path))
                    .unwrap_or_else(|_| path.clone())
            };
            let escaped = absolute.to_string_lossy().replace('\'', r"'\''");
            format!("file '{escaped}'")
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn write_ffmpeg_concat_list(path: &Path, segments: &[PathBuf]) -> io::Result<()> {
    let mut file = fs::File::create(path)?;
    writeln!(file, "{}", ffmpeg_concat_list(segments))?;
    Ok(())
}

fn discover_numbered_segments(
    audio_dir: &Path,
    track: AudioTrack,
    max_take: Option<u32>,
) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(audio_dir) else {
        return Vec::new();
    };
    let mut segments = entries
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| {
            parse_segment_name(path, track)
                .is_some_and(|segment| max_take.is_none_or(|max| segment.take <= max))
        })
        .collect::<Vec<_>>();
    segments.sort_by(
        |left, right| match (segment_ref(left), segment_ref(right)) {
            (Some(left_ref), Some(right_ref)) => left_ref
                .cmp(&right_ref)
                .then_with(|| left.file_name().cmp(&right.file_name())),
            (Some(_), None) => std::cmp::Ordering::Less,
            (None, Some(_)) => std::cmp::Ordering::Greater,
            (None, None) => left.file_name().cmp(&right.file_name()),
        },
    );
    segments
}

pub fn segment_take_index(path: &Path) -> Option<u32> {
    segment_ref(path).map(|segment| segment.take)
}

fn segment_ref(path: &Path) -> Option<SegmentRef> {
    parse_segment_name(path, AudioTrack::Mic).or_else(|| parse_segment_name(path, AudioTrack::Call))
}

fn parse_segment_name(path: &Path, track: AudioTrack) -> Option<SegmentRef> {
    let name = path.file_name()?.to_str()?;
    let (stem, ext) = name.rsplit_once('.')?;
    if !ext.eq_ignore_ascii_case("m4a") {
        return None;
    }
    let rest = stem.strip_prefix(&format!("{}-", track.label()))?;
    if let Some((take_str, part_str)) = rest.split_once("-part-") {
        return Some(SegmentRef {
            take: parse_fixed_digits(take_str, 3)?,
            part: parse_part_number(part_str)?,
        });
    }
    Some(SegmentRef {
        take: parse_fixed_digits(rest, 3)?,
        part: 1,
    })
}

/// A part number is written with at least two digits and grows past them:
/// `02`, `99`, `100`. A take can roll that many parts when the mic pauses often.
fn parse_part_number(value: &str) -> Option<u32> {
    if value.len() < 2 || !value.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

fn parse_fixed_digits(value: &str, width: usize) -> Option<u32> {
    if value.len() != width || !value.chars().all(|ch| ch.is_ascii_digit()) {
        return None;
    }
    value.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::{
        acquire_capture_lock, capture_lock_path, copy_take1_aliases, discover_track_segments,
        ffmpeg_concat_list, helper_restart_allowed, lock_session, mark_audio_transcribed,
        maybe_discard_session_audio, next_helper_part_name, next_take_index, parse_segment_name,
        prepare_continued_take, promote_legacy_aliases_to_take1, read_capture_progress,
        refresh_track_alias, remove_lock_if_identity_matches, resume_block_reason,
        session_folder_is_sticky, write_capture_progress, AudioRetention, AudioTrack,
        CaptureProgress, MAX_HELPER_RESTARTS,
    };
    use crate::history::record_as_transcribed;
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    fn unique_session_dir(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "recall-audio-{label}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn numbered_segment_names_use_three_digits() {
        assert_eq!(AudioTrack::Mic.segment_name(1), "mic-001.m4a");
        assert_eq!(AudioTrack::Call.segment_name(2), "call-002.m4a");
        assert_eq!(
            AudioTrack::Mic.part_segment_name(1, 2),
            "mic-001-part-02.m4a"
        );
        assert_eq!(
            AudioTrack::Call.part_segment_name(3, 4),
            "call-003-part-04.m4a"
        );
        assert_eq!(AudioTrack::Mic.part_segment_name(1, 1), "mic-001.m4a");
    }

    #[test]
    fn a_take_with_more_than_ninety_nine_parts_keeps_every_part_in_order() {
        // A mic that pauses often rolls a new part each time; the recorder
        // names part 100 with three digits.
        let session = unique_session_dir("many-parts");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        for name in [
            "mic-001.m4a",
            "mic-001-part-02.m4a",
            "mic-001-part-99.m4a",
            "mic-001-part-100.m4a",
            "mic-001-part-101.m4a",
            "mic-002.m4a",
        ] {
            fs::write(audio.join(name), b"x").unwrap();
        }
        // Not part files: a one-digit part and a part with no number.
        fs::write(audio.join("mic-001-part-3.m4a"), b"x").unwrap();
        fs::write(audio.join("mic-001-part-.m4a"), b"x").unwrap();

        let names: Vec<String> = discover_track_segments(&session, AudioTrack::Mic, None)
            .iter()
            .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "mic-001.m4a",
                "mic-001-part-02.m4a",
                "mic-001-part-99.m4a",
                "mic-001-part-100.m4a",
                "mic-001-part-101.m4a",
                "mic-002.m4a",
            ]
        );
        assert_eq!(
            AudioTrack::Mic.part_segment_name(1, 100),
            "mic-001-part-100.m4a"
        );
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn existing_single_take_sessions_still_discover_alias_files() {
        let session = unique_session_dir("legacy");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic.m4a"), b"mic").unwrap();
        fs::write(audio.join("call.m4a"), b"call").unwrap();

        assert_eq!(
            discover_track_segments(&session, AudioTrack::Mic, None),
            vec![audio.join("mic.m4a")]
        );
        assert_eq!(
            discover_track_segments(&session, AudioTrack::Call, None),
            vec![audio.join("call.m4a")]
        );

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn numbered_segments_are_discovered_in_take_order_and_honor_generation() {
        let session = unique_session_dir("segments");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-002.m4a"), b"two").unwrap();
        fs::write(audio.join("mic-001.m4a"), b"one").unwrap();
        fs::write(audio.join("mic.m4a"), b"alias").unwrap();

        assert_eq!(
            discover_track_segments(&session, AudioTrack::Mic, None),
            vec![audio.join("mic-001.m4a"), audio.join("mic-002.m4a")]
        );
        assert_eq!(
            discover_track_segments(&session, AudioTrack::Mic, Some(1)),
            vec![audio.join("mic-001.m4a")]
        );

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn restart_parts_are_discovered_in_take_then_part_order() {
        let session = unique_session_dir("parts");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-002.m4a"), b"take2").unwrap();
        fs::write(audio.join("mic-001-part-03.m4a"), b"p3").unwrap();
        fs::write(audio.join("mic-001.m4a"), b"p1").unwrap();
        fs::write(audio.join("mic-001-part-02.m4a"), b"p2").unwrap();
        fs::write(audio.join("call-001-part-02.m4a"), b"call").unwrap();

        assert_eq!(
            discover_track_segments(&session, AudioTrack::Mic, None),
            vec![
                audio.join("mic-001.m4a"),
                audio.join("mic-001-part-02.m4a"),
                audio.join("mic-001-part-03.m4a"),
                audio.join("mic-002.m4a"),
            ]
        );
        assert_eq!(
            discover_track_segments(&session, AudioTrack::Mic, Some(1)),
            vec![
                audio.join("mic-001.m4a"),
                audio.join("mic-001-part-02.m4a"),
                audio.join("mic-001-part-03.m4a"),
            ]
        );
        assert_eq!(next_take_index(&session), 3);
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn a_tiny_crash_file_is_not_readable() {
        let session = unique_session_dir("unreadable-part");
        fs::create_dir_all(&session).unwrap();
        let truncated = session.join("mic-001.m4a");
        fs::write(&truncated, b"nope").unwrap();
        assert!(!super::audio_segment_is_readable(
            Path::new("/usr/bin/true"),
            &truncated
        ));
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn helper_part_numbers_strictly_increase_and_parse_back() {
        let mut previous_part = 1u32;
        for restarts in 0..MAX_HELPER_RESTARTS {
            let name = next_helper_part_name(AudioTrack::Mic, 7, restarts).unwrap();
            let parsed = parse_segment_name(Path::new(&name), AudioTrack::Mic).unwrap();
            assert_eq!(parsed.take, 7);
            assert_eq!(parsed.part, restarts + 2);
            assert!(parsed.part > previous_part, "{name}");
            previous_part = parsed.part;
        }
        assert_eq!(
            next_helper_part_name(AudioTrack::Call, 7, MAX_HELPER_RESTARTS),
            None
        );
    }

    #[test]
    fn discovered_parts_of_one_track_increase_by_take_then_part() {
        let session = unique_session_dir("part-order");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        let mut names = Vec::new();
        for take in 1..=4u32 {
            for part in 1..=5u32 {
                names.push(AudioTrack::Mic.part_segment_name(take, part));
            }
        }
        for name in names.iter().rev() {
            fs::write(audio.join(name), b"x").unwrap();
        }
        let found = discover_track_segments(&session, AudioTrack::Mic, None);
        let parsed: Vec<_> = found
            .iter()
            .map(|path| parse_segment_name(path, AudioTrack::Mic).unwrap())
            .collect();
        assert_eq!(parsed.len(), 20);
        for window in parsed.windows(2) {
            assert!(window[0] < window[1], "{window:?}");
        }
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn a_finished_take_does_not_mark_the_open_take_transcribed() {
        let session = unique_session_dir("open-take");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-001.m4a"), b"one").unwrap();
        fs::write(audio.join("mic-002.m4a"), b"two").unwrap();
        fs::write(session.join("transcript.md"), "# Transcript\n\nTake one.\n").unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 2,
                completed_take: 1,
                elapsed_ms: 0,
                transcribed_take: 0,
            },
        )
        .unwrap();

        let progress = mark_audio_transcribed(&session, 1).unwrap();
        assert_eq!(progress.transcribed_take, 1);

        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 2,
                completed_take: 2,
                elapsed_ms: 0,
                transcribed_take: progress.transcribed_take,
            },
        )
        .unwrap();
        let discarded = discards(&session, false, false);
        assert!(!discarded);
        assert!(audio.join("mic-002.m4a").exists());
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn alias_publish_fails_when_the_source_file_is_absent() {
        let session = unique_session_dir("alias-missing");
        let missing = session.join("audio/mic-001.m4a");
        let alias = session.join("audio/mic.m4a");
        assert!(refresh_track_alias(&session, AudioTrack::Mic, &missing).is_err());
        assert!(!alias.exists());
        assert!(refresh_track_alias(&session, AudioTrack::Mic, &alias).is_err());
        assert!(!alias.exists());
        fs::create_dir_all(alias.parent().unwrap()).unwrap();
        fs::write(&alias, b"mic").unwrap();
        assert!(refresh_track_alias(&session, AudioTrack::Mic, &alias).is_ok());
        assert_eq!(fs::read(&alias).unwrap(), b"mic");
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn take_names_through_999_round_trip() {
        for take in [1u32, 2, 10, 99, 999] {
            let name = AudioTrack::Mic.segment_name(take);
            let parsed = parse_segment_name(Path::new(&name), AudioTrack::Mic).unwrap();
            assert_eq!(parsed.take, take, "{name}");
            assert_eq!(parsed.part, 1, "{name}");
        }
    }

    #[test]
    fn take_one_alias_is_published_only_after_the_part_exists() {
        let session = unique_session_dir("alias-after");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        copy_take1_aliases(&session).unwrap();
        assert!(!audio.join("mic.m4a").exists());
        assert!(!audio.join("call.m4a").exists());
        fs::write(audio.join("mic-001.m4a"), b"mic").unwrap();
        copy_take1_aliases(&session).unwrap();
        assert_eq!(fs::read(audio.join("mic.m4a")).unwrap(), b"mic");
        assert!(!audio.join("call.m4a").exists());
        let _ = fs::remove_dir_all(session);
    }

    #[cfg(unix)]
    #[test]
    fn no_take_number_is_free_when_the_audio_folder_cannot_be_read() {
        use std::os::unix::fs::PermissionsExt;
        let session = unique_session_dir("unreadable-audio");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-001.m4a"), b"mic").unwrap();
        fs::set_permissions(&audio, fs::Permissions::from_mode(0o300)).unwrap();
        let take = prepare_continued_take(&session);
        fs::set_permissions(&audio, fs::Permissions::from_mode(0o700)).unwrap();
        assert!(take.is_err(), "{take:?}");
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn a_joined_copy_takes_no_name_that_is_in_use() {
        let session = unique_session_dir("alias-in-use");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        let source = audio.join("mic-001.m4a");
        fs::write(&source, b"mic").unwrap();
        // Another program put this here after Recall looked.
        fs::write(audio.join("mic.m4a"), b"other").unwrap();
        assert!(refresh_track_alias(&session, AudioTrack::Mic, &source).is_err());
        assert_eq!(fs::read(audio.join("mic.m4a")).unwrap(), b"other");
        assert_eq!(fs::read_dir(&audio).unwrap().count(), 2);
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn helper_restarts_are_capped_and_name_part_files() {
        assert_eq!(MAX_HELPER_RESTARTS, 3);
        assert_eq!(
            next_helper_part_name(AudioTrack::Mic, 1, 0).as_deref(),
            Some("mic-001-part-02.m4a")
        );
        assert_eq!(
            next_helper_part_name(AudioTrack::Call, 2, 1).as_deref(),
            Some("call-002-part-03.m4a")
        );
        assert_eq!(
            next_helper_part_name(AudioTrack::Mic, 1, 2).as_deref(),
            Some("mic-001-part-04.m4a")
        );
        assert_eq!(next_helper_part_name(AudioTrack::Mic, 1, 3), None);
        assert!(helper_restart_allowed(true, false, 0));
        assert!(helper_restart_allowed(true, false, 2));
        assert!(!helper_restart_allowed(false, false, 0));
        assert!(!helper_restart_allowed(true, true, 0));
        assert!(!helper_restart_allowed(true, false, 3));
    }

    #[test]
    fn continue_prep_reuses_the_same_session_and_names_take_two() {
        let storage = unique_session_dir("continue-storage");
        let session = storage.join("meeting");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-001.m4a"), b"mic").unwrap();
        fs::write(audio.join("call-001.m4a"), b"call").unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 0,
                transcribed_take: 0,
            },
        )
        .unwrap();

        let continued = prepare_continued_take(&session).unwrap();
        assert_eq!(continued.take_index, 2);
        assert_eq!(continued.mic_name, "mic-002.m4a");
        assert_eq!(continued.call_name, "call-002.m4a");
        assert_eq!(next_take_index(&session), 2);

        let sibling_count = fs::read_dir(&storage)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.path().is_dir())
            .count();
        assert_eq!(sibling_count, 1);

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn continue_promotes_legacy_aliases_to_take_one_without_dropping_them() {
        let session = unique_session_dir("promote");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic.m4a"), b"mic").unwrap();
        fs::write(audio.join("call.m4a"), b"call").unwrap();

        promote_legacy_aliases_to_take1(&session).unwrap();
        assert!(audio.join("mic-001.m4a").exists());
        assert!(audio.join("call-001.m4a").exists());
        assert!(audio.join("mic.m4a").exists());
        assert_eq!(next_take_index(&session), 2);

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn concat_list_keeps_timeline_order_and_quotes_paths() {
        let list = ffmpeg_concat_list(&[
            PathBuf::from("/tmp/recall/mic-001.m4a"),
            PathBuf::from("/tmp/recall/mic-002.m4a"),
        ]);
        assert!(list.contains("file '/tmp/recall/mic-001.m4a'"));
        assert!(list.contains("file '/tmp/recall/mic-002.m4a'"));
        let mic_one = list.find("mic-001").unwrap();
        let mic_two = list.find("mic-002").unwrap();
        assert!(mic_one < mic_two);

        let parts = ffmpeg_concat_list(&[
            PathBuf::from("/tmp/recall/mic-001.m4a"),
            PathBuf::from("/tmp/recall/mic-001-part-02.m4a"),
            PathBuf::from("/tmp/recall/mic-002.m4a"),
        ]);
        let first = parts.find("mic-001.m4a").unwrap();
        let part = parts.find("mic-001-part-02.m4a").unwrap();
        let second = parts.find("mic-002.m4a").unwrap();
        assert!(first < part && part < second);
    }

    #[test]
    fn sticky_folder_follows_continued_take_count() {
        let session = unique_session_dir("sticky");
        fs::create_dir_all(&session).unwrap();
        assert!(!session_folder_is_sticky(&session));
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 2,
                completed_take: 1,
                elapsed_ms: 0,
                transcribed_take: 0,
            },
        )
        .unwrap();
        assert!(session_folder_is_sticky(&session));
        assert_eq!(
            read_capture_progress(&session),
            CaptureProgress {
                take_count: 2,
                completed_take: 1,
                elapsed_ms: 0,
                transcribed_take: 0,
            }
        );
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn concat_keeps_take_order_when_ffmpeg_is_available() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let session = unique_session_dir("concat");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        let first = audio.join("mic-001.m4a");
        let second = audio.join("mic-002.m4a");
        write_silent_m4a(&ffmpeg, &first, 1);
        write_silent_m4a(&ffmpeg, &second, 1);
        let output = session.join("mic-concat.m4a");
        super::concat_audio_segments_with_gaps(&ffmpeg, &[first, second], &[], &output).unwrap();
        assert!(output.exists());
        assert!(fs::metadata(&output).unwrap().len() > 0);
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn concat_keeps_a_gap_between_two_parts_as_silence() {
        let Some(ffmpeg) = find_ffmpeg() else {
            return;
        };
        let session = unique_session_dir("concat-gap");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        let first = audio.join("mic-001.m4a");
        let second = audio.join("mic-001-part-02.m4a");
        write_silent_m4a(&ffmpeg, &first, 1);
        write_silent_m4a(&ffmpeg, &second, 1);
        let parts = [first, second];
        let duration = |gaps: &[u64]| {
            let output = session.join(format!("joined-{}.m4a", gaps.len()));
            super::concat_audio_segments_with_gaps(&ffmpeg, &parts, gaps, &output).unwrap();
            super::audio_duration_ms(&ffmpeg, &output).unwrap()
        };

        let back_to_back = duration(&[]);
        let with_gap = duration(&[1_500]);
        assert!(back_to_back.abs_diff(2_000) < 150, "{back_to_back}");
        assert!(with_gap.abs_diff(back_to_back + 1_500) < 50, "{with_gap}");

        // A gap longer than one block of silence keeps its full length.
        let long = session.join("joined-long.m4a");
        let joined =
            super::concat_audio_segments_with_gaps(&ffmpeg, &parts, &[125_000], &long).unwrap();
        let sound_of = |path| super::decode_to_the_end(&ffmpeg, path, None).unwrap().sound;
        let silence = 125_000 * 48;
        assert_eq!(
            joined.sound.samples,
            joined.parts.iter().map(|part| part.samples).sum::<u64>() + silence
        );
        assert!(joined.parts[0].has_all_of(sound_of(&parts[0])));
        assert!(sound_of(&long).has_all_of(joined.sound));
        assert!(joined.has_no_error);
        let long_ms = super::audio_duration_ms(&ffmpeg, &long).unwrap();
        assert!(long_ms.abs_diff(back_to_back + 125_000) < 100, "{long_ms}");

        // A part that cannot be read must not drop out unseen.
        let broken = audio.join("mic-001-part-03.m4a");
        fs::write(&broken, vec![0u8; 256]).unwrap();
        let with_broken = [parts[0].clone(), broken, parts[1].clone()];
        let output = session.join("joined-broken.m4a");
        assert!(
            super::concat_audio_segments_with_gaps(&ffmpeg, &with_broken, &[1, 1], &output)
                .is_err()
        );
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn a_conversion_may_lack_less_than_one_sample() {
        let sound = |samples, rate| super::Sound { samples, rate };
        // 44,100 to 16,000: 100 samples become 36.3.
        assert!(sound(36, 16_000).has_all_of(sound(100, 44_100)));
        assert!(!sound(35, 16_000).has_all_of(sound(100, 44_100)));
        assert!(sound(300, 48_000).has_all_of(sound(100, 16_000)));
        assert!(!sound(299, 48_000).has_all_of(sound(100, 16_000)));
        assert!(!sound(5, 16_000).has_all_of(sound(0, 0)));
    }

    #[test]
    fn reads_a_duration_from_ffmpeg_and_nothing_from_a_stream_without_one() {
        assert_eq!(
            super::parse_ffmpeg_duration_ms(
                "  Duration: 00:05:13.40, start: 0.000000, bitrate: 64 kb/s"
            ),
            Some(313_400)
        );
        assert_eq!(
            super::parse_ffmpeg_duration_ms("  Duration: 01:00:00.05, bitrate"),
            Some(3_600_050)
        );
        assert_eq!(
            super::parse_ffmpeg_duration_ms("  Duration: N/A, bitrate: N/A"),
            None
        );
        assert_eq!(super::parse_ffmpeg_duration_ms("no such file"), None);
    }

    #[test]
    fn concat_preserves_speech_on_third_channel_after_aac_to_alac_switch() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let session = unique_session_dir("concat-format-switch");
        fs::create_dir_all(&session).unwrap();
        let first = session.join("mic-001.m4a");
        let second = session.join("mic-001-part-02.m4a");
        for (path, source, codec) in [
            (
                &first,
                "sine=frequency=220:sample_rate=44100:duration=1",
                "aac",
            ),
            (
                &second,
                "aevalsrc=0|0|0.3*sin(2*PI*880*t):s=48000:d=1:c=3.0",
                "alac",
            ),
        ] {
            let status = std::process::Command::new(&ffmpeg)
                .args([
                    "-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", source, "-c:a", codec,
                ])
                .arg(path)
                .status()
                .unwrap();
            assert!(status.success());
        }
        let joined = session.join("joined.m4a");
        super::concat_audio_segments_with_gaps(&ffmpeg, &[first, second], &[], &joined).unwrap();
        let decoded = std::process::Command::new(&ffmpeg)
            .args(["-v", "error", "-i"])
            .arg(&joined)
            .args(["-ac", "1", "-ar", "16000", "-f", "f32le", "-"])
            .output()
            .unwrap();
        assert!(decoded.status.success());
        let samples: Vec<f32> = decoded
            .stdout
            .chunks_exact(4)
            .map(|bytes| f32::from_le_bytes(bytes.try_into().unwrap()))
            .collect();
        assert!(
            (31000..35000).contains(&samples.len()),
            "joined frames: {}",
            samples.len()
        );
        let energy: f64 = samples[24000..30000]
            .iter()
            .map(|s| f64::from(*s).powi(2))
            .sum();
        assert!(
            (energy / 6000.0).sqrt() > 0.02,
            "third-channel speech was lost"
        );
        assert!(!fs::read_dir(&session)
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| entry.path().is_dir()));
        fs::remove_dir_all(session).unwrap();
    }

    fn find_ffmpeg() -> Option<PathBuf> {
        [
            PathBuf::from("ffmpeg"),
            PathBuf::from("/opt/homebrew/bin/ffmpeg"),
            PathBuf::from("/usr/local/bin/ffmpeg"),
        ]
        .into_iter()
        .find(|path| {
            path.exists()
                || (path.as_os_str() == "ffmpeg"
                    && std::process::Command::new("ffmpeg")
                        .arg("-version")
                        .stdout(std::process::Stdio::null())
                        .stderr(std::process::Stdio::null())
                        .status()
                        .map(|status| status.success())
                        .unwrap_or(false))
        })
        .map(|path| {
            if path.as_os_str() == "ffmpeg" {
                PathBuf::from("ffmpeg")
            } else {
                path
            }
        })
    }

    fn write_silent_m4a(ffmpeg: &PathBuf, path: &PathBuf, seconds: u32) {
        let status = std::process::Command::new(ffmpeg)
            .arg("-y")
            .arg("-f")
            .arg("lavfi")
            .arg("-i")
            .arg("anullsrc=r=44100:cl=mono")
            .arg("-t")
            .arg(seconds.to_string())
            .arg("-c:a")
            .arg("aac")
            .arg(path)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .unwrap();
        assert!(
            status.success(),
            "ffmpeg failed to write {}",
            path.display()
        );
    }

    #[test]
    fn elapsed_ms_round_trips_through_capture_json() {
        let session = unique_session_dir("elapsed");
        fs::create_dir_all(&session).unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 724_000,
                transcribed_take: 0,
            },
        )
        .unwrap();
        assert_eq!(
            read_capture_progress(&session),
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 724_000,
                transcribed_take: 0,
            }
        );
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn missing_elapsed_ms_deserializes_as_zero() {
        let session = unique_session_dir("legacy-elapsed");
        let state = session.join(".recall/state");
        fs::create_dir_all(&state).unwrap();
        fs::write(
            state.join("capture.json"),
            r#"{"take_count":1,"completed_take":1}"#,
        )
        .unwrap();
        assert_eq!(
            read_capture_progress(&session),
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 0,
                transcribed_take: 0,
            }
        );
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn resume_refuses_a_live_capture_lock() {
        let session = unique_session_dir("live-lock");
        fs::create_dir_all(&session).unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 1,
                completed_take: 0,
                elapsed_ms: 0,
                transcribed_take: 0,
            },
        )
        .unwrap();
        fs::write(
            capture_lock_path(&session),
            format!("{}", std::process::id()),
        )
        .unwrap();

        let reason = resume_block_reason(&session).expect("live lock should block resume");
        assert!(reason.contains("already recording"));
        assert!(capture_lock_path(&session).exists());

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn resume_refuses_an_unfinished_take_after_a_stale_lock() {
        let session = unique_session_dir("stale-lock");
        fs::create_dir_all(&session).unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 1,
                completed_take: 0,
                elapsed_ms: 12_000,
                transcribed_take: 0,
            },
        )
        .unwrap();
        fs::write(capture_lock_path(&session), "not-a-pid").unwrap();

        let reason = resume_block_reason(&session).expect("unfinished take should block resume");
        assert!(reason.contains("unfinished take"));
        assert!(
            capture_lock_path(&session).exists(),
            "resume inspection must not unlink a lock file"
        );

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn resume_allows_a_completed_session_even_with_a_stale_lock() {
        let session = unique_session_dir("completed-lock");
        fs::create_dir_all(&session).unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 5_000,
                transcribed_take: 0,
            },
        )
        .unwrap();
        fs::write(capture_lock_path(&session), "not-a-pid").unwrap();

        assert!(resume_block_reason(&session).is_none());
        assert!(capture_lock_path(&session).exists());

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn acquire_replaces_a_stale_lock() {
        let session = unique_session_dir("acquire-stale");
        let path = capture_lock_path(&session);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "not-a-pid").unwrap();

        let lock = acquire_capture_lock(&session).expect("stale lock should be reclaimable");
        let contents = fs::read_to_string(capture_lock_path(&session)).unwrap();
        assert!(contents.starts_with(&format!("{}\n", std::process::id())));
        drop(lock);
        assert!(!capture_lock_path(&session).exists());

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn stale_lock_cleanup_does_not_unlink_a_replaced_live_lock() {
        let session = unique_session_dir("identity-lock");
        fs::create_dir_all(&session).unwrap();
        let path = capture_lock_path(&session);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).unwrap();
        }
        fs::write(&path, "not-a-pid").unwrap();
        let observed = fs::read_to_string(&path).unwrap();
        fs::write(&path, format!("{}\n", std::process::id())).unwrap();

        assert!(!remove_lock_if_identity_matches(&path, &observed));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            format!("{}\n", std::process::id())
        );

        let _ = fs::remove_dir_all(session);
    }

    fn discards(session: &Path, keep_audio: bool, is_open_session: bool) -> bool {
        let retention = AudioRetention {
            keep_audio,
            is_recording: false,
            is_open_session,
        };
        let removal = maybe_discard_session_audio(session, retention).unwrap();
        !removal.removed.is_empty()
    }

    fn session_with_audio_and_transcript(label: &str, successful: bool) -> PathBuf {
        let session = unique_session_dir(label);
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-001.m4a"), b"mic").unwrap();
        fs::write(audio.join("call-001.m4a"), b"call").unwrap();
        fs::write(session.join("notes.md"), "- `00:01` keep me\n").unwrap();
        if successful {
            fs::write(
                session.join("transcript.md"),
                "# Transcript\n\nGenerated by local Whisper transcription.\n",
            )
            .unwrap();
            write_capture_progress(
                &session,
                CaptureProgress {
                    take_count: 1,
                    completed_take: 1,
                    elapsed_ms: 0,
                    transcribed_take: 1,
                },
            )
            .unwrap();
            record_as_transcribed(&session, 1);
        } else {
            fs::write(
                session.join("transcript.md"),
                "# Transcript: Pending\n\nTranscript will appear here after audio capture and transcription are wired in.\n",
            )
            .unwrap();
        }
        session
    }

    #[test]
    fn keep_audio_false_discards_m4as_after_leaving_session() {
        let session = session_with_audio_and_transcript("discard-leave", true);
        let discarded = discards(&session, false, false);
        assert!(discarded);
        assert!(!session.join("audio/mic-001.m4a").exists());
        assert!(!session.join("audio/call-001.m4a").exists());
        assert!(session.join("audio").is_dir());
        assert!(session.join("transcript.md").exists());
        assert!(session.join("notes.md").exists());
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn keep_audio_false_keeps_audio_while_session_is_still_open() {
        let session = session_with_audio_and_transcript("discard-open", true);
        let discarded = discards(&session, false, true);
        assert!(!discarded);
        assert!(session.join("audio/mic-001.m4a").exists());
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn keep_audio_true_never_discards() {
        let session = session_with_audio_and_transcript("keep-true", true);
        let discarded = discards(&session, true, false);
        assert!(!discarded);
        assert!(session.join("audio/mic-001.m4a").exists());
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn missing_or_failed_transcript_never_discards_audio() {
        let missing = unique_session_dir("discard-missing");
        let audio = missing.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-001.m4a"), b"mic").unwrap();
        assert!(!discards(&missing, false, false));
        assert!(audio.join("mic-001.m4a").exists());

        let placeholder = session_with_audio_and_transcript("discard-placeholder", false);
        assert!(!discards(&placeholder, false, false));
        assert!(placeholder.join("audio/mic-001.m4a").exists());

        let _ = fs::remove_dir_all(missing);
        let _ = fs::remove_dir_all(placeholder);
    }

    #[test]
    fn stale_take_one_transcript_does_not_discard_newer_untranscribed_audio() {
        let session = session_with_audio_and_transcript("discard-stale-take", true);
        let audio = session.join("audio");
        fs::write(audio.join("mic-002.m4a"), b"mic2").unwrap();
        fs::write(audio.join("call-002.m4a"), b"call2").unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 2,
                completed_take: 2,
                elapsed_ms: 0,
                transcribed_take: 1,
            },
        )
        .unwrap();
        assert!(!discards(&session, false, false));
        assert!(audio.join("mic-002.m4a").exists());

        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 2,
                completed_take: 2,
                elapsed_ms: 0,
                transcribed_take: 2,
            },
        )
        .unwrap();
        // The count alone does not say that the new files were read.
        assert!(discards(&session, false, false));
        assert!(audio.join("mic-002.m4a").exists());
        assert!(!audio.join("mic-001.m4a").exists());

        record_as_transcribed(&session, 2);
        assert!(discards(&session, false, false));
        assert!(!audio.join("mic-002.m4a").exists());

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn mark_audio_transcribed_does_not_reacquire_the_publish_lock() {
        let session = unique_session_dir("transcribed-lock");
        fs::create_dir_all(&session).unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 0,
                transcribed_take: 0,
            },
        )
        .unwrap();
        let _lock = lock_session(&session).unwrap();
        let started = Instant::now();
        let progress = mark_audio_transcribed(&session, 1).unwrap();
        assert!(started.elapsed() < Duration::from_secs(1));
        assert_eq!(progress.transcribed_take, 1);
        assert_eq!(read_capture_progress(&session).transcribed_take, 1);
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn leaving_a_session_clears_up_after_a_stopped_run() {
        let session = session_with_audio_and_transcript("discard-after-stop", true);
        let copies = session.join(".recall/work/transcription/run-9/audio");
        fs::create_dir_all(&copies).unwrap();
        fs::write(copies.join("mic-001.m4a"), b"mic").unwrap();
        fs::write(session.join("audio/.copying-mic.m4a"), b"mi").unwrap();
        assert!(discards(&session, false, false));
        assert!(!copies.exists());
        assert_eq!(fs::read_dir(session.join("audio")).unwrap().count(), 0);
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn audio_stays_when_its_words_or_the_last_step_are_missing() {
        let session = session_with_audio_and_transcript("discard-doubt", true);
        let history = session.join(".recall/history");
        let heard = history.join("0001/heard/chunk.txt");
        fs::write(&heard, "other").unwrap();
        assert!(!discards(&session, false, false));
        fs::write(&heard, "words").unwrap();
        fs::remove_file(history.join("current")).unwrap();
        assert!(!discards(&session, false, false));
        fs::write(history.join("current"), "0001").unwrap();
        assert!(discards(&session, false, false));
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn discard_audio_only_removes_m4a_files() {
        let session = session_with_audio_and_transcript("discard-m4a-only", true);
        let audio = session.join("audio");
        fs::write(audio.join("sidecar.txt"), b"keep").unwrap();
        assert!(discards(&session, false, false));
        assert!(!audio.join("mic-001.m4a").exists());
        assert!(audio.join("sidecar.txt").exists());
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn discarded_audio_still_counts_the_next_take_from_capture_progress() {
        let session = unique_session_dir("discard-next-take");
        let audio = session.join("audio");
        fs::create_dir_all(&audio).unwrap();
        write_capture_progress(
            &session,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 1_000,
                transcribed_take: 0,
            },
        )
        .unwrap();
        assert_eq!(next_take_index(&session), 2);
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn a_lost_capture_progress_does_not_number_a_take_again() {
        let session = session_with_audio_and_transcript("lost-progress", true);
        fs::remove_file(crate::audio::capture_progress_path(&session)).unwrap();
        for name in ["mic-001.m4a", "call-001.m4a"] {
            fs::remove_file(session.join("audio").join(name)).unwrap();
        }
        record_as_transcribed(&session, 4);
        assert_eq!(next_take_index(&session), 5);
        // A session from before there were records: its transcript has one take.
        fs::remove_dir_all(session.join(".recall/history")).unwrap();
        assert_eq!(next_take_index(&session), 2);
        let _ = fs::remove_dir_all(session);
    }

    /// Review 8 of pull request 30. The lock file of an older version without
    /// an id in it, next to a lock that is held.
    #[test]
    fn review_8_a_held_publish_lock_without_an_id_is_not_taken_over() {
        let session = unique_session_dir("lock-no-id");
        let held = lock_session(&session).unwrap();
        let path = crate::session::state_dir(&session).join("publish.lock");
        fs::write(&path, "").unwrap();
        let waiting = session.clone();
        let waiter = std::thread::spawn(move || lock_session(&waiting).map(|lock| lock.is_held()));
        std::thread::sleep(Duration::from_millis(500));
        let has_two_holders = waiter.is_finished();
        drop(held);
        assert!(waiter.join().unwrap().unwrap());
        assert!(!has_two_holders);
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn a_running_older_version_stops_this_one_with_a_message() {
        let session = unique_session_dir("older-lock");
        drop(lock_session(&session).unwrap());
        let path = crate::session::state_dir(&session).join("publish.lock");
        // The older version is this test: a process that is running.
        fs::write(&path, super::new_capture_lock_contents()).unwrap();
        let patience = Duration::from_millis(50);
        let error = super::lock_session_within(&session, patience)
            .err()
            .expect("the older version has the session");
        assert!(error.to_string().contains("older version"), "{error}");
        assert!(path.exists());
        fs::remove_file(&path).unwrap();
        drop(super::lock_session_within(&session, patience).unwrap());
        let _ = fs::remove_dir_all(session);
    }

    /// ffmpeg skips damaged sound and reports success, and a mix of both
    /// channels can be silent when neither is.
    #[test]
    fn a_decode_tells_silence_from_sound_and_whole_from_damaged() {
        let Some(ffmpeg) = find_ffmpeg() else { return };
        let folder = unique_session_dir("decode");
        fs::create_dir_all(&folder).unwrap();
        let decode = |path: &Path| {
            let stated_ms = super::audio_duration_ms(&ffmpeg, path);
            super::decode_to_the_end(&ffmpeg, path, stated_ms).unwrap()
        };
        let silent = folder.join("silent.m4a");
        write_silent_m4a(&ffmpeg, &silent, 2);
        let found = decode(&silent);
        assert!(found.is_whole && found.is_silent, "{found:?}");

        let opposite = folder.join("opposite.m4a");
        for codec in ["alac", "aac"] {
            let written = std::process::Command::new(&ffmpeg)
                .args(["-y", "-v", "error", "-f", "lavfi", "-i"])
                .arg("aevalsrc=0.3*sin(880*t)|-0.3*sin(880*t):s=48000:d=5:c=stereo")
                .args(["-c:a", codec])
                .arg(&opposite)
                .status()
                .unwrap();
            assert!(written.success());
            let found = decode(&opposite);
            assert!(found.is_whole && !found.is_silent, "{codec} {found:?}");
        }

        let mut bytes = fs::read(&opposite).unwrap();
        let middle = bytes.len() / 2;
        bytes[middle..middle + 4_000].fill(0xff);
        let damaged = folder.join("damaged.m4a");
        fs::write(&damaged, &bytes).unwrap();
        assert!(!decode(&damaged).is_whole);

        // A file that says it is longer than the sound in it.
        let longer = super::decode_to_the_end(&ffmpeg, &silent, Some(2_500)).unwrap();
        assert!(!longer.is_whole && !longer.is_silent, "{longer:?}");
        let _ = fs::remove_dir_all(folder);
    }
}
