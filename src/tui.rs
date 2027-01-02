use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use std::os::unix::process::CommandExt;

use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture,
    Event, KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, KeyboardEnhancementFlags,
    MouseButton, MouseEvent, MouseEventKind, PopKeyboardEnhancementFlags,
    PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use ratatui::layout::{Constraint, Direction, Layout, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, List, ListItem, Paragraph, Wrap};
use ratatui::{DefaultTerminal, Frame};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::agent_launch::{
    command_from_prepared, missing_program_message, program_is_available, resolved_program,
};
use crate::analysis::{
    analyze, chat_launch_profile, known_agents, maybe_rename_session_dir_for_title,
    prepare_chat_command, saved_overview, AnalysisOverview, AnalyzeOptions, AnalyzeTarget,
    DEFAULT_CHAT_PROMPT,
};
use crate::audio::{
    acquire_capture_lock, copy_take1_aliases, earlier_takes_are_transcript_only,
    helper_restart_allowed, live_capture_block_reason, maybe_discard_session_audio,
    next_helper_part_name, next_take_index, prepare_continued_take, read_capture_progress,
    resume_block_reason, write_capture_progress, AudioRetention, AudioTrack, CaptureLock,
    CaptureProgress,
};
use crate::capture_sources::{
    detect_sources, read_clipboard_text, write_clipboard_image, ClipboardImageOutcome,
    ClipboardTextOutcome, SourceSummary,
};
use crate::config::RecallConfig;
use crate::mic_recorder::{clear_mute_mic, set_mute_mic, stop_mic_path, MicRecorder};
use crate::session::{
    append_session_marker, append_session_note, append_session_note_with_images,
    copy_image_into_session, default_storage_dir, discard_unused_note_images, find_session_target,
    format_session_note_bullet, internal_dir, next_note_image_relative_path, open_path,
    pasted_image_path, primary_document_path, read_session_consent, read_session_title,
    remove_empty_images_dir, resolve_timezone, start_session, write_chat_context, ConsentMode,
    StartOptions,
};
use crate::system_recorder::{stop_system_path, SystemRecorder};
use crate::transcription::{
    engine_status_parts, format_bytes, format_model_download_label, transcribe_with_progress,
    TrackSelection, TranscribeOptions, TranscribeTarget, TranscriptionEngine,
    TranscriptionProgress, TRANSCRIPTION_CHUNK_SECONDS,
};

const TICK_RATE: Duration = Duration::from_millis(100);
const SOURCE_REFRESH_TICKS: u64 = 50;
const MAX_NOTE_PASTE_CHARS: usize = 4096;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CaptureState {
    Ready,
    Recording,
    Ended,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResumeTarget {
    Latest,
    Named(String),
}

impl ResumeTarget {
    pub fn from_arg(value: Option<&str>) -> Self {
        match value.map(str::trim).filter(|value| !value.is_empty()) {
            None | Some("latest") => Self::Latest,
            Some(other) => Self::Named(other.to_string()),
        }
    }

    fn lookup(&self) -> &str {
        match self {
            Self::Latest => "latest",
            Self::Named(name) => name,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TuiOptions {
    pub consent_noted: bool,
    pub title: String,
    pub storage_dir: Option<PathBuf>,
    pub engine: TranscriptionEngine,
    pub ffmpeg_bin: Option<PathBuf>,
    pub whisper_bin: Option<PathBuf>,
    pub model_path: Option<PathBuf>,
    pub parakeet_bin: Option<PathBuf>,
    pub parakeet_model: Option<String>,
    pub parakeet_cache_dir: Option<PathBuf>,
    pub require_parakeet: bool,
    pub require_apple: bool,
    pub chunk_seconds: u64,
    pub agent: Option<String>,
    pub auto_analyze: bool,
    pub preset: String,
    pub editor: Option<String>,
    pub resume: Option<ResumeTarget>,
    pub timezone: String,
    pub keep_audio: bool,
    pub live_transcript: bool,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            consent_noted: false,
            title: "Quick Capture".to_string(),
            storage_dir: None,
            engine: TranscriptionEngine::default(),
            ffmpeg_bin: None,
            whisper_bin: None,
            model_path: None,
            parakeet_bin: None,
            parakeet_model: None,
            parakeet_cache_dir: None,
            require_parakeet: false,
            require_apple: false,
            chunk_seconds: TRANSCRIPTION_CHUNK_SECONDS,
            agent: None,
            auto_analyze: true,
            preset: "general".to_string(),
            editor: None,
            resume: None,
            timezone: resolve_timezone(None),
            keep_audio: true,
            live_transcript: true,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct PreparedResume {
    path: PathBuf,
    /// The place the session was found in, when it is not the current one.
    found_in: Option<PathBuf>,
    title: String,
    consent_noted: bool,
    progress: CaptureProgress,
}

pub(crate) fn prepare_resume(
    storage_dir: &Path,
    target: &ResumeTarget,
    cli_consent_noted: bool,
) -> io::Result<PreparedResume> {
    let found = find_session_target(storage_dir, target.lookup(), &crate::places::known_places())?;
    let path = found.path;
    if let Some(reason) = resume_block_reason(&path) {
        return Err(io::Error::other(reason));
    }

    let mut progress = read_capture_progress(&path);
    if progress.take_count == 0 {
        let next = next_take_index(&path);
        if next > 1 {
            progress.take_count = next - 1;
            progress.completed_take = progress.take_count;
        }
    }

    let stored_consent = read_session_consent(&path);
    Ok(PreparedResume {
        path: path.clone(),
        found_in: found.elsewhere,
        title: read_session_title(&path).unwrap_or_else(|_| "Recall Session".to_string()),
        consent_noted: cli_consent_noted
            || stored_consent.is_some_and(|consent| !matches!(consent, ConsentMode::NotYet)),
        progress,
    })
}

#[derive(Debug, Default)]
pub struct TuiExit {
    pub session_path: Option<PathBuf>,
    pub detached_logs: Vec<(PathBuf, PathBuf)>,
    pub notice: Option<String>,
}

fn keyboard_enhancement_flags() -> KeyboardEnhancementFlags {
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES
        | KeyboardEnhancementFlags::REPORT_EVENT_TYPES
        | KeyboardEnhancementFlags::REPORT_ALL_KEYS_AS_ESCAPE_CODES
}

fn enable_tui_keyboard() {
    let _ = execute!(
        io::stdout(),
        EnableBracketedPaste,
        PushKeyboardEnhancementFlags(keyboard_enhancement_flags()),
    );
}

fn disable_tui_keyboard() {
    let _ = execute!(
        io::stdout(),
        PopKeyboardEnhancementFlags,
        DisableMouseCapture,
        DisableBracketedPaste
    );
}

fn suspend_tui_for_chat(terminal: &mut DefaultTerminal) -> io::Result<()> {
    let _ = terminal;
    disable_tui_keyboard();
    ratatui::try_restore()
}

fn resume_tui_after_chat(terminal: &mut DefaultTerminal) -> io::Result<()> {
    *terminal = ratatui::try_init()?;
    enable_tui_keyboard();
    Ok(())
}

fn chat_privacy_warning(agent: &str, session_id: &str) -> String {
    format!("Opening {agent} in {session_id}… Meeting text may leave this machine.")
}

/// Steps that must run on the primary screen after `try_restore`, before the agent owns the TTY.
#[derive(Debug, Clone, PartialEq, Eq)]
enum ChatHandoffAfterRestore {
    EmitPrivacyWarning(String),
    Spawn,
}

fn chat_handoff_after_restore(agent: &str, session_id: &str) -> Vec<ChatHandoffAfterRestore> {
    vec![
        ChatHandoffAfterRestore::EmitPrivacyWarning(chat_privacy_warning(agent, session_id)),
        ChatHandoffAfterRestore::Spawn,
    ]
}

fn emit_chat_privacy_warning(out: &mut impl Write, warning: &str) -> io::Result<()> {
    writeln!(out, "{warning}")?;
    out.flush()
}

pub fn run_with_options(options: TuiOptions) -> io::Result<TuiExit> {
    let resume = match &options.resume {
        Some(target) => {
            let storage_dir = options
                .storage_dir
                .clone()
                .unwrap_or(default_storage_dir()?);
            Some(prepare_resume(&storage_dir, target, options.consent_noted)?)
        }
        None => None,
    };
    let mut terminal = ratatui::try_init()?;
    // Negotiate keys in-app (Ghostty/kitty protocol) so Shift+Enter and Cmd+V
    // work without a separate /terminal-setup step. Ignore terminals that refuse.
    enable_tui_keyboard();
    let result = App::new(options, resume)?.run(&mut terminal);
    disable_tui_keyboard();
    let restore_result = ratatui::try_restore();

    match (result, restore_result) {
        (Err(error), _) => Err(error),
        (Ok(_), Err(error)) => Err(error),
        (Ok(exit), Ok(())) => Ok(exit),
    }
}

struct App {
    state: CaptureState,
    consent_noted: bool,
    tick: u64,
    started_at: Option<Instant>,
    ended_at: Option<Instant>,
    accumulated: Duration,
    take_index: u32,
    completed_take: u32,
    session_path: Option<PathBuf>,
    storage_dir: PathBuf,
    toast: String,
    markers: Vec<String>,
    live_notes: Vec<String>,
    sources: SourceSummary,
    source_receiver: Option<Receiver<SourceSummary>>,
    last_source_refresh_tick: u64,
    mic_recorder: Option<MicRecorder>,
    system_recorder: Option<SystemRecorder>,
    default_title: String,
    title: String,
    mic_level_percent: u16,
    mic_level_db: Option<f32>,
    mic_device_label: Option<String>,
    mic_device_id: Option<String>,
    mic_capture_warning: Option<String>,
    mic_muted: bool,
    mic_restarts: u32,
    call_restarts: u32,
    call_level_percent: u16,
    call_level_db: Option<f32>,
    /// Display-only. Meters hold a fixed word and the status sentence hides the level number.
    quiet_mode: bool,
    system_capture_failed: bool,
    system_capture_warning: Option<String>,
    transcription_jobs: Vec<TranscriptionJob>,
    transcription_status: TranscriptionStatus,
    analysis_jobs: Vec<AnalysisJob>,
    analysis_status: AnalysisStatus,
    agent: Option<String>,
    auto_analyze: bool,
    preset: String,
    engine: TranscriptionEngine,
    ffmpeg_bin: Option<PathBuf>,
    whisper_bin: Option<PathBuf>,
    model_path: Option<PathBuf>,
    parakeet_bin: Option<PathBuf>,
    parakeet_model: Option<String>,
    parakeet_cache_dir: Option<PathBuf>,
    require_parakeet: bool,
    require_apple: bool,
    chunk_seconds: u64,
    note_draft: Option<NoteDraft>,
    note_footer: Rect,
    editor: Option<String>,
    resumed: bool,
    append_next: bool,
    capture_lock: Option<CaptureLock>,
    detached_logs: Vec<(PathBuf, PathBuf)>,
    timezone: String,
    keep_audio: bool,
    quit_notice: Option<String>,
    live_transcript_enabled: bool,
    live_transcript_visible: bool,
    live_transcript: LiveTranscriptState,
    live_scroll: u16,
    live_pane_width: u16,
    pending_chat: Option<ChatHandoffPlan>,
}

#[derive(Debug, Clone, Default)]
struct LiveTranscriptState {
    mic: LiveSourceTranscript,
    call: LiveSourceTranscript,
    next_seq: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiveLineSource {
    Mic,
    Call,
}

#[derive(Debug, Clone)]
struct LiveDisplayLine {
    source: LiveLineSource,
    text: String,
    volatile: bool,
    seq: u64,
}

#[derive(Debug, Clone, Default)]
struct LiveSourceTranscript {
    stable: Vec<String>,
    seqs: Vec<u64>,
    volatile: String,
    volatile_seq: u64,
}

impl LiveTranscriptState {
    fn reset(&mut self) {
        *self = Self::default();
    }

    fn apply_mic(&mut self, text: String, volatile: bool) {
        self.next_seq += 1;
        self.mic.apply(text, volatile, self.next_seq);
    }

    fn apply_call(&mut self, text: String, volatile: bool) {
        self.next_seq += 1;
        self.call.apply(text, volatile, self.next_seq);
    }

    fn is_empty(&self) -> bool {
        self.mic.is_empty() && self.call.is_empty()
    }

    fn interleaved_lines(&self) -> Vec<LiveDisplayLine> {
        let mut rows = Vec::new();
        rows.extend(self.mic.display_rows(LiveLineSource::Mic));
        rows.extend(self.call.display_rows(LiveLineSource::Call));
        rows.sort_by_key(|row| row.seq);
        suppress_speaker_bleed(rows)
    }
}

impl LiveSourceTranscript {
    const MAX_STABLE: usize = 400;

    fn is_empty(&self) -> bool {
        self.stable.is_empty() && self.volatile.is_empty()
    }

    fn apply(&mut self, text: String, volatile: bool, seq: u64) {
        let text = text.trim();
        if text.is_empty() {
            return;
        }
        if volatile {
            if self.volatile.is_empty() || same_live_utterance(&self.volatile, text) {
                self.volatile = text.to_string();
                self.volatile_seq = seq;
            } else {
                self.commit_volatile();
                self.volatile = text.to_string();
                self.volatile_seq = seq;
            }
            return;
        }
        if !self.volatile.is_empty() && same_live_utterance(&self.volatile, text) {
            self.volatile.clear();
            self.volatile_seq = 0;
        } else {
            self.commit_volatile();
        }
        self.push_stable(text.to_string(), seq);
    }

    fn commit_volatile(&mut self) {
        if !self.volatile.is_empty() {
            let text = std::mem::take(&mut self.volatile);
            let seq = self.volatile_seq;
            self.volatile_seq = 0;
            self.push_stable(text, seq);
        }
    }

    fn push_stable(&mut self, text: String, seq: u64) {
        if let Some(last) = self.stable.last_mut() {
            if last == &text || live_lines_equivalent(last, &text) {
                *last = text;
                if let Some(last_seq) = self.seqs.last_mut() {
                    *last_seq = seq;
                }
                return;
            }
        }
        self.stable.push(text);
        self.seqs.push(seq);
        let extra = self.stable.len().saturating_sub(Self::MAX_STABLE);
        if extra > 0 {
            self.stable.drain(..extra);
            self.seqs.drain(..extra);
        }
    }

    fn display_rows(&self, source: LiveLineSource) -> Vec<LiveDisplayLine> {
        let mut rows: Vec<LiveDisplayLine> = self
            .stable
            .iter()
            .zip(self.seqs.iter())
            .map(|(text, seq)| LiveDisplayLine {
                source,
                text: text.clone(),
                volatile: false,
                seq: *seq,
            })
            .collect();
        if !self.volatile.is_empty() {
            rows.push(LiveDisplayLine {
                source,
                text: self.volatile.clone(),
                volatile: true,
                seq: self.volatile_seq,
            });
        }
        rows
    }
}

/// The key a dashboard shortcut is matched on. With the keyboard protocol
/// Recall turns on, the terminal sends Shift+A as "a, with Shift held". Read
/// as it comes, that would run the plain key's action: Shift+A would switch
/// auto-analyze on or off, and never change the agent.
fn dashboard_key(key: &KeyEvent) -> KeyCode {
    match key.code {
        KeyCode::Char(ch) if key.modifiers.contains(KeyModifiers::SHIFT) => {
            KeyCode::Char(ch.to_ascii_uppercase())
        }
        code => code,
    }
}

/// The keys that move the caret in a note: the arrows, Home, End, and the
/// Ctrl+A and Ctrl+E line jumps.
fn moves_note_caret(key: &KeyEvent) -> bool {
    match key.code {
        KeyCode::Left
        | KeyCode::Right
        | KeyCode::Up
        | KeyCode::Down
        | KeyCode::Home
        | KeyCode::End => true,
        KeyCode::Char('a' | 'e') => key.modifiers.contains(KeyModifiers::CONTROL),
        _ => false,
    }
}

fn note_char_modifiers_ok(modifiers: KeyModifiers) -> bool {
    let command = KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER;
    !modifiers.intersects(command)
}

/// The character a key types in a note. With the keyboard protocol Recall
/// turns on, the terminal sends the plain key and says apart whether Shift is
/// held and whether Caps Lock is on, so both are applied here.
fn shifted_note_char(ch: char, modifiers: KeyModifiers, state: KeyEventState) -> char {
    let shift = modifiers.contains(KeyModifiers::SHIFT);
    if ch.is_ascii_alphabetic() {
        // Caps Lock makes letters capital, and Shift turns that around.
        return if shift != state.contains(KeyEventState::CAPS_LOCK) {
            ch.to_ascii_uppercase()
        } else if state.contains(KeyEventState::CAPS_LOCK) {
            ch.to_ascii_lowercase()
        } else {
            ch
        };
    }
    if !shift {
        return ch;
    }
    match ch {
        '1' => '!',
        '2' => '@',
        '3' => '#',
        '4' => '$',
        '5' => '%',
        '6' => '^',
        '7' => '&',
        '8' => '*',
        '9' => '(',
        '0' => ')',
        '-' => '_',
        '=' => '+',
        '[' => '{',
        ']' => '}',
        '\\' => '|',
        ';' => ':',
        '\'' => '"',
        ',' => '<',
        '.' => '>',
        '/' => '?',
        '`' => '~',
        _ => ch,
    }
}

fn same_live_utterance(previous: &str, next: &str) -> bool {
    let previous = previous.trim();
    let next = next.trim();
    next.starts_with(previous)
        || previous.starts_with(next)
        || live_lines_equivalent(previous, next)
}

fn normalize_live_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .map(|ch| if ch.is_ascii_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn compact_live_text(text: &str) -> String {
    text.to_lowercase()
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric())
        .collect()
}

fn live_token_jaccard(a: &str, b: &str) -> f32 {
    let a: std::collections::HashSet<String> = normalize_live_text(a)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    let b: std::collections::HashSet<String> = normalize_live_text(b)
        .split_whitespace()
        .map(str::to_string)
        .collect();
    if a.len() < 4 || b.len() < 4 {
        return 0.0;
    }
    let inter = a.intersection(&b).count() as f32;
    let union = a.union(&b).count() as f32;
    if union == 0.0 {
        0.0
    } else {
        inter / union
    }
}

fn live_lines_equivalent(a: &str, b: &str) -> bool {
    let compact_a = compact_live_text(a);
    let compact_b = compact_live_text(b);
    if compact_a.len() >= 16 && compact_a == compact_b {
        return true;
    }
    live_token_jaccard(a, b) >= 0.72
}

fn unique_mic_against_call(mic: &str, call: &str) -> Option<String> {
    let mic_norm = normalize_live_text(mic);
    let call_norm = normalize_live_text(call);
    if mic_norm.is_empty() {
        return None;
    }
    if call_norm.is_empty() {
        return Some(mic.trim().to_string());
    }
    if call_norm.contains(&mic_norm) || (mic_norm.len() >= 16 && call_norm.starts_with(&mic_norm)) {
        return None;
    }
    if mic_norm.contains(&call_norm) {
        let call_tokens: std::collections::HashSet<&str> = call_norm.split_whitespace().collect();
        let kept: Vec<&str> = mic
            .split_whitespace()
            .filter(|word| {
                let token = normalize_live_text(word);
                !token.is_empty() && !call_tokens.contains(token.as_str())
            })
            .collect();
        if kept.is_empty() {
            return None;
        }
        return Some(kept.join(" "));
    }
    if live_lines_equivalent(mic, call)
        || live_token_jaccard(mic, call) >= 0.55
        || mic_is_short_bleed_fragment(mic, call)
    {
        return None;
    }
    Some(mic.trim().to_string())
}

fn mic_is_short_bleed_fragment(mic: &str, call: &str) -> bool {
    let mic_tokens: Vec<String> = normalize_live_text(mic)
        .split_whitespace()
        .filter(|token| token.len() >= 3)
        .map(str::to_string)
        .collect();
    if mic_tokens.is_empty() || mic_tokens.len() > 4 {
        return false;
    }
    let call_norm = normalize_live_text(call);
    let hits = mic_tokens
        .iter()
        .filter(|token| {
            call_norm
                .split_whitespace()
                .any(|word| word == token.as_str())
        })
        .count();
    hits * 2 >= mic_tokens.len()
}

fn suppress_speaker_bleed(rows: Vec<LiveDisplayLine>) -> Vec<LiveDisplayLine> {
    let call_lines: Vec<(u64, String)> = rows
        .iter()
        .filter(|row| row.source == LiveLineSource::Call)
        .map(|row| (row.seq, row.text.clone()))
        .collect();
    let mut out = Vec::new();
    for row in rows {
        if row.source != LiveLineSource::Mic {
            out.push(row);
            continue;
        }
        let mut skip = false;
        let mut replacement = None;
        for (seq, call_text) in &call_lines {
            if seq.abs_diff(row.seq) > 40 {
                continue;
            }
            match unique_mic_against_call(&row.text, call_text) {
                None => {
                    skip = true;
                    replacement = None;
                    break;
                }
                Some(rest) if rest != row.text.trim() => {
                    replacement = Some(rest);
                }
                Some(_) => {}
            }
        }
        if skip {
            continue;
        }
        if let Some(rest) = replacement {
            out.push(LiveDisplayLine { text: rest, ..row });
        } else {
            out.push(row);
        }
    }
    out
}

fn wrapped_live_height(text: &str, width: u16) -> usize {
    let inner = usize::from(width.max(8));
    let mut height = 1;
    let mut col = 0;
    for ch in text.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(1);
        if col + w > inner && col > 0 {
            height += 1;
            col = w;
        } else {
            col += w;
        }
    }
    height
}

#[derive(Debug, Clone)]
struct TranscriptionStatus {
    label: String,
    percent: u16,
    transcript_path: Option<PathBuf>,
    failed: bool,
}

struct TranscriptionJob {
    session_path: PathBuf,
    generation: u32,
    receiver: Receiver<TranscriptionUiEvent>,
}

#[derive(Debug, Clone)]
enum TranscriptionUiEvent {
    Progress {
        session_path: PathBuf,
        generation: u32,
        progress: TranscriptionProgress,
    },
    Complete {
        session_path: PathBuf,
        generation: u32,
        transcript_path: PathBuf,
        published: bool,
        notes: Vec<String>,
    },
    Failed {
        session_path: PathBuf,
        generation: u32,
        message: String,
    },
}

#[derive(Debug, Clone)]
struct AnalysisStatus {
    label: String,
    percent: u16,
    result_path: Option<PathBuf>,
    failed: bool,
    overview: Option<AnalysisOverview>,
}

struct AnalysisJob {
    session_path: PathBuf,
    generation: u32,
    receiver: Receiver<AnalysisUiEvent>,
}

#[derive(Debug, Clone)]
enum AnalysisUiEvent {
    Complete {
        original_session_path: PathBuf,
        session_path: PathBuf,
        generation: u32,
        meeting_path: PathBuf,
        generated_title: Option<String>,
        overview: Option<AnalysisOverview>,
        published: bool,
    },
    Failed {
        session_path: PathBuf,
        generation: u32,
        message: String,
    },
}

const NOTE_LABEL: &str = " Note >";
const NOTE_GAP: &str = " ";
const NOTE_CONT: &str = "        ";
const NOTE_PREVIEW_LINES: usize = 3;

fn note_prefix_width() -> u16 {
    (UnicodeWidthStr::width(NOTE_LABEL) + UnicodeWidthStr::width(NOTE_GAP)) as u16
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum NotePiece {
    Text(String),
    Image(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NoteDraft {
    pieces: Vec<NotePiece>,
    caret_piece: usize,
    /// Char offset in a text piece, or `0` before / `1` after an image chip.
    caret_offset: usize,
    /// Where a drag began, as a piece and an offset. The selection runs from
    /// here to the caret, in either direction.
    anchor: Option<(usize, usize)>,
    /// True from a press inside the note box until the button is let go. A
    /// selection outlives its drag, so the anchor alone cannot say this.
    dragging: bool,
    /// The first line drawn, held still from a press until the next key or
    /// edit. The view otherwise follows the caret, which would slide the text
    /// out from under the pointer in a note longer than the box.
    pinned_first_line: Option<usize>,
}

impl Default for NoteDraft {
    fn default() -> Self {
        Self {
            pieces: vec![NotePiece::Text(String::new())],
            caret_piece: 0,
            caret_offset: 0,
            anchor: None,
            dragging: false,
            pinned_first_line: None,
        }
    }
}

#[derive(Debug, Clone)]
struct NoteRun {
    piece: usize,
    start_offset: usize,
    text: String,
    image: bool,
    chip_index: usize,
}

impl NoteDraft {
    fn char_len(text: &str) -> usize {
        text.chars().count()
    }

    fn display_width(text: &str) -> usize {
        UnicodeWidthStr::width(text)
    }

    fn char_index_at_cells(text: &str, target_cells: usize) -> usize {
        let mut cells = 0;
        let mut index = 0;
        for ch in text.chars() {
            let width = UnicodeWidthChar::width(ch).unwrap_or(0);
            if cells + width > target_cells {
                return index;
            }
            cells += width;
            index += 1;
            if cells == target_cells {
                return index;
            }
        }
        index
    }

    fn chip_label(index: usize) -> String {
        format!("[Image #{}]", index + 1)
    }

    fn caption(&self) -> String {
        let mut out = String::new();
        for piece in &self.pieces {
            if let NotePiece::Text(text) = piece {
                out.push_str(text);
            }
        }
        out
    }

    fn images(&self) -> Vec<String> {
        self.pieces
            .iter()
            .filter_map(|piece| match piece {
                NotePiece::Image(path) => Some(path.clone()),
                NotePiece::Text(_) => None,
            })
            .collect()
    }

    fn is_empty(&self) -> bool {
        self.caption().trim().is_empty() && self.images().is_empty()
    }

    fn clamp_caret(&mut self) {
        if self.pieces.is_empty() {
            self.pieces.push(NotePiece::Text(String::new()));
        }
        self.caret_piece = self.caret_piece.min(self.pieces.len() - 1);
        match &self.pieces[self.caret_piece] {
            NotePiece::Text(text) => {
                self.caret_offset = self.caret_offset.min(Self::char_len(text));
            }
            NotePiece::Image(_) => {
                self.caret_offset = self.caret_offset.min(1);
            }
        }
    }

    fn merge_text(&mut self) {
        // Every edit ends here. After one, the view follows the caret again.
        self.pinned_first_line = None;
        let mut merged: Vec<NotePiece> = Vec::new();
        let (caret_piece, caret_offset) = (self.caret_piece, self.caret_offset);
        let mut new_caret_piece = 0;
        let mut new_caret_offset = caret_offset;
        let mut mapped = false;
        for (index, piece) in self.pieces.drain(..).enumerate() {
            let is_caret = index == caret_piece;
            let merge_into_prev = matches!(
                (merged.last(), &piece),
                (Some(NotePiece::Text(_)), NotePiece::Text(_))
            );
            if merge_into_prev {
                let dest = merged.len() - 1;
                let NotePiece::Text(left) = merged.last_mut().unwrap() else {
                    unreachable!("merge_into_prev requires trailing text");
                };
                let left_len = Self::char_len(left);
                let NotePiece::Text(right) = piece else {
                    unreachable!("merge_into_prev requires incoming text");
                };
                left.push_str(&right);
                if is_caret {
                    new_caret_piece = dest;
                    new_caret_offset = left_len + caret_offset;
                    mapped = true;
                }
            } else {
                if is_caret {
                    new_caret_piece = merged.len();
                    new_caret_offset = caret_offset;
                    mapped = true;
                }
                merged.push(piece);
            }
        }
        if merged.is_empty() {
            merged.push(NotePiece::Text(String::new()));
        }
        self.pieces = merged;
        if mapped {
            self.caret_piece = new_caret_piece;
            self.caret_offset = new_caret_offset;
        }
        self.clamp_caret();
    }

    /// Marks the caret as the place a selection starts from.
    fn anchor_at_caret(&mut self) {
        self.anchor = Some((self.caret_piece, self.caret_offset));
    }

    fn clear_selection(&mut self) {
        self.anchor = None;
    }

    /// The selected span, earlier end first. None when nothing is selected.
    fn selection(&self) -> Option<((usize, usize), (usize, usize))> {
        let anchor = self.anchor?;
        let caret = (self.caret_piece, self.caret_offset);
        match anchor.cmp(&caret) {
            std::cmp::Ordering::Less => Some((anchor, caret)),
            std::cmp::Ordering::Greater => Some((caret, anchor)),
            std::cmp::Ordering::Equal => None,
        }
    }

    /// An image chip is in a span when the span covers both its sides.
    fn chip_in_span(piece: usize, start: (usize, usize), end: (usize, usize)) -> bool {
        start <= (piece, 0) && end >= (piece, 1)
    }

    /// The part of a drawn run that is selected, as a range of its characters.
    fn selected_chars(&self, run: &NoteRun) -> Option<std::ops::Range<usize>> {
        let (start, end) = self.selection()?;
        let len = Self::char_len(&run.text);
        if run.image {
            return Self::chip_in_span(run.piece, start, end).then_some(0..len);
        }
        let run_start = (run.piece, run.start_offset);
        let run_end = (run.piece, run.start_offset + len);
        if start >= run_end || end <= run_start {
            return None;
        }
        let from = if start <= run_start {
            0
        } else {
            start.1 - run.start_offset
        };
        let to = if end >= run_end {
            len
        } else {
            end.1 - run.start_offset
        };
        (from < to).then_some(from..to)
    }

    /// Removes the selected span and leaves the caret where it began. Returns
    /// the images that were in it, or None when nothing was selected.
    fn delete_selection(&mut self) -> Option<Vec<String>> {
        let (start, end) = self.selection()?;
        self.anchor = None;
        let mut removed = Vec::new();
        let mut kept: Vec<NotePiece> = Vec::new();
        let mut caret = (0, 0);
        for (index, piece) in std::mem::take(&mut self.pieces).into_iter().enumerate() {
            match piece {
                NotePiece::Text(text) if index < start.0 || index > end.0 => {
                    kept.push(NotePiece::Text(text));
                }
                NotePiece::Text(text) => {
                    let left: String = if index == start.0 {
                        text.chars().take(start.1).collect()
                    } else {
                        String::new()
                    };
                    let right: String = if index == end.0 {
                        text.chars().skip(end.1).collect()
                    } else {
                        String::new()
                    };
                    if index == start.0 {
                        caret = (kept.len(), Self::char_len(&left));
                    }
                    kept.push(NotePiece::Text(format!("{left}{right}")));
                }
                NotePiece::Image(path) => {
                    if index == start.0 {
                        // Before whatever comes next when the chip goes, or
                        // after the chip when the span began behind it.
                        caret = (kept.len(), start.1);
                    }
                    if Self::chip_in_span(index, start, end) {
                        removed.push(path);
                    } else {
                        kept.push(NotePiece::Image(path));
                    }
                }
            }
        }
        if kept.is_empty() {
            kept.push(NotePiece::Text(String::new()));
        }
        self.pieces = kept;
        if caret.0 >= self.pieces.len() {
            // The span ran to the end and took the last piece with it.
            self.caret_piece = self.pieces.len() - 1;
            self.caret_offset = usize::MAX;
        } else {
            self.caret_piece = caret.0;
            self.caret_offset = caret.1;
        }
        self.merge_text();
        Some(removed)
    }

    fn insert_str(&mut self, text: &str) {
        let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return;
        }
        self.clamp_caret();
        match &self.pieces[self.caret_piece] {
            NotePiece::Image(_) if self.caret_offset >= 1 => {
                let next = self.caret_piece + 1;
                if matches!(self.pieces.get(next), Some(NotePiece::Text(_))) {
                    self.caret_piece = next;
                    self.caret_offset = 0;
                } else {
                    self.pieces.insert(next, NotePiece::Text(String::new()));
                    self.caret_piece = next;
                    self.caret_offset = 0;
                }
            }
            NotePiece::Image(_) => {
                self.pieces
                    .insert(self.caret_piece, NotePiece::Text(String::new()));
                self.caret_offset = 0;
            }
            NotePiece::Text(_) => {}
        }
        if let NotePiece::Text(existing) = &mut self.pieces[self.caret_piece] {
            let mut chars = existing.chars();
            let left: String = chars.by_ref().take(self.caret_offset).collect();
            let right: String = chars.collect();
            let inserted = Self::char_len(&normalized);
            *existing = format!("{left}{normalized}{right}");
            self.caret_offset += inserted;
        }
        self.merge_text();
    }

    fn insert_char(&mut self, ch: char) {
        self.insert_str(&ch.to_string());
    }

    fn insert_image(&mut self, path: String) {
        self.clamp_caret();
        match &self.pieces[self.caret_piece] {
            NotePiece::Text(text) => {
                let mut chars = text.chars();
                let left: String = chars.by_ref().take(self.caret_offset).collect();
                let right: String = chars.collect();
                let idx = self.caret_piece;
                self.pieces[idx] = NotePiece::Text(left);
                self.pieces.insert(idx + 1, NotePiece::Image(path));
                self.pieces.insert(idx + 2, NotePiece::Text(right));
                self.caret_piece = idx + 1;
                self.caret_offset = 1;
            }
            NotePiece::Image(_) => {
                let idx = if self.caret_offset >= 1 {
                    self.caret_piece + 1
                } else {
                    self.caret_piece
                };
                self.pieces.insert(idx, NotePiece::Image(path));
                self.caret_piece = idx;
                self.caret_offset = 1;
            }
        }
        self.merge_text();
    }

    fn backspace(&mut self) -> bool {
        self.clamp_caret();
        match &self.pieces[self.caret_piece] {
            NotePiece::Image(_) if self.caret_offset >= 1 => false,
            NotePiece::Image(_) => {
                if self.caret_piece == 0 {
                    return false;
                }
                self.caret_piece -= 1;
                match &self.pieces[self.caret_piece] {
                    NotePiece::Text(text) => self.caret_offset = Self::char_len(text),
                    NotePiece::Image(_) => self.caret_offset = 1,
                }
                self.backspace()
            }
            NotePiece::Text(text) if self.caret_offset > 0 => {
                let mut chars = text.chars();
                let mut left: String = chars.by_ref().take(self.caret_offset - 1).collect();
                chars.next();
                left.push_str(&chars.collect::<String>());
                self.pieces[self.caret_piece] = NotePiece::Text(left);
                self.caret_offset -= 1;
                self.merge_text();
                true
            }
            NotePiece::Text(_) if self.caret_piece > 0 => {
                self.caret_piece -= 1;
                match &self.pieces[self.caret_piece] {
                    NotePiece::Text(text) => {
                        self.caret_offset = Self::char_len(text);
                        self.backspace()
                    }
                    NotePiece::Image(_) => {
                        self.caret_offset = 1;
                        false
                    }
                }
            }
            NotePiece::Text(_) => false,
        }
    }

    fn take_chip_at_caret(&mut self) -> Option<String> {
        self.clamp_caret();
        let NotePiece::Image(path) = &self.pieces[self.caret_piece] else {
            return None;
        };
        if self.caret_offset == 0 {
            return None;
        }
        let path = path.clone();
        self.pieces.remove(self.caret_piece);
        if self.pieces.is_empty() {
            self.pieces.push(NotePiece::Text(String::new()));
        }
        if self.caret_piece >= self.pieces.len() {
            self.caret_piece = self.pieces.len() - 1;
        }
        match &self.pieces[self.caret_piece] {
            NotePiece::Text(_) => self.caret_offset = 0,
            NotePiece::Image(_) => self.caret_offset = 1,
        }
        self.merge_text();
        Some(path)
    }

    fn delete_forward(&mut self) -> Option<String> {
        self.clamp_caret();
        match &self.pieces[self.caret_piece] {
            NotePiece::Text(text) if self.caret_offset < Self::char_len(text) => {
                let mut chars = text.chars();
                let mut left: String = chars.by_ref().take(self.caret_offset).collect();
                chars.next();
                left.push_str(&chars.collect::<String>());
                self.pieces[self.caret_piece] = NotePiece::Text(left);
                self.merge_text();
                None
            }
            NotePiece::Image(_) if self.caret_offset == 0 => self.take_chip_at_caret_before(),
            _ if self.caret_piece + 1 < self.pieces.len() => {
                self.caret_piece += 1;
                self.caret_offset = 0;
                match &self.pieces[self.caret_piece] {
                    NotePiece::Image(_) => self.take_chip_at_caret_before(),
                    NotePiece::Text(_) => {
                        let _ = self.delete_forward();
                        None
                    }
                }
            }
            _ => None,
        }
    }

    fn take_chip_at_caret_before(&mut self) -> Option<String> {
        self.clamp_caret();
        let NotePiece::Image(path) = &self.pieces[self.caret_piece] else {
            return None;
        };
        let path = path.clone();
        self.pieces.remove(self.caret_piece);
        if self.pieces.is_empty() {
            self.pieces.push(NotePiece::Text(String::new()));
        }
        if self.caret_piece >= self.pieces.len() {
            self.caret_piece = self.pieces.len() - 1;
        }
        self.caret_offset = 0;
        self.merge_text();
        Some(path)
    }

    fn move_left(&mut self) {
        self.clamp_caret();
        match &self.pieces[self.caret_piece] {
            NotePiece::Text(_) if self.caret_offset > 0 => self.caret_offset -= 1,
            NotePiece::Image(_) if self.caret_offset >= 1 => self.caret_offset = 0,
            _ if self.caret_piece > 0 => {
                self.caret_piece -= 1;
                match &self.pieces[self.caret_piece] {
                    NotePiece::Text(text) => self.caret_offset = Self::char_len(text),
                    NotePiece::Image(_) => self.caret_offset = 1,
                }
            }
            _ => {}
        }
    }

    fn move_right(&mut self) {
        self.clamp_caret();
        match &self.pieces[self.caret_piece] {
            NotePiece::Text(text) if self.caret_offset < Self::char_len(text) => {
                self.caret_offset += 1;
            }
            NotePiece::Image(_) if self.caret_offset == 0 => self.caret_offset = 1,
            _ if self.caret_piece + 1 < self.pieces.len() => {
                self.caret_piece += 1;
                self.caret_offset = 0;
            }
            _ => {}
        }
    }

    fn visual_lines(&self) -> Vec<Vec<NoteRun>> {
        let mut lines: Vec<Vec<NoteRun>> = vec![Vec::new()];
        let mut chip = 0usize;
        for (index, piece) in self.pieces.iter().enumerate() {
            match piece {
                NotePiece::Text(text) => {
                    let parts: Vec<&str> = text.split('\n').collect();
                    for (part_index, part) in parts.iter().enumerate() {
                        if part_index > 0 {
                            lines.push(Vec::new());
                        }
                        let start = if part_index == 0 {
                            0
                        } else {
                            parts
                                .iter()
                                .take(part_index)
                                .map(|p| Self::char_len(p) + 1)
                                .sum()
                        };
                        // Keep empty lines (trailing Shift+Enter) so the caret
                        // can sit on the new row before the next character.
                        lines.last_mut().unwrap().push(NoteRun {
                            piece: index,
                            start_offset: start,
                            text: (*part).to_string(),
                            image: false,
                            chip_index: 0,
                        });
                    }
                }
                NotePiece::Image(_) => {
                    lines.last_mut().unwrap().push(NoteRun {
                        piece: index,
                        start_offset: 0,
                        text: format!(" {}", Self::chip_label(chip)),
                        image: true,
                        chip_index: chip,
                    });
                    chip += 1;
                }
            }
        }
        if lines.is_empty() {
            lines.push(Vec::new());
        }
        lines
    }

    fn caret_line_cells(&self) -> (usize, usize) {
        let lines = self.visual_lines();
        for (line_index, runs) in lines.iter().enumerate() {
            let mut cells = 0;
            for run in runs {
                if run.piece != self.caret_piece {
                    cells += Self::display_width(&run.text);
                    continue;
                }
                if run.image {
                    if self.caret_offset >= 1 {
                        return (line_index, cells + Self::display_width(&run.text));
                    }
                    return (line_index, cells);
                }
                let local = self.caret_offset.saturating_sub(run.start_offset);
                if self.caret_offset < run.start_offset {
                    continue;
                }
                let run_len = Self::char_len(&run.text);
                if local > run_len {
                    cells += Self::display_width(&run.text);
                    continue;
                }
                let prefix: String = run.text.chars().take(local).collect();
                return (line_index, cells + Self::display_width(&prefix));
            }
        }
        (0, 0)
    }

    #[cfg(test)]
    fn caret_cell_col(&self) -> usize {
        self.caret_line_cells().1
    }

    fn click_to_cursor(&mut self, line: usize, cells: usize) {
        let lines = self.visual_lines();
        if lines.is_empty() {
            return;
        }
        let line = line.min(lines.len() - 1);
        let mut remaining = cells;
        for run in &lines[line] {
            let width = Self::display_width(&run.text);
            if remaining > width {
                remaining -= width;
                continue;
            }
            if run.image {
                self.caret_piece = run.piece;
                self.caret_offset = 1;
                return;
            }
            let index = Self::char_index_at_cells(&run.text, remaining);
            self.caret_piece = run.piece;
            self.caret_offset = run.start_offset + index;
            return;
        }
        if let Some(run) = lines[line].last() {
            self.caret_piece = run.piece;
            self.caret_offset = if run.image {
                1
            } else {
                run.start_offset + Self::char_len(&run.text)
            };
        }
    }

    fn first_visible_line(&self, max: usize) -> usize {
        let total = self.visual_lines().len();
        if total <= max {
            return 0;
        }
        let max_first = total - max;
        if let Some(pinned) = self.pinned_first_line {
            return pinned.min(max_first);
        }
        let (line, _) = self.caret_line_cells();
        line.saturating_sub(max.saturating_sub(1)).min(max_first)
    }

    fn move_line_start(&mut self) {
        let (line, _) = self.caret_line_cells();
        self.click_to_cursor(line, 0);
    }

    fn move_line_end(&mut self) {
        let (line, _) = self.caret_line_cells();
        self.click_to_cursor(line, usize::MAX / 4);
    }

    fn move_up(&mut self) {
        let (line, cells) = self.caret_line_cells();
        if line == 0 {
            self.click_to_cursor(0, 0);
            return;
        }
        self.click_to_cursor(line - 1, cells);
    }

    fn move_down(&mut self) {
        let (line, cells) = self.caret_line_cells();
        let last = self.visual_lines().len().saturating_sub(1);
        if line >= last {
            self.click_to_cursor(last, usize::MAX / 4);
            return;
        }
        self.click_to_cursor(line + 1, cells);
    }

    fn preview_runs(&self, max: usize) -> Vec<Vec<NoteRun>> {
        let first = self.first_visible_line(max);
        self.visual_lines()
            .into_iter()
            .skip(first)
            .take(max)
            .collect()
    }

    #[cfg(test)]
    fn caption_cursor(&self) -> usize {
        let mut chars = 0;
        for (index, piece) in self.pieces.iter().enumerate() {
            match piece {
                NotePiece::Text(text) => {
                    if index == self.caret_piece {
                        return chars + self.caret_offset;
                    }
                    chars += Self::char_len(text);
                }
                NotePiece::Image(_) if index == self.caret_piece => return chars,
                NotePiece::Image(_) => {}
            }
        }
        chars
    }

    #[cfg(test)]
    fn set_caption_cursor(&mut self, target: usize) {
        let mut chars = 0;
        for (index, piece) in self.pieces.iter().enumerate() {
            if let NotePiece::Text(text) = piece {
                let len = Self::char_len(text);
                if target <= chars + len {
                    self.caret_piece = index;
                    self.caret_offset = target - chars;
                    return;
                }
                chars += len;
            }
        }
        self.clamp_caret();
    }

    #[cfg(test)]
    fn caret_after_chip(&self) -> Option<usize> {
        match self.pieces.get(self.caret_piece) {
            Some(NotePiece::Image(_)) if self.caret_offset >= 1 => {
                let chip = self.pieces[..self.caret_piece]
                    .iter()
                    .filter(|piece| matches!(piece, NotePiece::Image(_)))
                    .count();
                Some(chip)
            }
            _ => None,
        }
    }
}

impl App {
    fn new(options: TuiOptions, resume: Option<PreparedResume>) -> io::Result<Self> {
        let consent_noted = options.consent_noted;
        let mut app = Self {
            state: CaptureState::Ready,
            consent_noted,
            tick: 0,
            started_at: None,
            ended_at: None,
            accumulated: Duration::ZERO,
            take_index: 0,
            completed_take: 0,
            session_path: None,
            storage_dir: options.storage_dir.unwrap_or(default_storage_dir()?),
            toast: if consent_noted {
                "Ready with consent provided. Press Enter to start.".to_string()
            } else {
                "Ready. Press c after consent, then Enter to start.".to_string()
            },
            markers: Vec::new(),
            live_notes: vec![
                "Waiting for a session.".to_string(),
                "Meters become real as capture sources start.".to_string(),
            ],
            sources: detect_sources(),
            source_receiver: None,
            last_source_refresh_tick: 0,
            mic_recorder: None,
            system_recorder: None,
            default_title: options.title.clone(),
            title: options.title,
            mic_level_percent: 0,
            mic_level_db: None,
            mic_device_label: None,
            mic_device_id: None,
            mic_capture_warning: None,
            mic_muted: false,
            mic_restarts: 0,
            call_restarts: 0,
            call_level_percent: 0,
            call_level_db: None,
            quiet_mode: false,
            system_capture_failed: false,
            system_capture_warning: None,
            transcription_jobs: Vec::new(),
            transcription_status: TranscriptionStatus::idle(),
            analysis_jobs: Vec::new(),
            analysis_status: AnalysisStatus::idle(),
            agent: options.agent,
            auto_analyze: options.auto_analyze,
            preset: options.preset,
            engine: options.engine,
            ffmpeg_bin: options.ffmpeg_bin,
            whisper_bin: options.whisper_bin,
            model_path: options.model_path,
            parakeet_bin: options.parakeet_bin,
            parakeet_model: options.parakeet_model,
            parakeet_cache_dir: options.parakeet_cache_dir,
            require_parakeet: options.require_parakeet,
            require_apple: options.require_apple,
            chunk_seconds: options.chunk_seconds,
            note_draft: None,
            note_footer: Rect::default(),
            editor: options.editor,
            resumed: false,
            append_next: true,
            capture_lock: None,
            detached_logs: Vec::new(),
            timezone: options.timezone,
            keep_audio: options.keep_audio,
            quit_notice: None,
            live_transcript_enabled: options.live_transcript,
            live_transcript_visible: options.live_transcript,
            live_transcript: LiveTranscriptState::default(),
            live_scroll: 0,
            live_pane_width: 80,
            pending_chat: None,
        };
        if let Some(resume) = resume {
            app.apply_resume(resume);
        }
        Ok(app)
    }

    fn apply_resume(&mut self, resume: PreparedResume) {
        let next_take = next_take_index(&resume.path);
        self.state = CaptureState::Ended;
        self.session_path = Some(resume.path.clone());
        self.title = resume.title;
        self.consent_noted = resume.consent_noted;
        self.take_index = resume.progress.take_count.max(1);
        self.completed_take = resume.progress.completed_take;
        self.accumulated = Duration::from_millis(resume.progress.elapsed_ms);
        self.started_at = None;
        self.ended_at = None;
        self.resumed = true;
        let id = Self::session_label(&resume.path);
        let clock = self.elapsed_label();
        self.toast = format!(
            "Resumed {id}. Enter appends take {next_take}. Clock continues from {clock} (break not added)."
        );
        if earlier_takes_are_transcript_only(&resume.path) {
            self.toast.push_str(" Earlier takes are transcript-only.");
        }
        if let Some(place) = &resume.found_in {
            self.toast
                .push_str(&format!(" Found in {}.", place.display()));
        }
        self.live_notes = vec![
            format!("Resumed {}", resume.path.display()),
            format!(
                "Take {} of {} completed. Consent: {}.",
                resume.progress.completed_take,
                resume
                    .progress
                    .take_count
                    .max(resume.progress.completed_take),
                if self.consent_noted {
                    "noted"
                } else {
                    "not noted"
                }
            ),
            "Enter records another take in this session.".to_string(),
            "q leaves; next plain recall starts a new session.".to_string(),
        ];
        if let Some(overview) = saved_overview(&resume.path) {
            self.analysis_status =
                AnalysisStatus::ready(resume.path.join("meeting.md"), Some(overview));
        }
    }

    fn run(&mut self, terminal: &mut DefaultTerminal) -> io::Result<TuiExit> {
        loop {
            self.process_mic_events();
            self.process_system_events();
            self.process_source_events();
            self.process_transcription_events();
            self.process_analysis_events();
            terminal.draw(|frame| self.render(frame))?;

            if let Some(plan) = self.pending_chat.take() {
                self.perform_chat_handoff(terminal, plan)?;
                continue;
            }

            if event::poll(TICK_RATE)? {
                match event::read()? {
                    Event::Key(key)
                        if key.kind == KeyEventKind::Press && self.handle_key(key)? =>
                    {
                        return Ok(TuiExit {
                            session_path: self.session_path.clone(),
                            detached_logs: self.detached_logs.clone(),
                            notice: self.quit_notice.clone(),
                        });
                    }
                    Event::Paste(text) if self.note_draft.is_some() => {
                        self.handle_terminal_paste(&text);
                    }
                    Event::Mouse(mouse) if self.note_draft.is_some() => {
                        self.handle_note_mouse(mouse);
                    }
                    _ => {}
                }
            }

            self.tick();
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> io::Result<bool> {
        if self.note_draft.is_some() {
            self.handle_note_key(key);
            return Ok(false);
        }

        if self.live_transcript_visible && self.live_transcript_enabled {
            match key.code {
                KeyCode::PageUp => {
                    self.scroll_live(8);
                    return Ok(false);
                }
                KeyCode::Up => {
                    self.scroll_live(1);
                    return Ok(false);
                }
                KeyCode::PageDown => {
                    self.scroll_live(-8);
                    return Ok(false);
                }
                KeyCode::Down => {
                    self.scroll_live(-1);
                    return Ok(false);
                }
                KeyCode::End => {
                    self.live_scroll = 0;
                    return Ok(false);
                }
                KeyCode::Home => {
                    self.live_scroll = u16::MAX;
                    return Ok(false);
                }
                _ => {}
            }
        }

        if matches!(key.code, KeyCode::Char('c')) && key.modifiers.contains(KeyModifiers::CONTROL) {
            return self.request_quit();
        }

        match dashboard_key(&key) {
            KeyCode::Char('q') => {
                return self.request_quit();
            }
            KeyCode::Enter => self.primary_recording_action()?,
            KeyCode::Char(' ') => self.toggle_mic_mute()?,
            KeyCode::Char('c') => self.toggle_consent(),
            KeyCode::Char('s') => self.toggle_append_next(),
            KeyCode::Char('k') => self.toggle_keep_audio(),
            KeyCode::Char('p') => {
                self.toast =
                    "Pause is disabled for real recording. Press Enter to end.".to_string();
            }
            KeyCode::Char('e') => self.end_capture(),
            KeyCode::Char('m') => self.add_marker(),
            KeyCode::Char('t') => self.toggle_live_transcript(),
            KeyCode::Char('n') => self.start_manual_note(),
            KeyCode::Char('r') => self.refresh_sources(),
            KeyCode::Char('a') => self.toggle_auto_analyze(),
            KeyCode::Char('A') => self.cycle_agent(),
            KeyCode::Char('C') => self.request_chat(),
            KeyCode::Char('o') => self.open_session_folder(),
            KeyCode::Char('O') => self.open_session_document(),
            // Unlisted, like the other dashboard keys that stay off the footer.
            // `z` is not a live-transcript scroll key, so this also runs there.
            KeyCode::Char('z') => self.quiet_mode = !self.quiet_mode,
            _ => {}
        }

        Ok(false)
    }

    fn request_chat(&mut self) {
        if matches!(self.state, CaptureState::Recording)
            || self.mic_recorder.is_some()
            || self.system_recorder.is_some()
        {
            // Live capture owns the helpers. Do not tear down the TTY mid-take.
            return;
        }
        let Some(session_path) = self.session_path.clone() else {
            self.toast = "No session yet. Start a recording first.".to_string();
            return;
        };
        if let Some(reason) = live_capture_block_reason(&session_path) {
            self.toast = reason;
            return;
        }
        let Some(agent) = self.agent.clone() else {
            self.toast = "Pick an agent with A first.".to_string();
            return;
        };
        let session_id = session_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("this session");
        self.toast = chat_privacy_warning(&agent, session_id);
        self.pending_chat = Some(ChatHandoffPlan {
            session_path,
            agent,
        });
    }

    fn perform_chat_handoff(
        &mut self,
        terminal: &mut DefaultTerminal,
        plan: ChatHandoffPlan,
    ) -> io::Result<()> {
        let Some(profile) = chat_launch_profile(&plan.agent) else {
            self.toast = format!(
                "Unknown agent '{}'. Use {}.",
                plan.agent,
                known_agents().join(", ")
            );
            return Ok(());
        };
        let launch = RecallConfig::load().analysis.launches.get(&plan.agent);
        if let Some(error) = &launch.error {
            self.toast = error.clone();
            return Ok(());
        }
        // A missing program is reported before a live-capture block, matching
        // the order this handoff used before launch config.
        let program = resolved_program(profile.command, &launch);
        if !program_is_available(&program) {
            self.toast = missing_program_message(&program);
            return Ok(());
        }
        if let Some(reason) = live_capture_block_reason(&plan.session_path) {
            self.toast = reason;
            return Ok(());
        }
        let prepared = match prepare_chat_command(&plan.agent, &launch, DEFAULT_CHAT_PROMPT) {
            Ok(prepared) => prepared,
            Err(message) => {
                self.toast = message;
                return Ok(());
            }
        };
        if let Err(error) = write_chat_context(&plan.session_path) {
            self.toast = format!("Failed to write chat context: {error}");
            return Ok(());
        }

        let session_id = plan
            .session_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("this session");
        // Leave the alternate screen first. The in-TUI toast dies with it; print
        // the same sentence on the primary screen so it stays readable above the agent.
        suspend_tui_for_chat(terminal)?;
        let mut child_result = Err(io::Error::other("chat handoff did not spawn"));
        for step in chat_handoff_after_restore(&plan.agent, session_id) {
            match step {
                ChatHandoffAfterRestore::EmitPrivacyWarning(warning) => {
                    if let Err(error) = emit_chat_privacy_warning(&mut io::stdout(), &warning) {
                        let _ = resume_tui_after_chat(terminal);
                        return Err(error);
                    }
                }
                ChatHandoffAfterRestore::Spawn => {
                    let mut command = command_from_prepared(&prepared);
                    command
                        .current_dir(&plan.session_path)
                        .stdin(Stdio::inherit())
                        .stdout(Stdio::inherit())
                        .stderr(Stdio::inherit());
                    child_result = command.status();
                }
            }
        }
        resume_tui_after_chat(terminal)?;

        match child_result {
            Ok(status) if status.success() => {
                self.toast = format!("Returned from {}.", plan.agent);
            }
            Ok(status) => {
                self.toast = format!(
                    "`{}` exited with status {}.",
                    prepared.program,
                    status
                        .code()
                        .map(|code| code.to_string())
                        .unwrap_or_else(|| "signal".to_string())
                );
            }
            Err(error) => {
                self.toast = format!("Failed to start `{}`: {error}", prepared.program);
            }
        }
        Ok(())
    }

    fn request_quit(&mut self) -> io::Result<bool> {
        if matches!(self.state, CaptureState::Recording) {
            self.end_capture();
        }
        if self.has_background_jobs() {
            match self.detach_background_jobs() {
                Ok(logs) => self.detached_logs = logs,
                Err(error) => {
                    self.toast = format!(
                        "Could not keep processing after quit: {error}. Wait for Recall to finish, or try q again."
                    );
                    return Ok(false);
                }
            }
        } else if matches!(self.state, CaptureState::Ended) {
            if let Some(session_path) = self.session_path.clone() {
                let notes = self.discard_left_session_audio(&session_path);
                if !notes.is_empty() {
                    self.toast = notes.join("\n");
                    self.quit_notice = Some(self.toast.clone());
                }
            }
        }
        self.stop_recorders();
        self.capture_lock = None;
        Ok(true)
    }

    /// Gives what the user has to know about the audio.
    fn discard_left_session_audio(&self, session_path: &Path) -> Vec<String> {
        let removal = maybe_discard_session_audio(
            session_path,
            AudioRetention {
                keep_audio: self.keep_audio,
                is_recording: false,
                is_open_session: false,
            },
        );
        match removal {
            Ok(removal) => removal.notes(session_path),
            Err(error) => vec![format!("No audio was removed: {error}.")],
        }
    }

    fn detach_background_jobs(&mut self) -> io::Result<Vec<(PathBuf, PathBuf)>> {
        let plans = self.detach_plans();
        let exe = std::env::current_exe()?;
        let mut logs = Vec::new();
        for plan in plans {
            let log_path = spawn_detached_postprocess(&exe, self, &plan)?;
            logs.push((plan.session_path, log_path));
        }
        self.transcription_jobs.clear();
        self.analysis_jobs.clear();
        Ok(logs)
    }

    fn detach_plans(&self) -> Vec<DetachPlan> {
        detach_plans_from_jobs(
            &self.transcription_jobs,
            &self.analysis_jobs,
            self.auto_analyze,
            self.agent.is_some(),
        )
    }

    fn primary_recording_action(&mut self) -> io::Result<()> {
        match next_recording_action(self.state, self.session_path.is_some(), self.append_next) {
            RecordingAction::StartNew => self.start_capture(),
            RecordingAction::Continue => self.continue_capture(),
            RecordingAction::End => {
                self.end_capture();
                Ok(())
            }
        }
    }

    fn toggle_live_transcript(&mut self) {
        if !self.live_transcript_enabled {
            self.toast =
                "Live transcript is disabled. Launch with --live-transcript to enable.".to_string();
            return;
        }
        self.live_transcript_visible = !self.live_transcript_visible;
        self.toast = if self.live_transcript_visible {
            "Live transcript shown. PgUp/PgDn scrolls.".to_string()
        } else {
            "Live transcript hidden. Status dashboard shown.".to_string()
        };
        self.live_scroll = 0;
    }

    fn scroll_live(&mut self, delta: i32) {
        let next = i32::from(self.live_scroll) + delta;
        self.live_scroll = next.max(0) as u16;
    }

    fn toggle_mic_mute(&mut self) -> io::Result<()> {
        if !matches!(self.state, CaptureState::Recording) {
            self.toast = "Start recording before muting the mic.".to_string();
            return Ok(());
        }

        let elapsed = self.elapsed_label();
        if self.mic_muted {
            self.set_mic_muted(false)?;
            self.toast = "Mic unmuted.".to_string();
            self.record_mute_note(&elapsed, "Mic unmuted");
        } else {
            self.set_mic_muted(true)?;
            self.toast = "Mic muted for Recall. Call audio still recording. You are not muted in Zoom/Teams."
                .to_string();
            self.record_mute_note(&elapsed, "Mic muted for Recall");
        }
        Ok(())
    }

    fn record_mute_note(&mut self, elapsed: &str, caption: &str) {
        let live = format!("{caption} at `{elapsed}`.");
        if let Some(session_path) = &self.session_path {
            if let Err(error) = append_session_note(session_path, elapsed, caption) {
                self.live_notes.push(live);
                self.toast = format!("Mute noted in memory, but failed to save: {error}");
                return;
            }
        }
        self.live_notes.push(live);
    }

    fn set_mic_muted(&mut self, muted: bool) -> io::Result<()> {
        self.mic_muted = muted;
        if muted {
            self.mic_level_percent = 0;
            self.mic_level_db = Some(f32::NEG_INFINITY);
        }
        if let Some(recorder) = &self.mic_recorder {
            recorder.set_muted(muted)?;
        } else if let Some(path) = &self.session_path {
            set_mute_mic(path, muted)?;
        }
        Ok(())
    }

    fn clear_mic_mute(&mut self) {
        self.mic_muted = false;
        if let Some(path) = &self.session_path {
            clear_mute_mic(path);
        }
    }

    fn handle_note_key(&mut self, key: KeyEvent) {
        // A click that was never dragged left a start point and no selection.
        // Forget it, or the next caret move would look like a selection.
        if !self.note_has_selection() {
            self.clear_note_selection();
        }
        // The mouse held the view still; a key lets it follow the caret again.
        if let Some(draft) = &mut self.note_draft {
            draft.pinned_first_line = None;
        }
        match key.code {
            KeyCode::Enter
                if key
                    .modifiers
                    .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) =>
            {
                self.delete_note_selection();
                self.insert_note_newline();
            }
            KeyCode::Enter => self.save_manual_note(),
            // Esc first lets go of a selection, and only then cancels the note.
            KeyCode::Esc if self.note_has_selection() => self.clear_note_selection(),
            KeyCode::Esc => self.cancel_manual_note(),
            KeyCode::Backspace | KeyCode::Delete if self.delete_note_selection() => {}
            KeyCode::Backspace => self.backspace_note_draft(),
            KeyCode::Delete => self.delete_note_forward(),
            _ if self.note_has_selection() && moves_note_caret(&key) => {
                // A key that moves the caret lets go of the selection and
                // keeps the text.
                self.clear_note_selection();
            }
            KeyCode::Left => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_left();
                }
            }
            KeyCode::Right => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_right();
                }
            }
            KeyCode::Up => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_up();
                }
            }
            KeyCode::Down => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_down();
                }
            }
            KeyCode::Home => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_line_start();
                }
            }
            KeyCode::End => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_line_end();
                }
            }
            KeyCode::Tab => self.paste_clipboard_image(false),
            KeyCode::Char('\n') | KeyCode::Char('\r') => {
                self.delete_note_selection();
                self.insert_note_newline();
            }
            KeyCode::Char('j') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.delete_note_selection();
                self.insert_note_newline();
            }
            KeyCode::Char('a') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_line_start();
                }
            }
            KeyCode::Char('e') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if let Some(draft) = &mut self.note_draft {
                    draft.move_line_end();
                }
            }
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.cancel_manual_note();
            }
            KeyCode::Char('v')
                if key.modifiers.contains(KeyModifiers::CONTROL)
                    || key.modifiers.contains(KeyModifiers::SUPER) =>
            {
                self.paste_clipboard_image(true);
            }
            KeyCode::Char('i') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.paste_clipboard_image(false);
            }
            KeyCode::Char(ch)
                if note_char_modifiers_ok(key.modifiers)
                    && matches!(key.kind, KeyEventKind::Press | KeyEventKind::Repeat) =>
            {
                // Typing replaces what is selected.
                self.delete_note_selection();
                if let Some(draft) = &mut self.note_draft {
                    draft.insert_char(shifted_note_char(ch, key.modifiers, key.state));
                }
            }
            _ => {}
        }
    }

    fn note_has_selection(&self) -> bool {
        self.note_draft
            .as_ref()
            .is_some_and(|draft| draft.selection().is_some())
    }

    fn clear_note_selection(&mut self) {
        if let Some(draft) = &mut self.note_draft {
            draft.clear_selection();
        }
    }

    /// Removes the selected part of the note and discards the images that
    /// were in it. False when nothing was selected.
    fn delete_note_selection(&mut self) -> bool {
        let Some(draft) = self.note_draft.as_mut() else {
            return false;
        };
        let Some(images) = draft.delete_selection() else {
            // No span, but a click may have left its start point behind.
            draft.clear_selection();
            return false;
        };
        if let (Some(session_path), false) = (&self.session_path, images.is_empty()) {
            let _ = discard_unused_note_images(session_path, &images);
        }
        true
    }

    fn insert_note_newline(&mut self) {
        if let Some(draft) = &mut self.note_draft {
            draft.insert_char('\n');
        }
    }

    fn handle_terminal_paste(&mut self, text: &str) {
        // Ghostty Cmd+V is often a paste event, not Super+V. Image clipboards
        // may arrive as empty paste; still read NSPasteboard.
        if self.try_attach_clipboard_image() {
            return;
        }
        if text.is_empty() {
            return;
        }
        self.handle_note_paste(text);
    }

    fn handle_note_paste(&mut self, text: &str) {
        if text.chars().count() > MAX_NOTE_PASTE_CHARS || paste_looks_binary(text) {
            self.toast = "Ignored a large clipboard paste.".to_string();
            return;
        }
        if let Some(path) = pasted_image_path(text) {
            self.import_note_image_from_path(&path);
            return;
        }
        // A paste replaces what is selected.
        self.delete_note_selection();
        if let Some(draft) = &mut self.note_draft {
            draft.insert_str(text);
        }
    }

    fn handle_note_mouse(&mut self, mouse: MouseEvent) {
        let dragging = match mouse.kind {
            MouseEventKind::Down(MouseButton::Left) => false,
            MouseEventKind::Drag(MouseButton::Left) => true,
            MouseEventKind::Up(MouseButton::Left) => {
                if let Some(draft) = &mut self.note_draft {
                    draft.dragging = false;
                }
                // A click with no drag selects nothing.
                if !self.note_has_selection() {
                    self.clear_note_selection();
                }
                return;
            }
            _ => return,
        };
        let area = self.note_footer;
        if area.width < 3 || area.height < 3 {
            return;
        }
        let inner_x = area.x.saturating_add(1);
        let inner_y = area.y.saturating_add(1);
        let inner_width = area.width.saturating_sub(2);
        let inner_height = area.height.saturating_sub(2);
        let text_rows = (inner_height as usize).min(NOTE_PREVIEW_LINES);
        let right_edge = inner_x.saturating_add(inner_width);
        let inside = mouse.column >= inner_x
            && mouse.row >= inner_y
            && mouse.column < right_edge
            && ((mouse.row - inner_y) as usize) < text_rows;
        let Some(draft) = self.note_draft.as_mut() else {
            return;
        };
        if dragging {
            // A drag selects only when its own press was in the note box. An
            // older selection must not be stretched by a drag from elsewhere.
            if !draft.dragging {
                return;
            }
        } else if !inside {
            // A press outside the box lets go of the selection.
            draft.dragging = false;
            draft.pinned_first_line = None;
            draft.clear_selection();
            return;
        }
        // Hold the view where it is, so the lines stay under the pointer. A
        // drag past the top or bottom edge scrolls one line at a time.
        let total_lines = draft.visual_lines().len();
        let mut first = draft.first_visible_line(NOTE_PREVIEW_LINES);
        if dragging {
            let below = mouse.row >= inner_y && (mouse.row - inner_y) as usize >= text_rows;
            if mouse.row < inner_y {
                first = first.saturating_sub(1);
            } else if below && first + NOTE_PREVIEW_LINES < total_lines {
                first += 1;
            }
        }
        draft.pinned_first_line = Some(first);
        // A drag that leaves the box selects up to the edge it left by.
        let row = if mouse.row < inner_y {
            0
        } else {
            ((mouse.row - inner_y) as usize).min(text_rows.saturating_sub(1))
        };
        let caption_line = first + row;
        let prefix = if row == 0 {
            note_prefix_width()
        } else {
            UnicodeWidthStr::width(NOTE_CONT) as u16
        };
        let col = if mouse.row < inner_y || mouse.column <= inner_x + prefix {
            0
        } else if mouse.column >= right_edge || (mouse.row - inner_y) as usize >= text_rows {
            usize::MAX / 4
        } else {
            (mouse.column - inner_x - prefix) as usize
        };
        draft.click_to_cursor(caption_line, col);
        if !dragging {
            draft.anchor_at_caret();
            draft.dragging = true;
        }
    }

    fn try_attach_clipboard_image(&mut self) -> bool {
        let Some(session_path) = self.session_path.clone() else {
            return false;
        };
        if self.note_draft.is_none() {
            return false;
        }
        let elapsed = self.elapsed_label();
        let relative = next_note_image_relative_path(&session_path, &elapsed, "png");
        let dest = session_path.join(&relative);
        match write_clipboard_image(&dest) {
            Ok(ClipboardImageOutcome::Saved(path)) => {
                let relative = path
                    .strip_prefix(&session_path)
                    .ok()
                    .map(|value| value.to_string_lossy().replace('\\', "/"))
                    .filter(|value| !value.is_empty())
                    .unwrap_or(relative);
                self.attach_note_image(relative);
                true
            }
            Ok(ClipboardImageOutcome::NoImage) => {
                let _ = fs::remove_file(&dest);
                let _ = remove_empty_images_dir(&session_path);
                false
            }
            Err(error) => {
                let _ = fs::remove_file(&dest);
                let _ = remove_empty_images_dir(&session_path);
                self.toast = format!("Could not paste image: {error}");
                false
            }
        }
    }

    fn paste_clipboard_image(&mut self, allow_text: bool) {
        if self.try_attach_clipboard_image() {
            return;
        }
        if allow_text {
            match read_clipboard_text() {
                Ok(ClipboardTextOutcome::Text(text)) => {
                    self.handle_note_paste(&text);
                    return;
                }
                Ok(ClipboardTextOutcome::NoText) => {}
                Err(error) => {
                    self.toast = format!("Could not paste clipboard text: {error}");
                    return;
                }
            }
        }
        self.toast = "Clipboard has no image. Copy a screenshot first.".to_string();
    }

    fn import_note_image_from_path(&mut self, source: &Path) {
        let Some(session_path) = self.session_path.clone() else {
            return;
        };
        if self.note_draft.is_none() {
            return;
        }
        let elapsed = self.elapsed_label();
        match copy_image_into_session(&session_path, &elapsed, source) {
            Ok(relative) => self.attach_note_image(relative),
            Err(error) => {
                self.toast = format!("Could not attach image: {error}");
            }
        }
    }

    fn attach_note_image(&mut self, relative: String) {
        // A pasted image replaces what is selected, as pasted text does.
        self.delete_note_selection();
        if let Some(draft) = &mut self.note_draft {
            draft.insert_image(relative.clone());
            let number = draft.images().len().saturating_sub(1);
            self.toast = format!("{} saved as {relative}", NoteDraft::chip_label(number));
        }
    }

    fn delete_note_forward(&mut self) {
        let Some(draft) = self.note_draft.as_mut() else {
            return;
        };
        let Some(relative) = draft.delete_forward() else {
            return;
        };
        if let Some(session_path) = &self.session_path {
            let _ = discard_unused_note_images(session_path, std::slice::from_ref(&relative));
        }
    }

    fn backspace_note_draft(&mut self) {
        let relative = {
            let Some(draft) = self.note_draft.as_mut() else {
                return;
            };
            if let Some(relative) = draft.take_chip_at_caret() {
                relative
            } else if draft.backspace() {
                return;
            } else if let Some(relative) = draft.take_chip_at_caret() {
                relative
            } else {
                return;
            }
        };
        if let Some(session_path) = &self.session_path {
            let _ = discard_unused_note_images(session_path, std::slice::from_ref(&relative));
        }
    }

    fn set_note_mouse_capture(enable: bool) {
        // A test has no dashboard on screen; the codes would reach the
        // terminal that runs the tests.
        if cfg!(test) {
            return;
        }
        if enable {
            let _ = execute!(io::stdout(), EnableMouseCapture);
        } else {
            let _ = execute!(io::stdout(), DisableMouseCapture);
        }
    }

    fn cancel_manual_note(&mut self) {
        Self::set_note_mouse_capture(false);
        let draft = self.note_draft.take();
        if let (Some(session_path), Some(draft)) = (self.session_path.clone(), draft) {
            let images = draft.images();
            if !images.is_empty() {
                if let Err(error) = discard_unused_note_images(&session_path, &images) {
                    self.toast = format!("Note cancelled, but unused images remain: {error}");
                    return;
                }
            }
        }
        self.toast = "Note cancelled.".to_string();
    }

    fn tick(&mut self) {
        self.tick = self.tick.wrapping_add(1);
        self.start_source_refresh_if_due();
    }

    fn has_background_jobs(&self) -> bool {
        !self.transcription_jobs.is_empty() || !self.analysis_jobs.is_empty()
    }

    fn is_current_session(&self, session_path: &PathBuf) -> bool {
        self.session_path.as_ref() == Some(session_path)
    }

    fn should_apply_generation(&self, session_path: &PathBuf, generation: u32) -> bool {
        self.is_current_session(session_path)
            && generation == self.completed_take
            && self.take_index <= generation
    }

    fn session_label(session_path: &std::path::Path) -> String {
        session_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("previous session")
            .to_string()
    }

    /// Stop the take clock. `started_at` is the running start, so it belongs
    /// only to `Recording`.
    fn leave_recording_clock(&mut self) {
        self.state = CaptureState::Ended;
        self.started_at = None;
        self.assert_capture_clock();
    }

    fn assert_capture_clock(&self) {
        debug_assert!(
            self.capture_clock_holds(),
            "the recording clock runs only while a take is recording"
        );
    }

    fn capture_clock_holds(&self) -> bool {
        matches!(self.state, CaptureState::Recording) == self.started_at.is_some()
    }

    fn start_capture(&mut self) -> io::Result<()> {
        if matches!(self.state, CaptureState::Recording) {
            self.toast = "Session is already active.".to_string();
            self.assert_capture_clock();
            return Ok(());
        }

        let capture_title = self.default_title.clone();
        self.title = capture_title.clone();
        self.transcription_status = TranscriptionStatus::idle();
        self.analysis_status = AnalysisStatus::idle();

        let mut left_audio = Vec::new();
        if let Some(previous) = self.session_path.clone() {
            left_audio = self.discard_left_session_audio(&previous);
            self.live_notes.extend(left_audio.iter().cloned());
        }

        let options = StartOptions {
            title: capture_title,
            consent: if self.consent_noted {
                ConsentMode::Noted
            } else {
                ConsentMode::NotYet
            },
            storage_dir: self.storage_dir.clone(),
            timezone: self.timezone.clone(),
        };
        let session = start_session(&options)?;
        // On the list of places from the first moment, so another Recall can
        // find this session while this one runs. Leaving the dashboard tries
        // again and reports a failure there.
        let _ = crate::places::try_remember(&options.storage_dir);

        self.session_path = Some(session.path.clone());
        self.started_at = Some(Instant::now());
        self.ended_at = None;
        self.accumulated = Duration::ZERO;
        self.take_index = 1;
        self.completed_take = 0;
        self.resumed = false;
        self.reset_capture_health();
        self.clear_mic_mute();
        match acquire_capture_lock(&session.path) {
            Ok(lock) => self.capture_lock = Some(lock),
            Err(error) => {
                self.session_path = Some(session.path);
                self.leave_recording_clock();
                self.toast = error.to_string();
                return Ok(());
            }
        }

        let (started, failures) = self.start_recorders(
            &session.path,
            &AudioTrack::Mic.segment_name(1),
            &AudioTrack::Call.segment_name(1),
        );

        if started.is_empty() {
            self.capture_lock = None;
            self.state = CaptureState::Ended;
            self.started_at = None;
            self.ended_at = Some(Instant::now());
            self.toast = format!(
                "Session created, but capture failed: {}",
                failures.join("; ")
            );
        } else {
            let _ = write_capture_progress(
                &session.path,
                CaptureProgress {
                    take_count: 1,
                    completed_take: 0,
                    elapsed_ms: 0,
                    transcribed_take: 0,
                },
            );
            self.state = CaptureState::Recording;
            self.toast = format!(
                "Recording {}: {}",
                started.join(" + "),
                session.path.display()
            );
        }

        self.live_notes = vec![
            "Microphone recording writes audio/mic-001.m4a.".to_string(),
            "Mic source changes are detected while recording.".to_string(),
            "System audio capture writes audio/call-001.m4a via CoreAudio process taps."
                .to_string(),
            "Press Enter to end and start transcription.".to_string(),
        ];
        if self.live_transcript_enabled {
            self.live_notes
                .push("Live transcript on. Press t to hide.".to_string());
        }
        for failure in failures {
            self.live_notes.push(failure);
        }
        self.live_notes.extend(left_audio);

        self.assert_capture_clock();
        Ok(())
    }

    /// Drop a finished overview when a new take starts so the Option cannot
    /// linger after percent is reset.
    fn wait_analysis_for_this_take(&mut self) {
        self.analysis_status.percent = 0;
        self.analysis_status.failed = false;
        self.analysis_status.overview = None;
        self.analysis_status.label = "Analysis waits for this take".to_string();
    }

    fn continue_capture(&mut self) -> io::Result<()> {
        if matches!(self.state, CaptureState::Recording) {
            self.toast = "Session is already active.".to_string();
            self.assert_capture_clock();
            return Ok(());
        }

        let Some(session_path) = self.session_path.clone() else {
            return self.start_capture();
        };

        let included_break = if let Some(ended_at) = self.ended_at.take() {
            self.accumulated += ended_at.elapsed();
            true
        } else {
            false
        };

        let continued = prepare_continued_take(&session_path)?;
        self.take_index = continued.take_index;
        self.reset_capture_health();
        self.clear_mic_mute();
        match acquire_capture_lock(&session_path) {
            Ok(lock) => self.capture_lock = Some(lock),
            Err(error) => {
                self.leave_recording_clock();
                self.ended_at = Some(Instant::now());
                self.toast = error.to_string();
                return Ok(());
            }
        }

        let (started, failures) =
            self.start_recorders(&session_path, &continued.mic_name, &continued.call_name);

        if started.is_empty() {
            self.capture_lock = None;
            self.state = CaptureState::Ended;
            self.ended_at = Some(Instant::now());
            self.toast = format!("Could not continue this session: {}", failures.join("; "));
        } else {
            let existing = read_capture_progress(&session_path);
            let _ = write_capture_progress(
                &session_path,
                CaptureProgress {
                    take_count: continued.take_index,
                    completed_take: self.completed_take,
                    elapsed_ms: self.elapsed().as_millis() as u64,
                    transcribed_take: existing.transcribed_take,
                },
            );
            self.started_at = Some(Instant::now());
            self.state = CaptureState::Recording;
            self.wait_analysis_for_this_take();
            let mut toast = if self.has_background_jobs() {
                "Continuing this session. Previous transcript still running in the background."
                    .to_string()
            } else {
                "Continuing this session. New audio will append.".to_string()
            };
            if earlier_takes_are_transcript_only(&session_path) {
                toast.push_str(" Earlier takes are transcript-only.");
            }
            self.toast = toast;
            self.live_notes.push(if included_break {
                "Continuing this session (audio appends; clock includes the break).".to_string()
            } else {
                "Continuing this session (audio appends; break not added to the clock).".to_string()
            });
            self.live_notes.push(format!(
                "Take {} writes audio/{} and audio/{}.",
                continued.take_index, continued.mic_name, continued.call_name
            ));
        }
        for failure in failures {
            self.live_notes.push(failure);
        }

        self.assert_capture_clock();
        Ok(())
    }

    fn reset_capture_health(&mut self) {
        self.system_capture_failed = false;
        self.system_capture_warning = None;
        self.mic_capture_warning = None;
        self.mic_device_label = None;
        self.mic_device_id = None;
        self.mic_restarts = 0;
        self.call_restarts = 0;
    }

    fn start_recorders(
        &mut self,
        session_path: &Path,
        mic_name: &str,
        call_name: &str,
    ) -> (Vec<&'static str>, Vec<String>) {
        let mut started = Vec::new();
        let mut failures = Vec::new();

        self.live_transcript.reset();
        self.live_scroll = 0;
        match MicRecorder::start(session_path, mic_name, self.live_transcript_enabled) {
            Ok(recorder) => {
                self.mic_recorder = Some(recorder);
                started.push("mic");
            }
            Err(error) => failures.push(format!("mic failed: {error}")),
        }

        match SystemRecorder::start(session_path, call_name, self.live_transcript_enabled) {
            Ok(recorder) => {
                self.system_recorder = Some(recorder);
                started.push("system audio");
            }
            Err(error) => {
                self.system_capture_failed = true;
                failures.push(format!("system audio failed: {error}"));
            }
        }

        (started, failures)
    }

    fn restart_mic_capture(&mut self) {
        let Some(session_path) = self.session_path.clone() else {
            self.mic_recorder = None;
            return;
        };
        let recording = matches!(self.state, CaptureState::Recording);
        let stop_requested = stop_mic_path(&session_path).exists();
        if !helper_restart_allowed(recording, stop_requested, self.mic_restarts) {
            self.mic_recorder = None;
            self.mic_level_percent = 0;
            self.mic_level_db = None;
            if !recording || stop_requested {
                self.clear_mic_mute();
                return;
            }
            self.toast = "Mic capture stopped. End this take and start a new one.".to_string();
            self.mic_capture_warning = Some(self.toast.clone());
            self.live_notes.push(self.toast.clone());
            return;
        }

        let take = self.take_index.max(1);
        let Some(name) = next_helper_part_name(AudioTrack::Mic, take, self.mic_restarts) else {
            self.mic_recorder = None;
            self.toast = "Mic capture stopped. End this take and start a new one.".to_string();
            self.mic_capture_warning = Some(self.toast.clone());
            self.live_notes.push(self.toast.clone());
            return;
        };
        self.mic_restarts += 1;
        self.toast = "Mic capture stopped; restarting.".to_string();
        self.live_notes
            .push(format!("{} Writing audio/{name}.", self.toast));

        let live = self.live_transcript_enabled;
        let muted = self.mic_muted;
        let Some(recorder) = self.mic_recorder.as_mut() else {
            return;
        };
        if let Err(error) = recorder.respawn(&session_path, &name, live) {
            self.mic_recorder = None;
            self.toast = format!("Mic capture stopped; restart failed: {error}");
            self.mic_capture_warning = Some(self.toast.clone());
            self.live_notes.push(self.toast.clone());
            return;
        }
        if muted {
            if let Some(recorder) = self.mic_recorder.as_ref() {
                let _ = recorder.set_muted(true);
            }
        }
    }

    fn restart_call_capture(&mut self) {
        let Some(session_path) = self.session_path.clone() else {
            self.system_recorder = None;
            return;
        };
        let recording = matches!(self.state, CaptureState::Recording);
        let stop_requested = stop_system_path(&session_path).exists();
        if !helper_restart_allowed(recording, stop_requested, self.call_restarts) {
            self.system_recorder = None;
            self.call_level_percent = 0;
            self.call_level_db = None;
            if recording && !stop_requested {
                self.system_capture_failed = true;
                self.toast = "Call capture stopped. End this take and start a new one.".to_string();
                self.system_capture_warning = Some(self.toast.clone());
                self.live_notes.push(self.toast.clone());
            }
            return;
        }

        let take = self.take_index.max(1);
        let Some(name) = next_helper_part_name(AudioTrack::Call, take, self.call_restarts) else {
            self.system_recorder = None;
            self.system_capture_failed = true;
            self.toast = "Call capture stopped. End this take and start a new one.".to_string();
            self.system_capture_warning = Some(self.toast.clone());
            self.live_notes.push(self.toast.clone());
            return;
        };
        self.call_restarts += 1;
        self.toast = "Call capture stopped; restarting.".to_string();
        self.live_notes
            .push(format!("{} Writing audio/{name}.", self.toast));

        let live = self.live_transcript_enabled;
        let Some(recorder) = self.system_recorder.as_mut() else {
            return;
        };
        if let Err(error) = recorder.respawn(&session_path, &name, live) {
            self.system_recorder = None;
            self.system_capture_failed = true;
            self.toast = format!("Call capture stopped; restart failed: {error}");
            self.system_capture_warning = Some(self.toast.clone());
            self.live_notes.push(self.toast.clone());
        }
    }

    fn toggle_consent(&mut self) {
        self.consent_noted = !self.consent_noted;
        self.toast = if self.consent_noted {
            "Consent noted for this local session.".to_string()
        } else {
            "Consent set back to not noted.".to_string()
        };
    }

    fn toggle_append_next(&mut self) {
        self.append_next = !self.append_next;
        self.toast = if self.append_next {
            "Next Enter will append another take to this session.".to_string()
        } else {
            "Next Enter will start a new session folder.".to_string()
        };
        if matches!(self.state, CaptureState::Ended) {
            self.replace_next_action_notes();
        }
    }

    fn toggle_keep_audio(&mut self) {
        self.keep_audio = !self.keep_audio;
        self.toast = if self.keep_audio {
            "This session will keep audio after transcript.".to_string()
        } else {
            "This session will discard audio after transcript (files still record during the take)."
                .to_string()
        };
    }

    fn replace_next_action_notes(&mut self) {
        self.live_notes.retain(|note| {
            !note.contains("Enter continues this session")
                && !note.contains("Enter starts a new session")
                && !note.contains("q leaves (next start is a new session)")
                && !note.contains("q leaves.")
        });
        self.live_notes.push(if self.append_next {
            "Audio finalized. Enter continues this session.".to_string()
        } else {
            "Audio finalized. Enter starts a new session folder.".to_string()
        });
        self.live_notes
            .push("s toggles append vs new. q leaves.".to_string());
    }

    fn end_capture(&mut self) {
        match self.state {
            CaptureState::Recording => {
                if let Some(started_at) = self.started_at.take() {
                    self.accumulated += started_at.elapsed();
                }
                self.stop_recorders();
                self.clear_mic_mute();
                self.ended_at = Some(Instant::now());
                self.state = CaptureState::Ended;
                self.completed_take = self.take_index.max(1);
                self.live_notes
                    .retain(|note| !note.contains("Press Enter to end"));
                self.replace_next_action_notes();
                if let Some(session_path) = &self.session_path {
                    let existing = read_capture_progress(session_path);
                    if let Err(error) = write_capture_progress(
                        session_path,
                        CaptureProgress {
                            take_count: self.take_index.max(1),
                            completed_take: self.completed_take,
                            elapsed_ms: self.elapsed().as_millis() as u64,
                            transcribed_take: existing.transcribed_take,
                        },
                    ) {
                        self.toast = format!(
                            "Take {} ended, but Recall could not save take state: {error}",
                            self.completed_take
                        );
                        self.live_notes.push(self.toast.clone());
                        self.assert_capture_clock();
                        return;
                    }
                    if self.completed_take == 1 {
                        let _ = copy_take1_aliases(session_path);
                    }
                }
                self.capture_lock = None;
                self.assert_capture_clock();
                self.start_transcription_job();
            }
            _ => {
                self.toast = "No active session to end.".to_string();
            }
        }
    }

    fn add_marker(&mut self) {
        if self.session_path.is_none() {
            self.toast = "Start or resume a session before adding markers.".to_string();
            return;
        }

        let marker = format!("{} marker dropped", self.elapsed_label());
        if let Some(session_path) = &self.session_path {
            if let Err(error) = append_session_marker(session_path, &self.elapsed_label()) {
                self.toast = format!("Marker created in memory, but failed to save: {error}");
                return;
            }
        }
        self.markers.push(marker.clone());
        self.live_notes.push(marker.clone());
        self.toast = format!("{marker} saved with the session");
    }

    fn start_manual_note(&mut self) {
        if self.session_path.is_none() {
            self.toast = "Start or resume a session before adding notes.".to_string();
            return;
        }

        // Opening `n` must not read the pasteboard. Paste is explicit (Cmd+V / Ctrl+I / Paste).
        self.note_draft = Some(NoteDraft::default());
        Self::set_note_mouse_capture(true);
        self.toast =
            "Click or use arrows to move. Enter saves, Ctrl+J or Shift+Enter newline, Cmd+V pastes."
                .to_string();
    }

    fn save_manual_note(&mut self) {
        let Some(draft) = self.note_draft.take() else {
            return;
        };
        Self::set_note_mouse_capture(false);
        if draft.is_empty() {
            self.toast = "Empty note discarded.".to_string();
            return;
        }

        let caption = draft.caption();
        let caption = caption.trim();
        let images = draft.images();
        let elapsed = self.elapsed_label();
        let Some(session_path) = self.session_path.clone() else {
            self.toast = "Start or resume a session before adding notes.".to_string();
            return;
        };
        let save_result = if images.is_empty() {
            append_session_note(&session_path, &elapsed, caption)
        } else {
            append_session_note_with_images(&session_path, &elapsed, caption, &images)
        };
        if let Err(error) = save_result {
            self.note_draft = Some(draft);
            Self::set_note_mouse_capture(true);
            self.toast = format!("Note created in memory, but failed to save: {error}");
            return;
        }

        let live = format_session_note_bullet(&elapsed, caption, &images)
            .map(|note| {
                let body = note.strip_prefix("- ").unwrap_or(&note);
                match body.split_once('\n') {
                    Some((first, _)) => format!("{first} …"),
                    None => body.to_string(),
                }
            })
            .unwrap_or_else(|| format!("`{elapsed}` {caption}"));
        self.live_notes.push(live.clone());
        self.toast = format!("{live} saved with the session");
    }

    fn refresh_sources(&mut self) {
        self.start_source_refresh();
        self.toast = "Refreshing capture sources.".to_string();
    }

    fn start_source_refresh_if_due(&mut self) {
        if !matches!(self.state, CaptureState::Ready | CaptureState::Recording) {
            return;
        }

        if self.source_receiver.is_some() {
            return;
        }

        if self.tick.saturating_sub(self.last_source_refresh_tick) < SOURCE_REFRESH_TICKS {
            return;
        }

        self.start_source_refresh();
    }

    fn start_source_refresh(&mut self) {
        if self.source_receiver.is_some() {
            return;
        }

        self.last_source_refresh_tick = self.tick;
        let (sender, receiver) = mpsc::channel();
        self.source_receiver = Some(receiver);
        thread::spawn(move || {
            let _ = sender.send(detect_sources());
        });
    }

    fn process_source_events(&mut self) {
        let mut latest = None;
        if let Some(receiver) = &self.source_receiver {
            while let Ok(summary) = receiver.try_recv() {
                latest = Some(summary);
            }
        }

        if let Some(summary) = latest {
            self.sources = summary;
            self.source_receiver = None;
        }
    }

    fn toggle_auto_analyze(&mut self) {
        self.auto_analyze = !self.auto_analyze;
        self.toast = if self.auto_analyze {
            format!("Auto-analyze enabled with {}.", self.agent_label())
        } else {
            "Auto-analyze disabled.".to_string()
        };
    }

    fn cycle_agent(&mut self) {
        let agents = known_agents();
        let next = match self.agent.as_deref() {
            None => agents.first().map(|agent| (*agent).to_string()),
            Some(current) => {
                let index = agents
                    .iter()
                    .position(|agent| *agent == current)
                    .map(|index| index + 1)
                    .unwrap_or(0);
                agents.get(index).map(|agent| (*agent).to_string())
            }
        };

        self.agent = next;
        self.toast = format!("Agent set to {}.", self.agent_label());
    }

    fn open_session_document(&mut self) {
        let Some(session_path) = self.session_path.clone() else {
            self.toast = "No session yet. Start a recording first.".to_string();
            return;
        };
        let document_path = primary_document_path(&session_path);
        if !document_path.exists() {
            self.toast = format!("No meeting document in {}", session_path.display());
            return;
        }
        match open_path(&document_path, None) {
            Ok(()) => self.toast = format!("Opened {}", document_path.display()),
            Err(error) => self.toast = format!("Could not open meeting: {error}"),
        }
    }

    fn open_session_folder(&mut self) {
        let Some(session_path) = self.session_path.clone() else {
            self.toast = "No session yet. Start a recording first.".to_string();
            return;
        };
        match open_path(&session_path, self.editor.as_deref()) {
            Ok(()) => self.toast = format!("Opened {}", session_path.display()),
            Err(error) => self.toast = format!("Could not open session folder: {error}"),
        }
    }

    fn process_mic_events(&mut self) {
        let Some(recorder) = self.mic_recorder.as_mut() else {
            return;
        };
        let events = recorder.drain_events();
        let mut clear_recorder = false;

        for event in events {
            match event.event_type.as_str() {
                "recording_started" => {
                    let path = event.path.unwrap_or_else(|| "audio/mic.m4a".to_string());
                    self.mic_device_label = event.device_name.clone();
                    self.mic_device_id = event.device_id.clone();
                    self.toast = match &self.mic_device_label {
                        Some(device) => format!("Mic recording started on {device}: {path}"),
                        None => format!("Mic recording started: {path}"),
                    };
                    self.live_notes.push(self.toast.clone());
                }
                "device_changed" => {
                    self.mic_device_label = event.device_name.clone();
                    self.mic_device_id = event.device_id.clone();
                    let elapsed = event
                        .elapsed_seconds
                        .map(|value| format!("{value:.1}s"))
                        .unwrap_or_else(|| self.elapsed_label());
                    let device = self
                        .mic_device_label
                        .clone()
                        .unwrap_or_else(|| "unknown input".to_string());
                    let warning =
                        format!("Mic input changed at {elapsed}: {device}. Watch the mic meter.");
                    self.mic_capture_warning = Some(warning.clone());
                    self.toast = warning.clone();
                    self.live_notes.push(warning);
                }
                "level" => {
                    if event.device_name.is_some() {
                        self.mic_device_label = event.device_name.clone();
                    }
                    if event.device_id.is_some() {
                        self.mic_device_id = event.device_id.clone();
                    }
                    if self.mic_muted {
                        self.mic_level_db = Some(f32::NEG_INFINITY);
                        self.mic_level_percent = 0;
                    } else if let Some(level_db) = event.level_db {
                        self.mic_level_db = Some(level_db);
                        self.mic_level_percent = db_to_percent(level_db);
                    } else {
                        self.mic_level_db = None;
                        self.mic_level_percent = 0;
                    }
                }
                "recording_stopped" => {
                    let path = event.path.unwrap_or_else(|| "audio/mic.m4a".to_string());
                    let elapsed = event
                        .elapsed_seconds
                        .map(|value| format!(" after {value:.1}s"))
                        .unwrap_or_default();
                    self.toast = format!("Mic recording saved{elapsed}: {path}");
                    clear_recorder = true;
                    self.clear_mic_mute();
                    self.mic_level_percent = 0;
                    self.mic_level_db = None;
                    break;
                }
                "error" => {
                    self.toast = event
                        .message
                        .unwrap_or_else(|| "Mic recorder reported an error.".to_string());
                    self.mic_capture_warning = Some(self.toast.clone());
                    self.live_notes.push(format!("mic failed: {}", self.toast));
                }
                "live_transcript" => {
                    if let Some(text) = event.text {
                        self.live_transcript
                            .apply_mic(text, event.volatile.unwrap_or(false));
                    }
                }
                "live_transcript_unavailable" => {
                    self.toast = "Live text stopped; still recording.".to_string();
                    if let Some(message) = event.message {
                        self.live_notes
                            .push(format!("Live text unavailable: {message}"));
                    } else {
                        self.live_notes.push(self.toast.clone());
                    }
                }
                _ => {}
            }
        }

        if clear_recorder {
            self.mic_recorder = None;
            return;
        }

        if let Some(recorder) = self.mic_recorder.as_mut() {
            match recorder.try_wait() {
                Ok(Some(status)) => {
                    self.mic_level_percent = 0;
                    self.mic_level_db = None;
                    let warning = format!(
                        "Mic recorder stopped unexpectedly at {} ({status}).",
                        self.elapsed_label()
                    );
                    self.mic_capture_warning = Some(warning.clone());
                    self.live_notes.push(warning);
                    self.restart_mic_capture();
                }
                Ok(None) => {}
                Err(error) => {
                    let warning = format!("Mic recorder health check failed: {error}");
                    self.mic_capture_warning = Some(warning.clone());
                    self.toast = warning.clone();
                    self.live_notes.push(warning);
                }
            }
        }
    }

    fn process_system_events(&mut self) {
        let Some(recorder) = self.system_recorder.as_mut() else {
            return;
        };
        let events = recorder.drain_events();
        let mut clear_recorder = false;

        for event in events {
            match event.event_type.as_str() {
                "recording_started" => {
                    let path = event.path.unwrap_or_else(|| "audio/call.m4a".to_string());
                    self.toast = format!("System audio recording started: {path}");
                }
                "level" => {
                    if let Some(level_db) = event.level_db {
                        self.call_level_db = Some(level_db);
                        self.call_level_percent = db_to_percent(level_db);
                    } else {
                        self.call_level_db = None;
                        self.call_level_percent = 0;
                    }
                }
                "recording_stopped" => {
                    let path = event.path.unwrap_or_else(|| "audio/call.m4a".to_string());
                    let elapsed = event
                        .elapsed_seconds
                        .map(|value| format!(" after {value:.1}s"))
                        .unwrap_or_default();
                    self.toast = format!("System audio saved{elapsed}: {path}");
                    clear_recorder = true;
                    self.call_level_percent = 0;
                    self.call_level_db = None;
                    break;
                }
                "live_transcript" => {
                    if let Some(text) = event.text {
                        self.live_transcript
                            .apply_call(text, event.volatile.unwrap_or(false));
                    }
                }
                "live_transcript_unavailable" => {
                    self.toast = "Live text stopped; still recording.".to_string();
                    if let Some(message) = event.message {
                        self.live_notes
                            .push(format!("Live text unavailable: {message}"));
                    } else {
                        self.live_notes.push(self.toast.clone());
                    }
                }
                "error" => {
                    self.toast = event
                        .message
                        .unwrap_or_else(|| "System audio recorder reported an error.".to_string());
                    self.live_notes
                        .push(format!("system audio failed: {}", self.toast));
                    self.system_capture_warning = Some(self.toast.clone());
                }
                _ => {}
            }
        }

        if clear_recorder {
            self.system_recorder = None;
            return;
        }

        if let Some(recorder) = self.system_recorder.as_mut() {
            match recorder.try_wait() {
                Ok(Some(status)) => {
                    let warning = format!(
                        "System audio recorder stopped unexpectedly at {} ({status}).",
                        self.elapsed_label()
                    );
                    self.system_capture_warning = Some(warning.clone());
                    self.live_notes.push(warning);
                    self.restart_call_capture();
                }
                Ok(None) => {}
                Err(error) => {
                    let warning = format!("System audio health check failed: {error}");
                    self.system_capture_warning = Some(warning.clone());
                    self.toast = warning.clone();
                    self.live_notes.push(warning);
                }
            }
        }
    }

    fn start_transcription_job(&mut self) {
        let Some(session_path) = self.session_path.clone() else {
            self.toast = "Session ended, but no session path was available.".to_string();
            return;
        };
        let generation = self.completed_take.max(1);

        let (sender, receiver) = mpsc::channel();
        self.transcription_jobs.push(TranscriptionJob {
            session_path: session_path.clone(),
            generation,
            receiver,
        });
        if self.is_current_session(&session_path) {
            self.transcription_status = TranscriptionStatus::queued();
        }
        self.toast = if generation > 1 {
            format!("Take {generation} ended. Finalizing transcript…")
        } else {
            "Session ended. Finalizing transcript…".to_string()
        };
        self.live_notes.push(if generation > 1 {
            format!("Take {generation} queued a full re-transcribe of all audio.")
        } else {
            "Transcription queued for this session.".to_string()
        });

        let engine = self.engine;
        let ffmpeg_bin = self.ffmpeg_bin.clone();
        let whisper_bin = self.whisper_bin.clone();
        let model_path = self.model_path.clone();
        let parakeet_bin = self.parakeet_bin.clone();
        let parakeet_model = self.parakeet_model.clone();
        let parakeet_cache_dir = self.parakeet_cache_dir.clone();
        let require_parakeet = self.require_parakeet;
        let require_apple = self.require_apple;
        let chunk_seconds = self.chunk_seconds;
        let keep_audio = self.keep_audio;

        thread::spawn(move || {
            let event_session_path = session_path.clone();
            let options = TranscribeOptions {
                target: TranscribeTarget::Session(session_path),
                track: TrackSelection::Both,
                storage_dir: None,
                engine,
                ffmpeg_bin,
                model_path,
                whisper_bin,
                parakeet_bin,
                parakeet_model,
                parakeet_cache_dir,
                chunk_seconds,
                keep_wav: false,
                require_parakeet,
                require_apple,
                generation: Some(generation),
                keep_audio,
                session_is_open: true,
            };

            let progress_sender = sender.clone();
            let progress_session_path = event_session_path.clone();
            let result = transcribe_with_progress(&options, |progress| {
                let _ = progress_sender.send(TranscriptionUiEvent::Progress {
                    session_path: progress_session_path.clone(),
                    generation,
                    progress,
                });
            });

            match result {
                Ok(result) => {
                    let _ = sender.send(TranscriptionUiEvent::Complete {
                        session_path: event_session_path,
                        generation,
                        transcript_path: result.transcript_path,
                        published: result.published,
                        notes: result.notes,
                    });
                }
                Err(error) => {
                    let _ = sender.send(TranscriptionUiEvent::Failed {
                        session_path: event_session_path,
                        generation,
                        message: error.to_string(),
                    });
                }
            }
        });
    }

    fn process_transcription_events(&mut self) {
        let mut events = Vec::new();

        for (index, job) in self.transcription_jobs.iter().enumerate() {
            while let Ok(event) = job.receiver.try_recv() {
                events.push((index, event));
            }
        }

        let mut finished_jobs = Vec::new();

        for (job_index, event) in events {
            match event {
                TranscriptionUiEvent::Progress {
                    session_path,
                    generation,
                    progress,
                } => {
                    if self.should_apply_generation(&session_path, generation) {
                        self.apply_transcription_progress(progress);
                    }
                }
                TranscriptionUiEvent::Complete {
                    session_path,
                    generation,
                    transcript_path,
                    published,
                    notes,
                } => {
                    self.live_notes.extend(notes);
                    let apply =
                        published && self.should_apply_generation(&session_path, generation);
                    if apply {
                        self.transcription_status.label = "Transcript ready".to_string();
                        self.transcription_status.percent = 100;
                        self.transcription_status.transcript_path = Some(transcript_path.clone());
                        self.transcription_status.failed = false;
                        self.toast = format!("Transcript ready: {}", transcript_path.display());
                        self.live_notes
                            .push(format!("Transcript ready: {}", transcript_path.display()));
                    } else if self.is_current_session(&session_path) {
                        self.live_notes.push(format!(
                            "Ignored stale take {generation} transcript after a newer take."
                        ));
                    } else {
                        self.live_notes.push(format!(
                            "Transcript ready for {}.",
                            Self::session_label(&session_path)
                        ));
                        if published {
                            self.live_notes
                                .extend(self.discard_left_session_audio(&session_path));
                        }
                    }
                    if apply && self.auto_analyze {
                        self.start_analysis_job(session_path, generation);
                    }
                    finished_jobs.push(job_index);
                }
                TranscriptionUiEvent::Failed {
                    session_path,
                    generation,
                    message,
                } => {
                    if self.should_apply_generation(&session_path, generation) {
                        self.transcription_status.label = "Transcription failed".to_string();
                        self.transcription_status.percent = 0;
                        self.transcription_status.failed = true;
                        self.toast = format!("Transcription failed: {message}");
                    }
                    if !self.is_current_session(&session_path)
                        || self.should_apply_generation(&session_path, generation)
                    {
                        self.live_notes.push(format!(
                            "Transcription failed for {}: {message}",
                            Self::session_label(&session_path)
                        ));
                    }
                    finished_jobs.push(job_index);
                }
            }
        }

        finished_jobs.sort_unstable();
        finished_jobs.dedup();
        for index in finished_jobs.into_iter().rev() {
            self.transcription_jobs.remove(index);
        }
    }

    fn start_analysis_job(&mut self, session_path: PathBuf, generation: u32) {
        if self
            .analysis_jobs
            .iter()
            .any(|job| job.session_path == session_path && job.generation == generation)
        {
            return;
        }

        let Some(agent) = self.agent.clone() else {
            if self.should_apply_generation(&session_path, generation) {
                self.analysis_status.label = "Analysis skipped: no agent".to_string();
                self.analysis_status.percent = 0;
                self.toast = "Analysis skipped because no agent is selected.".to_string();
            }
            self.live_notes.push(format!(
                "Analysis skipped for {}: no agent selected.",
                Self::session_label(&session_path)
            ));
            return;
        };

        let preset = self.preset.clone();
        let (sender, receiver) = mpsc::channel();
        self.analysis_jobs.push(AnalysisJob {
            session_path: session_path.clone(),
            generation,
            receiver,
        });
        if self.should_apply_generation(&session_path, generation) {
            self.analysis_status = AnalysisStatus::running(&agent);
        }
        self.toast = format!("Analysis queued with {agent}.");
        self.live_notes.push(format!(
            "Analysis queued with {agent} for take {generation}."
        ));

        thread::spawn(move || {
            let original_session_path = session_path.clone();
            let launch = RecallConfig::load().analysis.launches.get(&agent);
            let options = AnalyzeOptions {
                target: AnalyzeTarget::Session(session_path),
                storage_dir: None,
                agent,
                preset,
                dry_run: false,
                generation: Some(generation),
                launch,
            };
            match analyze(&options) {
                Ok(result) => {
                    let meeting_path = result.session_path.join("meeting.md");
                    let _ = sender.send(AnalysisUiEvent::Complete {
                        original_session_path,
                        session_path: result.session_path,
                        generation,
                        meeting_path,
                        generated_title: result.generated_title,
                        overview: result.overview,
                        published: result.published,
                    });
                }
                Err(error) => {
                    let _ = sender.send(AnalysisUiEvent::Failed {
                        session_path: original_session_path,
                        generation,
                        message: error.to_string(),
                    });
                }
            }
        });
    }

    fn process_analysis_events(&mut self) {
        let mut events = Vec::new();

        for (index, job) in self.analysis_jobs.iter().enumerate() {
            while let Ok(event) = job.receiver.try_recv() {
                events.push((index, event));
            }
        }

        let mut finished_jobs = Vec::new();

        for (job_index, event) in events {
            match event {
                AnalysisUiEvent::Complete {
                    original_session_path,
                    session_path,
                    generation,
                    meeting_path,
                    generated_title,
                    overview,
                    published,
                } => {
                    let apply = published
                        && self.should_apply_generation(&original_session_path, generation);
                    if apply {
                        let mut session_path = session_path;
                        let mut meeting_path = meeting_path;
                        if let Some(title) = generated_title.clone() {
                            if self.take_index <= 1
                                && self.completed_take <= 1
                                && matches!(self.state, CaptureState::Ended)
                            {
                                if let Ok(renamed) =
                                    maybe_rename_session_dir_for_title(&session_path, &title)
                                {
                                    if renamed != session_path {
                                        meeting_path = renamed.join("meeting.md");
                                        session_path = renamed;
                                    }
                                }
                            }
                            self.title = title.clone();
                            self.live_notes.push(format!("Session titled: {title}"));
                        }
                        self.session_path = Some(session_path.clone());
                        if self.transcription_status.transcript_path.is_some() {
                            self.transcription_status.transcript_path =
                                Some(session_path.join("transcript.md"));
                        }
                        self.analysis_status =
                            AnalysisStatus::ready(meeting_path.clone(), overview);
                        self.toast = "Meeting notes ready.".to_string();
                        self.live_notes
                            .push(format!("Meeting ready: {}", meeting_path.display()));
                    } else if self.is_current_session(&original_session_path) {
                        self.live_notes.push(format!(
                            "Ignored stale take {generation} analysis after a newer take."
                        ));
                    } else {
                        self.live_notes.push(format!(
                            "Analysis ready for {}.",
                            Self::session_label(&session_path)
                        ));
                    }
                    finished_jobs.push(job_index);
                }
                AnalysisUiEvent::Failed {
                    session_path,
                    generation,
                    message,
                } => {
                    if self.should_apply_generation(&session_path, generation) {
                        self.analysis_status.label = "Analysis failed".to_string();
                        self.analysis_status.percent = 0;
                        self.analysis_status.failed = true;
                        self.toast = format!("Analysis failed: {message}");
                    }
                    if !self.is_current_session(&session_path)
                        || self.should_apply_generation(&session_path, generation)
                    {
                        self.live_notes.push(format!(
                            "Analysis failed for {}: {message}",
                            Self::session_label(&session_path)
                        ));
                    }
                    finished_jobs.push(job_index);
                }
            }
        }

        finished_jobs.sort_unstable();
        finished_jobs.dedup();
        for index in finished_jobs.into_iter().rev() {
            self.analysis_jobs.remove(index);
        }
    }

    fn apply_transcription_progress(&mut self, progress: TranscriptionProgress) {
        match progress {
            TranscriptionProgress::Started {
                session_path,
                engine,
                model,
                note,
            } => {
                let model_short = model.rsplit(['/', '\\']).next().unwrap_or(model.as_str());
                self.transcription_status.label =
                    format!("Transcription started ({}, {model_short})", engine.as_str());
                self.transcription_status.percent = 2;
                self.live_notes.push(format!(
                    "Transcription started ({}): {}",
                    engine.as_str(),
                    session_path.display()
                ));
                if let Some(note) = note {
                    self.live_notes.push(note);
                    self.toast = self.live_notes.last().cloned().unwrap_or_default();
                }
            }
            TranscriptionProgress::ModelDownloadStarted {
                model,
                cache_path,
                expected_bytes,
            } => {
                self.transcription_status.label = format!(
                    "Downloading Parakeet model ({model}, ~{}) — one-time",
                    format_bytes(expected_bytes)
                );
                self.transcription_status.percent = 1;
                self.transcription_status.failed = false;
                self.toast = self.transcription_status.label.clone();
                self.live_notes.push(format!(
                    "Downloading {model} (~{}) to {} — one-time, reused across sessions.",
                    format_bytes(expected_bytes),
                    cache_path.display()
                ));
            }
            TranscriptionProgress::ModelDownloadProgress {
                model,
                cache_path,
                downloaded_bytes,
                total_bytes,
                bytes_per_sec,
            } => {
                self.transcription_status.label = format_model_download_label(
                    &model,
                    downloaded_bytes,
                    total_bytes,
                    bytes_per_sec,
                );
                self.transcription_status.percent = downloaded_bytes
                    .saturating_mul(99)
                    .checked_div(total_bytes)
                    .unwrap_or(1)
                    .clamp(1, 99) as u16;
                self.toast = format!(
                    "{}  Cache: {}",
                    self.transcription_status.label,
                    cache_path.display()
                );
            }
            TranscriptionProgress::ModelDownloadFinished { model, cache_path } => {
                self.transcription_status.label =
                    format!("Parakeet model ready ({model}). Starting transcription.");
                self.transcription_status.percent = 8;
                self.toast = self.transcription_status.label.clone();
                self.live_notes
                    .push(format!("Model cached at {}", cache_path.display()));
            }
            TranscriptionProgress::TrackStarted {
                track,
                chunks,
                elapsed_secs,
            } => {
                self.transcription_status.label =
                    format!("Transcribing {track}: {chunks} chunk(s) ({elapsed_secs}s)");
                self.transcription_status.percent = 8;
            }
            TranscriptionProgress::ChunkStarted {
                track,
                index,
                total,
                elapsed_secs,
            } => {
                self.transcription_status.label =
                    format!("Transcribing {track} chunk {index}/{total} ({elapsed_secs}s)");
                let completed = index.saturating_sub(1) as f64;
                self.transcription_status.percent =
                    (8.0 + (completed / total.max(1) as f64) * 80.0).round() as u16;
            }
            TranscriptionProgress::TrackFinished {
                track,
                text_len,
                chunks,
                elapsed_secs,
            } => {
                self.transcription_status.label = format!(
                    "Finished {track}: {text_len} chars across {chunks} chunk(s) ({elapsed_secs}s)"
                );
                self.transcription_status.percent = 90;
            }
            TranscriptionProgress::Finished {
                transcript_path,
                elapsed_secs,
            } => {
                self.transcription_status.label =
                    format!("Finalizing transcript ({elapsed_secs}s)");
                self.transcription_status.percent = 99;
                self.transcription_status.transcript_path = Some(transcript_path);
            }
        }
    }

    fn stop_mic_recorder(&mut self) {
        if let Some(mut recorder) = self.mic_recorder.take() {
            match recorder.stop() {
                Ok(()) => {
                    self.mic_level_percent = 0;
                    self.mic_level_db = None;
                }
                Err(error) => {
                    self.toast = format!("Failed to stop mic recorder cleanly: {error}");
                }
            }
        }
        self.clear_mic_mute();
    }

    fn stop_system_recorder(&mut self) {
        if let Some(mut recorder) = self.system_recorder.take() {
            match recorder.stop() {
                Ok(()) => {
                    self.call_level_percent = 0;
                    self.call_level_db = None;
                }
                Err(error) => {
                    self.toast = format!("Failed to stop system recorder cleanly: {error}");
                }
            }
        }
    }

    fn stop_recorders(&mut self) {
        self.stop_mic_recorder();
        self.stop_system_recorder();
    }

    fn elapsed(&self) -> Duration {
        match (self.state, self.started_at) {
            (CaptureState::Recording, Some(started_at)) => self.accumulated + started_at.elapsed(),
            _ => self.accumulated,
        }
    }

    fn elapsed_label(&self) -> String {
        let elapsed = self.elapsed().as_secs();
        let minutes = elapsed / 60;
        let seconds = elapsed % 60;
        format!("{minutes:02}:{seconds:02}")
    }

    fn status_label(&self) -> &'static str {
        match self.state {
            CaptureState::Ready => "READY",
            CaptureState::Recording => "REC",
            CaptureState::Ended => "ENDED",
        }
    }

    fn status_color(&self) -> Color {
        match self.state {
            CaptureState::Ready => Color::Cyan,
            CaptureState::Recording => Color::Red,
            CaptureState::Ended => Color::Green,
        }
    }

    fn render(&mut self, frame: &mut Frame) {
        let area = frame.area();
        let footer_height = if self.note_draft.is_some() { 6 } else { 3 };
        let decisions_height = if self.analysis_overview().is_some() {
            6
        } else {
            3
        };
        let status_height = self.status_box_height(area.width, area.height);
        let main = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(3),
                Constraint::Length(4),
                Constraint::Length(status_height),
                Constraint::Min(4),
                Constraint::Length(decisions_height),
                Constraint::Length(footer_height),
            ])
            .split(area);

        self.render_header(frame, main[0]);
        self.render_levels(frame, main[1]);
        self.render_status(frame, main[2]);
        self.render_live_recall(frame, main[3]);
        self.render_now(frame, main[4]);
        self.render_footer(frame, main[5]);
    }

    /// Right-hand header columns reserved for the state word, clock, and mute badge.
    const HEADER_SLOT_COLS: usize = 22;

    fn render_header(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default().borders(Borders::ALL);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width == 0 || inner.height == 0 {
            return;
        }
        let slot_width = (Self::HEADER_SLOT_COLS as u16).min(inner.width);
        let chunks = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(0), Constraint::Length(slot_width)])
            .split(inner);
        frame.render_widget(Paragraph::new(self.header_left(chunks[0].width)), chunks[0]);
        frame.render_widget(
            Paragraph::new(Line::from(self.header_slot_spans())),
            chunks[1],
        );
    }

    fn header_left(&self, width: u16) -> Line<'static> {
        let version_text = format!(" {}  ", env!("CARGO_PKG_VERSION"));
        let fixed =
            UnicodeWidthStr::width(" Recall ") + UnicodeWidthStr::width(version_text.as_str());
        let title_cols = (width as usize).saturating_sub(fixed);
        let mut spans = vec![
            Span::styled(
                " Recall ",
                Style::default().fg(Color::Black).bg(Color::Cyan),
            ),
            Span::styled(version_text, Style::default().fg(Color::DarkGray)),
        ];
        if title_cols > 0 {
            let title = pad_columns(&fit_one_row(&self.title, title_cols), title_cols);
            spans.push(Span::raw(title));
        }
        Line::from(spans)
    }

    fn header_slot_spans(&self) -> Vec<Span<'static>> {
        let status = format!("  {} {}", self.status_label(), self.elapsed_label());
        let status_style = Style::default()
            .fg(self.status_color())
            .add_modifier(Modifier::BOLD);
        let muted = self.mic_muted && matches!(self.state, CaptureState::Recording);
        if muted {
            let badge = "  MIC MUTED";
            let budget = Self::HEADER_SLOT_COLS.saturating_sub(UnicodeWidthStr::width(badge));
            let status = pad_columns(&status, budget);
            vec![
                Span::styled(status, status_style),
                Span::styled(
                    badge,
                    Style::default()
                        .fg(Color::Black)
                        .bg(Color::Yellow)
                        .add_modifier(Modifier::BOLD),
                ),
            ]
        } else {
            vec![Span::styled(
                pad_columns(&status, Self::HEADER_SLOT_COLS),
                status_style,
            )]
        }
    }

    fn render_levels(&self, frame: &mut Frame, area: Rect) {
        let block = Block::default().title(" Levels ").borders(Borders::ALL);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.height == 0 {
            return;
        }
        let rows = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Length(1), Constraint::Length(1)])
            .split(inner);
        let width = area.width;
        frame.render_widget(
            Paragraph::new(self.level_line("Mic", self.mic_readout(), width)),
            rows[0],
        );
        frame.render_widget(
            Paragraph::new(self.level_line("Call", self.call_readout(), width)),
            rows[1],
        );
    }

    fn level_line(&self, name: &str, readout: LevelReadout, term_width: u16) -> Line<'static> {
        let readout = if self.quiet_mode {
            steady_quiet_readout(readout)
        } else {
            readout
        };
        let columns = level_bar_columns(term_width, readout.note);
        let value = pad_columns(&readout.value, 8);
        let bar = level_bar(readout.percent, columns);
        let accent = self.meter_accent(name, &readout);
        let label = Style::default().fg(accent);
        let bar_style = label.add_modifier(Modifier::BOLD);
        Line::from(vec![
            Span::styled(format!(" {name:<4}"), label),
            Span::raw("  "),
            Span::styled(value, label),
            Span::raw(" "),
            Span::styled(bar, bar_style),
            Span::raw(format!("  {}", readout.note)),
        ])
    }

    /// Mic is cyan and Call is magenta. Mute and capture warnings turn that meter yellow.
    fn meter_accent(&self, name: &str, readout: &LevelReadout) -> Color {
        let recording = matches!(self.state, CaptureState::Recording);
        let warning = readout.value == "muted"
            || (recording && name == "Mic" && self.mic_capture_warning.is_some())
            || (recording
                && name == "Call"
                && (self.system_capture_warning.is_some() || self.system_capture_failed));
        if warning {
            Color::Yellow
        } else if name == "Call" {
            Color::Magenta
        } else {
            Color::Cyan
        }
    }

    fn mic_readout(&self) -> LevelReadout {
        match self.state {
            CaptureState::Ready => LevelReadout::idle("not recording"),
            CaptureState::Ended => LevelReadout {
                value: "saved".to_string(),
                percent: 0,
                note: "take ended",
            },
            CaptureState::Recording if self.mic_muted => LevelReadout {
                value: "muted".to_string(),
                percent: 0,
                note: "Recall only",
            },
            CaptureState::Recording if self.mic_recorder.is_some() => {
                LevelReadout::from_db(self.mic_level_db, self.mic_level_percent)
            }
            CaptureState::Recording => LevelReadout::idle("not recording"),
        }
    }

    fn call_readout(&self) -> LevelReadout {
        match self.state {
            CaptureState::Ready => LevelReadout::idle("not recording"),
            CaptureState::Ended => LevelReadout::idle("take ended"),
            CaptureState::Recording if self.system_recorder.is_some() => {
                LevelReadout::from_db(self.call_level_db, self.call_level_percent)
            }
            CaptureState::Recording => LevelReadout::idle("not recording"),
        }
    }

    fn render_status(&self, frame: &mut Frame, area: Rect) {
        let line = self.status_line();
        let mut paragraph = Paragraph::new(line.clone()).block(
            Block::default()
                .title(Span::styled(
                    " Status ",
                    Style::default()
                        .fg(self.status_title_color())
                        .add_modifier(Modifier::BOLD),
                ))
                .borders(Borders::ALL),
        );
        if area.height > 3 {
            let inner_width = area.width.saturating_sub(2);
            let inner_height = area.height.saturating_sub(2);
            let rows = wrapped_paragraph_rows(line, inner_width);
            let skip = rows.saturating_sub(inner_height);
            paragraph = paragraph.wrap(Wrap { trim: false }).scroll((skip, 0));
        }
        frame.render_widget(paragraph, area);
    }

    /// Ended failure toasts grow and wrap. Ready and Recording stay one line
    /// so the take screen does not reflow while a take is in progress.
    fn status_box_height(&self, term_width: u16, term_height: u16) -> u16 {
        const STEADY: u16 = 3;
        if !matches!(self.state, CaptureState::Ended) || self.alarm_toast().is_none() {
            return STEADY;
        }
        let inner = term_width.saturating_sub(2);
        if inner == 0 {
            return STEADY;
        }
        let content_rows = wrapped_paragraph_rows(self.status_line(), inner);
        if content_rows <= 1 {
            return STEADY;
        }
        let footer = if self.note_draft.is_some() { 6 } else { 3 };
        let decisions = if self.analysis_overview().is_some() {
            6
        } else {
            3
        };
        let reserved = 3 + 4 + 4 + decisions + footer;
        let max_box = term_height.saturating_sub(reserved).max(STEADY);
        content_rows.saturating_add(2).clamp(STEADY, max_box)
    }

    fn status_title_color(&self) -> Color {
        if self.alarm_toast().is_some() {
            Color::Red
        } else {
            self.status_color()
        }
    }

    fn status_line(&self) -> Line<'static> {
        let sentence = self.status_sentence();
        if self.alarm_toast().is_some() {
            return Line::from(Span::styled(
                format!(" {}", flatten_status(&sentence)),
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }
        let mut spans = vec![Span::raw(" ")];
        for (index, part) in sentence.split(" · ").enumerate() {
            if index > 0 {
                spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));
            }
            spans.push(Span::styled(
                part.to_string(),
                self.status_part_style(index, part),
            ));
        }
        Line::from(spans)
    }

    fn status_part_style(&self, index: usize, part: &str) -> Style {
        if index == 0 {
            return Style::default()
                .fg(self.status_color())
                .add_modifier(Modifier::BOLD);
        }
        let lower = part.to_ascii_lowercase();
        if lower.contains("warning") || lower.contains("mic muted") || lower.contains("unavailable")
        {
            return Style::default().fg(Color::Yellow);
        }
        if lower.contains("mic") {
            return Style::default().fg(Color::Cyan);
        }
        if lower.contains("call") {
            return Style::default().fg(Color::Magenta);
        }
        if part == "quiet" {
            Style::default().fg(Color::DarkGray)
        } else {
            Style::default()
        }
    }

    fn status_sentence(&self) -> String {
        if let Some(alarm) = self.alarm_toast() {
            return alarm.to_string();
        }
        let sentence = match self.state {
            CaptureState::Ready => {
                let consent = if self.consent_noted {
                    "noted"
                } else {
                    "not noted"
                };
                format!("Ready · mic idle · call idle · consent {consent}")
            }
            CaptureState::Recording => self.recording_sentence(),
            CaptureState::Ended => {
                let next = if self.append_next {
                    "next take appends"
                } else {
                    "next take is new"
                };
                format!(
                    "Take ended {} · {} · {next}",
                    self.elapsed_label(),
                    self.ended_transcript_phrase()
                )
            }
        };
        if self.quiet_mode {
            format!("{sentence} · quiet")
        } else {
            sentence
        }
    }

    fn recording_sentence(&self) -> String {
        let mic = self.mic_phrase();
        let call = self.call_phrase();
        if self.mic_muted && call.starts_with("call live") {
            format!("Recording · {mic} · {call} · not muted in Zoom")
        } else if call == "call silent" {
            format!("Recording · {mic} · call silent · meter cleared")
        } else {
            format!("Recording · {mic} · {call}")
        }
    }

    fn mic_phrase(&self) -> String {
        if self.mic_muted && matches!(self.state, CaptureState::Recording) {
            return "MIC MUTED for Recall".to_string();
        }
        if let Some(warning) = &self.mic_capture_warning {
            return format!("mic warning: {warning}");
        }
        if self.mic_recorder.is_some() {
            return match self.mic_level_db {
                Some(level_db) if level_is_audible(level_db) => {
                    if self.quiet_mode {
                        "mic live".to_string()
                    } else {
                        format!(
                            "mic live {}",
                            format_level_percent(display_percent(self.mic_level_percent))
                        )
                    }
                }
                _ => "mic silent".to_string(),
            };
        }
        "mic idle".to_string()
    }

    fn call_phrase(&self) -> String {
        if let Some(warning) = &self.system_capture_warning {
            return format!("call warning: {warning}");
        }
        if self.system_recorder.is_some() {
            return match self.call_level_db {
                Some(level_db) if level_is_audible(level_db) => {
                    if self.quiet_mode {
                        "call live".to_string()
                    } else {
                        format!(
                            "call live {}",
                            format_level_percent(display_percent(self.call_level_percent))
                        )
                    }
                }
                _ => "call silent".to_string(),
            };
        }
        if self.system_capture_failed {
            return "call unavailable".to_string();
        }
        "call idle".to_string()
    }

    fn ended_transcript_phrase(&self) -> &'static str {
        if self.transcription_status.failed {
            "transcript failed"
        } else if self.transcription_status.percent >= 100 && self.transcription_jobs.is_empty() {
            "transcript ready"
        } else if self.transcription_status.percent > 0 || !self.transcription_jobs.is_empty() {
            "finalizing transcript"
        } else {
            "transcript idle"
        }
    }

    fn alarm_toast(&self) -> Option<&str> {
        let toast = self.toast.trim();
        if toast.is_empty() {
            return None;
        }
        let lower = toast.to_ascii_lowercase();
        if lower.contains("fail")
            || lower.contains("could not")
            || lower.contains("error")
            || lower.contains("stopped")
        {
            Some(toast)
        } else {
            None
        }
    }

    fn render_now(&self, frame: &mut Frame, area: Rect) {
        if self.analysis_overview().is_some() {
            let bottom = Layout::default()
                .direction(Direction::Horizontal)
                .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
                .split(area);
            self.render_decisions(frame, bottom[0]);
            self.render_actions(frame, bottom[1]);
            return;
        }
        frame.render_widget(
            Paragraph::new(format!(" {}", self.now_line()))
                .block(Block::default().title(" Decisions ").borders(Borders::ALL)),
            area,
        );
    }

    fn now_line(&self) -> String {
        if self.resumed && matches!(self.state, CaptureState::Ended) {
            return "Resumed previous session. Enter records another take in this session."
                .to_string();
        }
        match self.state {
            CaptureState::Ready => "No session yet. Enter starts the take.".to_string(),
            CaptureState::Recording => self.recording_now_line(),
            CaptureState::Ended if self.append_next => {
                "Audio finalized. Enter records another take in this session.".to_string()
            }
            CaptureState::Ended => {
                "Audio finalized. Enter starts a new session folder.".to_string()
            }
        }
    }

    /// Decisions copy uses the same live-or-silent facts as the status sentence.
    /// A missing call recorder is not described as a call file.
    fn recording_now_line(&self) -> String {
        let take = self.take_index.max(1);
        let mic_file = AudioTrack::Mic.segment_name(take);
        let call_file = AudioTrack::Call.segment_name(take);
        let mic_on = self.mic_recorder.is_some();

        if self.mic_muted && self.call_is_live() {
            return "Mic file is silence. Call file is still recording.".to_string();
        }
        if self.mic_muted && self.call_is_silent() {
            return "Mic file is silence. Call is silent.".to_string();
        }
        if self.mic_muted {
            return "Mic file is silence.".to_string();
        }
        if self.call_is_silent() && mic_on {
            return "Call is silent. Mic is still recording.".to_string();
        }
        if self.call_is_silent() {
            return "Call is silent.".to_string();
        }
        match (mic_on, self.system_recorder.is_some()) {
            (true, true) => format!("Writing audio/{mic_file} and audio/{call_file}."),
            (true, false) => format!("Writing audio/{mic_file}."),
            (false, true) => format!("Writing audio/{call_file}."),
            (false, false) => "No capture file is recording.".to_string(),
        }
    }

    fn call_is_live(&self) -> bool {
        self.system_recorder.is_some() && self.call_level_db.is_some_and(level_is_audible)
    }

    fn call_is_silent(&self) -> bool {
        self.system_recorder.is_some() && !self.call_level_db.is_some_and(level_is_audible)
    }

    fn source_problem(&self) -> Option<&str> {
        let status = self.sources.status.as_str();
        let lower = status.to_ascii_lowercase();
        if lower.contains("unavailable") || lower.contains("denied") || lower.contains("error") {
            Some(status)
        } else {
            None
        }
    }

    fn footer_keys(&self) -> String {
        match self.state {
            CaptureState::Ready => " Enter  start     c  consent     q  quit".to_string(),
            CaptureState::Recording if self.mic_muted => {
                " Space  unmute     Enter  end     q  quit".to_string()
            }
            CaptureState::Recording => {
                " Enter  end     Space  mute     n  note     q  quit".to_string()
            }
            CaptureState::Ended => " Enter  continue     s  append/new     q  quit".to_string(),
        }
    }

    fn footer_line(&self) -> Line<'static> {
        footer_key_line(&self.footer_keys())
    }

    fn transcription_color(&self) -> Color {
        if self.transcription_status.failed {
            Color::Red
        } else if self.transcription_status.percent >= 100 {
            Color::Green
        } else if !self.transcription_jobs.is_empty() {
            Color::Yellow
        } else {
            Color::Gray
        }
    }

    fn analysis_color(&self) -> Color {
        if self.analysis_status.failed {
            Color::Red
        } else if self.analysis_status.percent >= 100 {
            Color::Green
        } else if !self.analysis_jobs.is_empty() {
            Color::Yellow
        } else {
            Color::Gray
        }
    }

    fn agent_label(&self) -> String {
        self.agent.clone().unwrap_or_else(|| "none".to_string())
    }

    fn engine_status_parts(&self) -> (String, String) {
        engine_status_parts(
            self.engine,
            self.parakeet_model.as_deref(),
            self.model_path.as_deref(),
        )
    }

    fn editor_label(&self) -> String {
        self.editor
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty() && *value != "open")
            .unwrap_or("Finder")
            .to_string()
    }

    fn open_shortcuts_line(&self) -> Line<'static> {
        Line::from(vec![
            Span::styled("Open: ", Style::default().fg(Color::Gray)),
            Span::styled(" o ", Style::default().fg(Color::Black).bg(Color::Blue)),
            Span::raw(format!(" folder in {}  ", self.editor_label())),
            Span::styled(" O ", Style::default().fg(Color::Black).bg(Color::Blue)),
            Span::raw(" meeting.md"),
        ])
    }

    fn render_live_recall(&mut self, frame: &mut Frame, area: Rect) {
        self.live_pane_width = area.width;
        let session = self
            .session_path
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| "No session yet".to_string());
        let mut lines = vec![Line::from(vec![
            Span::styled("Session: ", Style::default().fg(Color::Gray)),
            Span::raw(session),
        ])];
        let listening = self.live_transcript_enabled
            && self.live_transcript_visible
            && matches!(self.state, CaptureState::Recording);
        if self.session_path.is_some() && !listening {
            lines.push(self.open_shortcuts_line());
        }
        if let Some(problem) = self.source_problem() {
            lines.push(Line::styled(
                problem.to_string(),
                Style::default().fg(Color::Yellow),
            ));
        }
        if listening {
            if let Some(draft) = &self.note_draft {
                lines.push(Line::from(vec![
                    Span::styled("Note: ", Style::default().fg(Color::Blue)),
                    Span::raw(draft.caption()),
                ]));
            }
            lines.push(Line::raw(""));
            let body = area.height.saturating_sub(5);
            lines.extend(self.live_transcript_lines(body));
            frame.render_widget(
                Paragraph::new(lines)
                    .block(
                        Block::default()
                            .title(" Live Recall ")
                            .borders(Borders::ALL),
                    )
                    .wrap(Wrap { trim: true }),
                area,
            );
            return;
        }
        if self.has_background_jobs() {
            lines.push(self.background_jobs_line());
        }
        if self.take_index > 1 {
            lines.push(Line::from(vec![
                Span::styled("Take: ", Style::default().fg(Color::Gray)),
                Span::raw(self.take_index.to_string()),
            ]));
        }
        if let Some(older) = self.older_transcription_take() {
            lines.push(Line::from(vec![Span::styled(
                format!("Take {older} transcript still running"),
                Style::default().fg(Color::Yellow),
            )]));
        }
        lines.push(Line::raw(""));

        if !self.transcription_jobs.is_empty()
            || self.transcription_status.percent > 0
            || self.transcription_status.failed
        {
            lines.push(Line::from(vec![
                Span::styled("Transcript: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!(
                        "{} ({}%)",
                        self.transcription_status.label, self.transcription_status.percent
                    ),
                    Style::default().fg(self.transcription_color()),
                ),
            ]));
            if let Some(path) = &self.transcription_status.transcript_path {
                lines.push(Line::from(vec![
                    Span::styled("Output: ", Style::default().fg(Color::Gray)),
                    Span::raw(path.display().to_string()),
                ]));
            }
            lines.push(Line::raw(""));
        }

        let (engine, model) = self.engine_status_parts();
        lines.push(Line::from(vec![
            Span::styled("Engine: ", Style::default().fg(Color::Gray)),
            Span::raw(engine),
            Span::styled("  model: ", Style::default().fg(Color::Gray)),
            Span::raw(model),
        ]));
        lines.push(Line::from(vec![
            Span::styled("Agent: ", Style::default().fg(Color::Gray)),
            Span::raw(self.agent_label()),
            Span::styled("  auto-analyze: ", Style::default().fg(Color::Gray)),
            Span::raw(if self.auto_analyze { "on" } else { "off" }),
            Span::styled("  preset: ", Style::default().fg(Color::Gray)),
            Span::raw(self.preset.clone()),
        ]));

        if !self.analysis_jobs.is_empty()
            || self.analysis_status.percent > 0
            || self.analysis_status.failed
        {
            lines.push(Line::from(vec![
                Span::styled("Analysis: ", Style::default().fg(Color::Gray)),
                Span::styled(
                    format!(
                        "{} ({}%)",
                        self.analysis_status.label, self.analysis_status.percent
                    ),
                    Style::default().fg(self.analysis_color()),
                ),
            ]));
            if let Some(path) = &self.analysis_status.result_path {
                lines.push(Line::from(vec![
                    Span::styled("Meeting: ", Style::default().fg(Color::Gray)),
                    Span::raw(path.display().to_string()),
                    Span::styled("  (O)", Style::default().fg(Color::DarkGray)),
                ]));
            }
            lines.push(Line::raw(""));
        }

        if let Some(draft) = &self.note_draft {
            let preview = draft.preview_runs(2);
            let last = preview.len().saturating_sub(1);
            for (index, runs) in preview.into_iter().enumerate() {
                let mut spans = if index == 0 {
                    vec![Span::styled(
                        "Note draft: ",
                        Style::default().fg(Color::Blue),
                    )]
                } else {
                    vec![Span::raw("            ")]
                };
                for run in runs {
                    if run.image {
                        spans.push(Span::styled(
                            run.text,
                            Style::default().fg(Color::Black).bg(Color::Magenta),
                        ));
                    } else {
                        spans.push(Span::raw(run.text));
                    }
                }
                if index == last {
                    spans.push(Span::styled("_", Style::default().fg(Color::Blue)));
                }
                lines.push(Line::from(spans));
            }
            lines.push(Line::raw(""));
        }

        if self.live_transcript_enabled && self.live_transcript_visible {
            lines.extend(self.live_transcript_lines(12));
        }

        for note in self.live_notes.iter().rev().take(6).rev() {
            lines.push(Line::from(vec![
                Span::styled("• ", Style::default().fg(Color::Cyan)),
                Span::raw(note),
            ]));
        }

        if !self.markers.is_empty() {
            lines.push(Line::raw(""));
            lines.push(Line::styled("Markers", Style::default().fg(Color::Yellow)));
            for marker in self.markers.iter().rev().take(3).rev() {
                lines.push(Line::from(vec![
                    Span::styled("◆ ", Style::default().fg(Color::Yellow)),
                    Span::raw(marker),
                ]));
            }
        }

        frame.render_widget(
            Paragraph::new(lines)
                .block(
                    Block::default()
                        .title(" Live Recall ")
                        .borders(Borders::ALL),
                )
                .wrap(Wrap { trim: true }),
            area,
        );
    }

    fn live_transcript_lines(&self, visible_rows: u16) -> Vec<Line<'static>> {
        let mut lines = vec![Line::from(vec![
            Span::styled(
                "Live transcript",
                Style::default()
                    .fg(Color::Magenta)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                "  PgUp/PgDn scroll  End follow",
                Style::default().fg(Color::DarkGray),
            ),
        ])];
        if self.live_transcript.is_empty() {
            let idle = if matches!(self.state, CaptureState::Recording) {
                "Waiting for speech…"
            } else {
                "No live text this take."
            };
            lines.push(Line::from(vec![
                Span::styled("  ", Style::default()),
                Span::styled(idle, Style::default().fg(Color::DarkGray)),
            ]));
            lines.push(Line::raw(""));
            return lines;
        }
        let rows = self.live_transcript.interleaved_lines();
        let max_body = visible_rows.saturating_sub(2).max(4) as usize;
        let text_width = self.live_pane_width.saturating_sub(12).max(8);
        let heights: Vec<usize> = rows
            .iter()
            .map(|row| wrapped_live_height(&row.text, text_width))
            .collect();
        let total_height: usize = heights.iter().copied().sum();
        let max_scroll = total_height.saturating_sub(max_body);
        let scroll = (self.live_scroll as usize).min(max_scroll);
        if scroll > 0 {
            lines.push(Line::from(vec![Span::styled(
                format!("  ↑ {} older line(s)", scroll),
                Style::default().fg(Color::DarkGray),
            )]));
        }
        let mut skip = scroll;
        let mut taken = 0;
        let mut visible = Vec::new();
        for (row, height) in rows.iter().zip(heights.iter()).rev() {
            if skip >= *height {
                skip -= *height;
                continue;
            }
            visible.push(row);
            taken += *height;
            if taken >= max_body {
                break;
            }
        }
        visible.reverse();
        for row in visible {
            let (label, color) = match row.source {
                LiveLineSource::Mic => ("Mic ", Color::Cyan),
                LiveLineSource::Call => ("Call", Color::Magenta),
            };
            let mut spans = vec![Span::styled(
                format!("  {label}  "),
                Style::default().fg(color),
            )];
            if row.volatile {
                spans.push(Span::styled(
                    row.text.clone(),
                    Style::default()
                        .fg(Color::Gray)
                        .add_modifier(Modifier::ITALIC),
                ));
            } else {
                spans.push(Span::raw(row.text.clone()));
            }
            lines.push(Line::from(spans));
        }
        lines.push(Line::raw(""));
        lines
    }

    fn older_transcription_take(&self) -> Option<u32> {
        self.transcription_jobs
            .iter()
            .map(|job| job.generation)
            .filter(|generation| *generation < self.take_index)
            .min()
    }

    fn background_jobs_line(&self) -> Line<'static> {
        let transcript_count = self.transcription_jobs.len();
        let analysis_count = self.analysis_jobs.len();
        let label = match (transcript_count, analysis_count) {
            (0, 0) => "idle".to_string(),
            (transcripts, 0) => format!("{transcripts} transcript job(s)"),
            (0, analyses) => format!("{analyses} analysis job(s)"),
            (transcripts, analyses) => {
                format!("{transcripts} transcript job(s), {analyses} analysis job(s)")
            }
        };
        Line::from(vec![
            Span::styled("Processing: ", Style::default().fg(Color::Gray)),
            Span::styled(label, Style::default().fg(Color::Yellow)),
        ])
    }

    /// The analysis result for the panels, once it is done and still current.
    fn analysis_overview(&self) -> Option<&AnalysisOverview> {
        let status = &self.analysis_status;
        if matches!(self.state, CaptureState::Ended) && !status.failed && status.percent >= 100 {
            status.overview.as_ref()
        } else {
            None
        }
    }

    fn render_decisions(&self, frame: &mut Frame, area: Rect) {
        if let Some(overview) = self.analysis_overview() {
            let inner_width = area.width.saturating_sub(2) as usize;
            let lines = analysis_summary_lines(&self.title, overview, inner_width);
            frame.render_widget(
                Paragraph::new(lines.join("\n"))
                    .wrap(Wrap { trim: true })
                    .block(Block::default().title(" TL;DR ").borders(Borders::ALL)),
                area,
            );
            return;
        }
        let items = match self.state {
            CaptureState::Ready => vec![
                "No session yet".to_string(),
                "Press c after consent".to_string(),
                "Press Enter to start".to_string(),
            ],
            CaptureState::Recording => vec![
                format!(
                    "Microphone recording targets audio/{}",
                    AudioTrack::Mic.segment_name(self.take_index.max(1))
                ),
                format!(
                    "System audio targets audio/{}",
                    AudioTrack::Call.segment_name(self.take_index.max(1))
                ),
                if self.mic_muted {
                    "MIC MUTED for Recall. Space unmutes. Enter ends.".to_string()
                } else {
                    "Enter ends and starts transcription. Space mutes Recall mic.".to_string()
                },
                format!("Analysis agent: {}", self.agent_label()),
            ],
            CaptureState::Ended => vec![
                if self.resumed {
                    "Resumed previous session".to_string()
                } else {
                    "Audio finalized".to_string()
                },
                if self.append_next {
                    "Enter records another take in this session".to_string()
                } else {
                    "Enter starts a new session folder".to_string()
                },
                "s toggles append vs new. q leaves.".to_string(),
                self.transcription_status.label.clone(),
                self.analysis_status.label.clone(),
            ],
        };

        frame.render_widget(
            List::new(items.into_iter().map(ListItem::new).collect::<Vec<_>>())
                .block(Block::default().title(" Decisions ").borders(Borders::ALL)),
            area,
        );
    }

    fn render_actions(&self, frame: &mut Frame, area: Rect) {
        if let Some(overview) = self.analysis_overview() {
            frame.render_widget(
                List::new(
                    analysis_action_lines(overview)
                        .into_iter()
                        .map(ListItem::new)
                        .collect::<Vec<_>>(),
                )
                .block(
                    Block::default()
                        .title(" Action Items ")
                        .borders(Borders::ALL),
                ),
                area,
            );
            return;
        }
        let mut items = vec![
            "Review Clean Conversation for remaining mic bleed".to_string(),
            "Use typed notes for important context during calls".to_string(),
            "Review meeting.md before relying on generated notes".to_string(),
        ];
        if let Some(path) = &self.transcription_status.transcript_path {
            items.insert(0, format!("Transcript: {}", path.display()));
        }
        frame.render_widget(
            List::new(items.into_iter().map(ListItem::new).collect::<Vec<_>>()).block(
                Block::default()
                    .title(" Action Items ")
                    .borders(Borders::ALL),
            ),
            area,
        );
    }

    fn render_footer(&mut self, frame: &mut Frame, area: Rect) {
        if let Some(draft) = &self.note_draft {
            self.note_footer = area;
            let first = draft.first_visible_line(NOTE_PREVIEW_LINES);
            let (caret_line, caret_cells) = draft.caret_line_cells();
            let preview = draft.preview_runs(NOTE_PREVIEW_LINES);
            let mut text = Vec::new();
            for (index, runs) in preview.into_iter().enumerate() {
                let mut spans = Vec::new();
                if index == 0 {
                    spans.push(Span::styled(
                        NOTE_LABEL,
                        Style::default().fg(Color::Black).bg(Color::Blue),
                    ));
                    spans.push(Span::raw(NOTE_GAP));
                } else {
                    spans.push(Span::raw(NOTE_CONT));
                }
                for run in runs {
                    let selected = draft.selected_chars(&run);
                    let reversed = Style::default().add_modifier(Modifier::REVERSED);
                    if run.image {
                        let chip = Style::default().fg(Color::Black).bg(Color::Magenta);
                        spans.push(Span::raw(" "));
                        spans.push(Span::styled(
                            NoteDraft::chip_label(run.chip_index),
                            if selected.is_some() {
                                chip.add_modifier(Modifier::REVERSED)
                            } else {
                                chip
                            },
                        ));
                    } else if let Some(range) = selected {
                        let chars: Vec<char> = run.text.chars().collect();
                        let part =
                            |from: usize, to: usize| chars[from..to].iter().collect::<String>();
                        spans.push(Span::raw(part(0, range.start)));
                        spans.push(Span::styled(part(range.start, range.end), reversed));
                        spans.push(Span::raw(part(range.end, chars.len())));
                    } else {
                        spans.push(Span::raw(run.text));
                    }
                }
                text.push(Line::from(spans));
            }
            text.push(Line::from(vec![
                Span::styled(
                    " Enter ",
                    Style::default().fg(Color::Black).bg(Color::Green),
                ),
                Span::raw(" save  "),
                Span::styled(
                    " Ctrl+J ",
                    Style::default().fg(Color::Black).bg(Color::Cyan),
                ),
                Span::raw(" newline  "),
                Span::styled(" Esc ", Style::default().fg(Color::Black).bg(Color::Gray)),
                Span::raw(" cancel  "),
                Span::styled(
                    " Cmd+V ",
                    Style::default().fg(Color::Black).bg(Color::Magenta),
                ),
                Span::raw(" paste  click moves, drag selects"),
            ]));
            frame.render_widget(
                Paragraph::new(text).block(Block::default().borders(Borders::ALL)),
                area,
            );
            if caret_line >= first && caret_line < first + NOTE_PREVIEW_LINES {
                let row = (caret_line - first) as u16;
                let prefix = if row == 0 {
                    note_prefix_width()
                } else {
                    UnicodeWidthStr::width(NOTE_CONT) as u16
                };
                let x = area
                    .x
                    .saturating_add(1)
                    .saturating_add(prefix)
                    .saturating_add(caret_cells as u16);
                let y = area.y.saturating_add(1).saturating_add(row);
                let max_x = area.x.saturating_add(area.width.saturating_sub(2));
                frame.set_cursor_position(Position::new(x.min(max_x), y));
            }
            return;
        }

        frame.render_widget(
            Paragraph::new(self.footer_line()).block(Block::default().borders(Borders::ALL)),
            area,
        );
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ChatHandoffPlan {
    session_path: PathBuf,
    agent: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct DetachPlan {
    session_path: PathBuf,
    generation: u32,
    transcribe: bool,
    analyze: bool,
}

fn detach_plans_from_jobs(
    transcription_jobs: &[TranscriptionJob],
    analysis_jobs: &[AnalysisJob],
    auto_analyze: bool,
    has_agent: bool,
) -> Vec<DetachPlan> {
    let mut plans = Vec::new();
    for job in transcription_jobs {
        let index = detach_plan_index(&mut plans, &job.session_path, job.generation);
        plans[index].transcribe = true;
        if auto_analyze && has_agent {
            plans[index].analyze = true;
        }
    }
    for job in analysis_jobs {
        let index = detach_plan_index(&mut plans, &job.session_path, job.generation);
        plans[index].analyze = true;
    }
    plans
}

fn detach_plan_index(plans: &mut Vec<DetachPlan>, path: &Path, generation: u32) -> usize {
    if let Some(index) = plans.iter().position(|plan| plan.session_path == path) {
        plans[index].generation = plans[index].generation.max(generation);
        index
    } else {
        plans.push(DetachPlan {
            session_path: path.to_path_buf(),
            generation,
            transcribe: false,
            analyze: false,
        });
        plans.len() - 1
    }
}

fn spawn_detached_postprocess(exe: &Path, app: &App, plan: &DetachPlan) -> io::Result<PathBuf> {
    let work = internal_dir(&plan.session_path).join("work");
    fs::create_dir_all(&work)?;
    let log_path = work.join("postprocess.log");
    let script_path = work.join("postprocess.sh");
    fs::write(&script_path, postprocess_script(exe, app, plan, &log_path))?;

    let mut command = Command::new("/bin/sh");
    command
        .arg(&script_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    {
        command.process_group(0);
    }
    let _child = command.spawn()?;
    Ok(log_path)
}

fn postprocess_script(exe: &Path, app: &App, plan: &DetachPlan, log_path: &Path) -> String {
    let mut lines = vec![
        "#!/bin/sh".to_string(),
        "set -e".to_string(),
        format!(
            "exec >>{} 2>&1",
            posix_single_quote(&log_path.to_string_lossy())
        ),
        format!(
            "echo Recall postprocess started for {}",
            posix_single_quote(&plan.session_path.to_string_lossy())
        ),
    ];
    if plan.transcribe {
        lines.push(transcribe_command_line(
            exe,
            app,
            &plan.session_path,
            plan.generation,
        ));
    }
    if plan.analyze {
        if let Some(agent) = &app.agent {
            lines.push(format!(
                "{} analyze {} --agent {} --preset {} --generation {}",
                posix_single_quote(&exe.to_string_lossy()),
                posix_single_quote(&plan.session_path.to_string_lossy()),
                posix_single_quote(agent),
                posix_single_quote(&app.preset),
                plan.generation,
            ));
        }
    }
    lines.push("echo Recall postprocess finished".to_string());
    lines.join("\n") + "\n"
}

fn transcribe_command_line(exe: &Path, app: &App, session_path: &Path, generation: u32) -> String {
    let mut args = vec![
        posix_single_quote(&exe.to_string_lossy()),
        "transcribe".to_string(),
        posix_single_quote(&session_path.to_string_lossy()),
        "--engine".to_string(),
        app.engine.as_str().to_string(),
        "--chunk-seconds".to_string(),
        app.chunk_seconds.to_string(),
        "--generation".to_string(),
        generation.to_string(),
    ];
    push_quoted_path_flag(&mut args, "--ffmpeg", app.ffmpeg_bin.as_deref());
    push_quoted_path_flag(&mut args, "--whisper", app.whisper_bin.as_deref());
    push_quoted_path_flag(&mut args, "--model", app.model_path.as_deref());
    push_quoted_path_flag(&mut args, "--parakeet", app.parakeet_bin.as_deref());
    if let Some(model) = &app.parakeet_model {
        args.push("--parakeet-model".to_string());
        args.push(posix_single_quote(model));
    }
    push_quoted_path_flag(
        &mut args,
        "--parakeet-cache-dir",
        app.parakeet_cache_dir.as_deref(),
    );
    args.join(" ")
}

fn push_quoted_path_flag(args: &mut Vec<String>, flag: &str, path: Option<&Path>) {
    let Some(path) = path else {
        return;
    };
    args.push(flag.to_string());
    args.push(posix_single_quote(&path.to_string_lossy()));
}

fn posix_single_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

impl TranscriptionStatus {
    fn idle() -> Self {
        Self {
            label: "Transcript idle".to_string(),
            percent: 0,
            transcript_path: None,
            failed: false,
        }
    }

    fn queued() -> Self {
        Self {
            label: "Finalizing transcript…".to_string(),
            percent: 1,
            transcript_path: None,
            failed: false,
        }
    }
}

impl AnalysisStatus {
    fn idle() -> Self {
        Self {
            label: "Analysis idle".to_string(),
            percent: 0,
            result_path: None,
            failed: false,
            overview: None,
        }
    }

    fn running(agent: &str) -> Self {
        Self {
            label: format!("Analyzing with {agent}"),
            percent: 10,
            result_path: None,
            failed: false,
            overview: None,
        }
    }

    fn ready(meeting_path: PathBuf, overview: Option<AnalysisOverview>) -> Self {
        Self {
            label: "Meeting notes ready".to_string(),
            percent: 100,
            result_path: Some(meeting_path),
            failed: false,
            overview,
        }
    }
}

const TLDR_CHARS: usize = 400;
const ACTION_CHARS: usize = 120;

/// One line of text: runs of whitespace become one space, and a long text is
/// cut on a character boundary with an ellipsis.
fn one_line(text: &str, max_chars: usize) -> String {
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if flat.chars().count() <= max_chars {
        return flat;
    }
    let mut cut: String = flat.chars().take(max_chars).collect();
    cut.truncate(cut.trim_end().len());
    cut.push('…');
    cut
}

fn count_label(count: usize, noun: &str) -> String {
    let plural = if count == 1 { "" } else { "s" };
    format!("{count} {noun}{plural}")
}

/// Fit `text` into one terminal row of `width` columns. Wide glyphs count by
/// display width; an overlong string is cut with an ellipsis that still fits.
fn fit_one_row(text: &str, width: usize) -> String {
    let width = width.max(1);
    let flat = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if UnicodeWidthStr::width(flat.as_str()) <= width {
        return flat;
    }
    if width == 1 {
        return "…".to_string();
    }
    let budget = width - 1;
    let mut cut = String::new();
    let mut cols = 0;
    for ch in flat.chars() {
        let w = UnicodeWidthChar::width(ch).unwrap_or(0);
        if cols + w > budget {
            break;
        }
        cut.push(ch);
        cols += w;
    }
    while cut.ends_with(char::is_whitespace) {
        cut.pop();
    }
    cut.push('…');
    cut
}

/// The left panel once analysis is done: title, counts, then the TL;DR, so a
/// short panel cuts the TL;DR last. `width` is the inner panel column count;
/// the title is clipped to that width so it cannot wrap and steal the TL;DR row.
fn analysis_summary_lines(title: &str, overview: &AnalysisOverview, width: usize) -> Vec<String> {
    let mut lines = vec![
        fit_one_row(title, width),
        format!(
            "{}, {}, {}",
            count_label(overview.decisions, "decision"),
            count_label(overview.actions, "action"),
            count_label(overview.insights, "insight"),
        ),
    ];
    if let Some(tldr) = &overview.tldr {
        lines.push(format!("TL;DR: {}", one_line(tldr, TLDR_CHARS)));
    }
    lines
}

/// The right panel once analysis is done: the first action items and where
/// the rest are.
fn analysis_action_lines(overview: &AnalysisOverview) -> Vec<String> {
    let mut lines: Vec<String> = overview
        .first_actions
        .iter()
        .map(|task| format!("- {}", one_line(task, ACTION_CHARS)))
        .collect();
    if lines.is_empty() {
        lines.push("No action items identified".to_string());
    }
    let more = overview
        .actions
        .saturating_sub(overview.first_actions.len());
    lines.push(if more == 0 {
        "Full list in meeting.md".to_string()
    } else {
        format!("Full list in meeting.md (+{more} more)")
    });
    lines
}

struct LevelReadout {
    value: String,
    percent: u16,
    note: &'static str,
}

impl LevelReadout {
    fn idle(note: &'static str) -> Self {
        Self {
            value: "idle".to_string(),
            percent: 0,
            note,
        }
    }

    fn from_db(level_db: Option<f32>, stored_percent: u16) -> Self {
        match level_db {
            Some(level_db) if level_is_audible(level_db) => {
                let percent = display_percent(stored_percent);
                Self {
                    value: format_level_percent(percent),
                    percent,
                    note: "live",
                }
            }
            _ => Self {
                value: "silent".to_string(),
                percent: 0,
                note: "no level",
            },
        }
    }
}

/// Quiet mode keeps the existing word (`live`, `silent`, or `muted`) and
/// drops the moving percent and bar fill. Ready and Ended readouts are
/// already static, so they pass through.
fn steady_quiet_readout(readout: LevelReadout) -> LevelReadout {
    let word = if readout.note == "live" {
        "live"
    } else if readout.value == "silent" {
        "silent"
    } else if readout.value == "muted" {
        "muted"
    } else {
        return readout;
    };
    LevelReadout {
        value: word.to_string(),
        percent: 0,
        note: readout.note,
    }
}

fn level_is_audible(level_db: f32) -> bool {
    level_db.is_finite() && level_db > -60.0
}

/// Percent of the meter scale. 0% is the silence floor (-60 dBFS) and 100% is
/// clipping (0 dBFS). A negative dB number reads as a broken volume.
fn format_level_percent(percent: u16) -> String {
    let percent = percent.min(100);
    format!("{percent}%")
}

/// A live reading stays at least 1%. Rounding can land on 0 while the level
/// is still just above the silence floor.
fn display_percent(stored: u16) -> u16 {
    stored.clamp(1, 100)
}

/// Join wrapped agent errors into one status line. A raw newline has no
/// width, so leaving it in would glue `Not signed in.` to `Run:`.
fn flatten_status(text: &str) -> String {
    let mut parts = Vec::new();
    for part in text.split(['\n', '\r']) {
        let part = part.trim();
        if !part.is_empty() {
            parts.push(part);
        }
    }
    parts.join(" ")
}

fn pad_columns(text: &str, columns: usize) -> String {
    let fitted = if UnicodeWidthStr::width(text) > columns {
        fit_one_row(text, columns)
    } else {
        text.to_string()
    };
    let width = UnicodeWidthStr::width(fitted.as_str());
    if width >= columns {
        return fitted;
    }
    let mut out = fitted;
    out.push_str(&" ".repeat(columns - width));
    out
}

fn level_bar(percent: u16, columns: usize) -> String {
    if columns == 0 {
        return String::new();
    }
    let filled = ((columns * usize::from(percent)) + 50) / 100;
    let filled = filled.min(columns);
    format!("{}{}", "█".repeat(filled), "░".repeat(columns - filled))
}

fn level_bar_columns(term_width: u16, note: &str) -> usize {
    let preferred = if term_width == 80 { 32 } else { 64 };
    let inner = usize::from(term_width.saturating_sub(2));
    let fixed = 16 + 2 + UnicodeWidthStr::width(note);
    preferred.min(inner.saturating_sub(fixed))
}

/// How many rows `line` needs when wrapped to `width`. Matches the Status
/// paragraph (`Wrap { trim: false }`) so a failure toast is not cut off.
fn wrapped_paragraph_rows(line: Line<'static>, width: u16) -> u16 {
    let width = width.max(1);
    // One wrapped row holds at least one column, so the unwrapped width is
    // enough rows. Cap the probe so a huge toast cannot allocate without bound.
    let height = u16::try_from(line.width().clamp(1, 400)).unwrap_or(400);
    let backend = ratatui::backend::TestBackend::new(width, height);
    let mut terminal = ratatui::Terminal::new(backend).expect("status wrap");
    terminal
        .draw(|frame| {
            frame.render_widget(
                Paragraph::new(line).wrap(Wrap { trim: false }),
                frame.area(),
            );
        })
        .expect("status wrap");
    let buffer = terminal.backend().buffer();
    let mut rows = 0u16;
    for y in 0..height {
        let used = (0..width).any(|x| buffer[(x, y)].symbol() != " ");
        if used {
            rows = y + 1;
        }
    }
    rows.max(1)
}

fn footer_key_line(text: &str) -> Line<'static> {
    const KEYS: &[&str] = &["Enter", "Space", "c", "n", "q", "s"];
    let mut spans = Vec::new();
    let mut cursor = 0;
    while cursor < text.len() {
        let Some((key, at)) = next_footer_key(text, cursor, KEYS) else {
            spans.push(Span::raw(text[cursor..].to_string()));
            break;
        };
        let chip_start = if at > 0 && text.as_bytes()[at - 1] == b' ' {
            at - 1
        } else {
            at
        };
        if chip_start > cursor {
            spans.push(Span::raw(text[cursor..chip_start].to_string()));
        }
        let after = at + key.len();
        let chip_end = if text.as_bytes().get(after) == Some(&b' ') {
            after + 1
        } else {
            after
        };
        spans.push(Span::styled(
            text[chip_start..chip_end].to_string(),
            keycap_style(key),
        ));
        cursor = chip_end;
    }
    Line::from(spans)
}

fn next_footer_key<'a>(text: &str, from: usize, keys: &'a [&str]) -> Option<(&'a str, usize)> {
    let mut best: Option<(&str, usize)> = None;
    for key in keys {
        let mut search = from;
        while let Some(rel) = text[search..].find(key) {
            let at = search + rel;
            if footer_key_bounded(text, at, key) {
                if best.is_none_or(|(_, prev)| at < prev) {
                    best = Some((*key, at));
                }
                break;
            }
            let next = at + key.len();
            if next <= search || next > text.len() {
                break;
            }
            search = next;
        }
    }
    best
}

fn footer_key_bounded(text: &str, at: usize, key: &str) -> bool {
    let end = at + key.len();
    if end > text.len() || !text.is_char_boundary(at) || !text.is_char_boundary(end) {
        return false;
    }
    let before_ok = at == 0 || text.as_bytes()[at - 1] == b' ';
    let after_ok = end == text.len() || text.as_bytes().get(end) == Some(&b' ');
    before_ok && after_ok && text[at..end] == *key
}

fn keycap_style(key: &str) -> Style {
    let bg = match key {
        "Enter" => Color::Green,
        "Space" => Color::Yellow,
        "n" => Color::Blue,
        "q" => Color::Gray,
        _ => Color::Cyan,
    };
    Style::default().fg(Color::Black).bg(bg)
}

fn db_to_percent(level_db: f32) -> u16 {
    if !level_db.is_finite() {
        return 0;
    }
    let normalized = ((level_db + 60.0) / 60.0).clamp(0.0, 1.0);
    (normalized * 100.0).round().clamp(0.0, 100.0) as u16
}

fn paste_looks_binary(text: &str) -> bool {
    text.chars().any(|ch| ch == '\0')
        || text
            .chars()
            .filter(|ch| ch.is_control() && !matches!(ch, '\n' | '\r' | '\t'))
            .count()
            > 8
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RecordingAction {
    StartNew,
    Continue,
    End,
}

fn next_recording_action(
    state: CaptureState,
    has_session: bool,
    append_next: bool,
) -> RecordingAction {
    match state {
        CaptureState::Ready => RecordingAction::StartNew,
        CaptureState::Ended if has_session && append_next => RecordingAction::Continue,
        CaptureState::Ended => RecordingAction::StartNew,
        CaptureState::Recording => RecordingAction::End,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn test_app(current_session: PathBuf) -> App {
        App {
            state: CaptureState::Ended,
            consent_noted: true,
            tick: 0,
            started_at: None,
            ended_at: None,
            accumulated: Duration::ZERO,
            take_index: 1,
            completed_take: 1,
            session_path: Some(current_session),
            storage_dir: std::env::temp_dir(),
            toast: String::new(),
            markers: Vec::new(),
            live_notes: Vec::new(),
            sources: SourceSummary::fallback("test sources"),
            source_receiver: None,
            last_source_refresh_tick: 0,
            mic_recorder: None,
            system_recorder: None,
            default_title: "Quick Capture".to_string(),
            title: "Current Session".to_string(),
            mic_level_percent: 0,
            mic_level_db: None,
            mic_device_label: None,
            mic_device_id: None,
            mic_capture_warning: None,
            mic_muted: false,
            mic_restarts: 0,
            call_restarts: 0,
            call_level_percent: 0,
            call_level_db: None,
            quiet_mode: false,
            system_capture_failed: false,
            system_capture_warning: None,
            transcription_jobs: Vec::new(),
            transcription_status: TranscriptionStatus::idle(),
            analysis_jobs: Vec::new(),
            analysis_status: AnalysisStatus::idle(),
            agent: None,
            auto_analyze: false,
            preset: "general".to_string(),
            engine: TranscriptionEngine::default(),
            ffmpeg_bin: None,
            whisper_bin: None,
            model_path: None,
            parakeet_bin: None,
            parakeet_model: None,
            parakeet_cache_dir: None,
            require_parakeet: false,
            require_apple: false,
            chunk_seconds: TRANSCRIPTION_CHUNK_SECONDS,
            note_draft: None,
            note_footer: Rect::default(),
            editor: None,
            resumed: false,
            append_next: true,
            capture_lock: None,
            detached_logs: Vec::new(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
            keep_audio: true,
            quit_notice: None,
            live_transcript_enabled: true,
            live_transcript_visible: true,
            live_transcript: LiveTranscriptState::default(),
            live_scroll: 0,
            live_pane_width: 80,
            pending_chat: None,
        }
    }

    #[test]
    fn live_recall_engine_label_uses_configured_engine_and_short_model() {
        let mut app = test_app(PathBuf::from("/tmp/recall-current-session"));
        app.engine = TranscriptionEngine::Parakeet;
        app.parakeet_model = None;
        let (engine, model) = app.engine_status_parts();
        assert_eq!(engine, "parakeet");
        assert_eq!(model, "parakeet-tdt-0.6b-v3");

        app.engine = TranscriptionEngine::Whisper;
        app.model_path = Some(PathBuf::from(
            "/Users/me/Models/whisper.cpp/ggml-large-v3-turbo.bin",
        ));
        let (engine, model) = app.engine_status_parts();
        assert_eq!(engine, "whisper");
        assert_eq!(model, "ggml-large-v3-turbo.bin");

        app.engine = TranscriptionEngine::Apple;
        let (engine, model) = app.engine_status_parts();
        assert_eq!(engine, "apple");
        assert_eq!(model, "SpeechAnalyzer");
    }

    #[test]
    fn live_transcript_grows_in_place_then_appends_a_new_utterance() {
        let mut source = LiveSourceTranscript::default();
        source.apply("Please schedule".into(), true, 1);
        source.apply("Please schedule the review".into(), true, 2);
        assert!(source.stable.is_empty());
        assert_eq!(source.volatile, "Please schedule the review");

        source.apply("Please schedule the review for Thursday.".into(), false, 3);
        assert_eq!(
            source.stable,
            vec!["Please schedule the review for Thursday.".to_string()]
        );
        assert!(source.volatile.is_empty());

        source.apply("Do not delete".into(), true, 4);
        assert_eq!(source.stable.len(), 1);
        assert_eq!(source.volatile, "Do not delete");
        source.apply("Do not delete the backup.".into(), false, 5);
        assert_eq!(source.stable.len(), 2);
        assert_eq!(source.stable[1], "Do not delete the backup.");
    }

    #[test]
    fn t_toggles_live_transcript_visibility() {
        let mut app = test_app(PathBuf::from("/tmp/recall-live-toggle"));
        app.state = CaptureState::Recording;
        assert!(app.live_transcript_visible);
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE))
            .unwrap();
        assert!(!app.live_transcript_visible);
        assert!(app.toast.contains("hidden"));
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.live_transcript_visible);
        assert_eq!(app.state, CaptureState::Recording);
    }

    #[test]
    fn note_draft_t_types_the_letter_instead_of_toggling_live() {
        let mut app = test_app(PathBuf::from("/tmp/recall-live-note-t"));
        app.state = CaptureState::Recording;
        app.start_manual_note();
        type_note(&mut app, "t");
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "t");
        assert!(app.live_transcript_visible);
        assert_eq!(app.state, CaptureState::Recording);
    }

    #[test]
    fn note_draft_k_types_the_letter_instead_of_toggling_keep_audio() {
        let mut app = test_app(PathBuf::from("/tmp/recall-keep-audio-note-k"));
        app.state = CaptureState::Recording;
        app.keep_audio = true;
        app.start_manual_note();
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "k");
        assert!(app.keep_audio);
        assert_eq!(app.state, CaptureState::Recording);
    }

    #[test]
    fn live_transcript_interleaves_and_hides_speaker_bleed() {
        let mut live = LiveTranscriptState::default();
        live.apply_call("It says ready to launch.".into(), false);
        live.apply_mic("It says ready to launch.".into(), false);
        live.apply_mic("Okay. It says ready to launch.".into(), false);
        live.apply_mic("Let's go.".into(), false);
        live.apply_call("Nick T in the house!".into(), false);
        live.apply_mic("Nick, numerous.".into(), false);
        let rows = live.interleaved_lines();
        let texts: Vec<_> = rows
            .iter()
            .map(|row| (row.source, row.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                (LiveLineSource::Call, "It says ready to launch."),
                (LiveLineSource::Mic, "Okay."),
                (LiveLineSource::Mic, "Let's go."),
                (LiveLineSource::Call, "Nick T in the house!"),
            ]
        );
    }

    #[test]
    fn page_up_scrolls_live_transcript_history() {
        let mut app = test_app(PathBuf::from("/tmp/recall-live-scroll"));
        app.state = CaptureState::Recording;
        for i in 0..20 {
            app.live_transcript.apply_call(
                format!("Projection for year {i} shows growth of {i} percent."),
                false,
            );
        }
        assert_eq!(app.live_scroll, 0);
        app.handle_key(KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE))
            .unwrap();
        assert!(app.live_scroll > 0);
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.live_scroll, 0);
    }

    #[test]
    fn live_transcript_hides_spaced_and_revised_bleed() {
        let mut live = LiveTranscriptState::default();
        live.apply_mic(
            "To learn more, visit LincolnElectric.com slash EV dash charging.".into(),
            false,
        );
        live.apply_call(
            "To learn more, visit Lincoln Electric.com slash EV dash charging.".into(),
            false,
        );
        live.apply_call(
            "Thank you to our sponsor, Iana, with over 100 EV charging locations now open to customers."
                .into(),
            false,
        );
        live.apply_call(
            "Thank you to our sponsor, Ayana, with over 100 EV charging locations now open to customers."
                .into(),
            false,
        );
        live.apply_mic(
            "Thank you to our sponsor, Ayana, with over 100 EV charging locations now open to customers."
                .into(),
            false,
        );
        let rows = live.interleaved_lines();
        let texts: Vec<_> = rows
            .iter()
            .map(|row| (row.source, row.text.as_str()))
            .collect();
        assert_eq!(
            texts,
            vec![
                (
                    LiveLineSource::Call,
                    "To learn more, visit Lincoln Electric.com slash EV dash charging."
                ),
                (
                    LiveLineSource::Call,
                    "Thank you to our sponsor, Ayana, with over 100 EV charging locations now open to customers."
                ),
            ]
        );
    }

    #[test]
    fn mute_does_not_clear_call_live_text() {
        let mut app = test_app(PathBuf::from("/tmp/recall-live-mute"));
        app.state = CaptureState::Recording;
        app.live_transcript
            .apply_call("Yes, I agree.".to_string(), false);
        app.mic_muted = true;
        assert_eq!(
            app.live_transcript.call.stable,
            vec!["Yes, I agree.".to_string()]
        );
        assert!(app.live_transcript.mic.is_empty());
    }

    #[test]
    fn stale_transcription_completion_does_not_replace_current_session_status() {
        let current_session = PathBuf::from("/tmp/recall-current-session");
        let previous_session = PathBuf::from("/tmp/recall-previous-session");
        let previous_transcript = previous_session.join("transcript.md");
        let (sender, receiver) = mpsc::channel();
        let mut app = test_app(current_session.clone());
        app.transcription_jobs.push(TranscriptionJob {
            session_path: previous_session.clone(),
            generation: 1,
            receiver,
        });

        sender
            .send(TranscriptionUiEvent::Complete {
                session_path: previous_session.clone(),
                generation: 1,
                transcript_path: previous_transcript,
                published: true,
                notes: Vec::new(),
            })
            .unwrap();

        app.process_transcription_events();

        assert_eq!(app.session_path.as_ref(), Some(&current_session));
        assert_eq!(app.transcription_status.label, "Transcript idle");
        assert_eq!(app.transcription_status.percent, 0);
        assert!(app.transcription_status.transcript_path.is_none());
        assert!(app.transcription_jobs.is_empty());
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("Transcript ready for recall-previous-session.")));
    }

    #[test]
    fn stale_analysis_completion_does_not_replace_current_session_path_or_title() {
        let current_session = PathBuf::from("/tmp/recall-current-session");
        let previous_session = PathBuf::from("/tmp/recall-previous-session");
        let renamed_previous = PathBuf::from("/tmp/recall-renamed-previous-session");
        let (sender, receiver) = mpsc::channel();
        let mut app = test_app(current_session.clone());
        app.transcription_status.transcript_path = Some(current_session.join("transcript.md"));
        app.analysis_jobs.push(AnalysisJob {
            session_path: previous_session.clone(),
            generation: 1,
            receiver,
        });

        sender
            .send(AnalysisUiEvent::Complete {
                original_session_path: previous_session,
                meeting_path: renamed_previous.join("meeting.md"),
                session_path: renamed_previous,
                generation: 1,
                generated_title: Some("Previous Generated Title".to_string()),
                overview: None,
                published: true,
            })
            .unwrap();

        app.process_analysis_events();

        assert_eq!(app.session_path.as_ref(), Some(&current_session));
        assert_eq!(
            app.transcription_status.transcript_path.as_ref(),
            Some(&current_session.join("transcript.md"))
        );
        assert_eq!(app.title, "Current Session");
        assert_eq!(app.analysis_status.label, "Analysis idle");
        assert!(app.analysis_jobs.is_empty());
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("Analysis ready for recall-renamed-previous-session.")));
    }

    #[test]
    fn continue_ignores_previous_take_analysis_while_recording() {
        let current_session = PathBuf::from("/tmp/recall-ai-gauge");
        let mut app = test_app(current_session.clone());
        app.take_index = 2;
        app.completed_take = 1;
        app.state = CaptureState::Recording;
        assert!(!app.should_apply_generation(&current_session, 1));
        app.state = CaptureState::Ended;
        app.take_index = 1;
        app.completed_take = 1;
        assert!(app.should_apply_generation(&current_session, 1));
    }

    #[test]
    fn ended_session_continues_instead_of_starting_a_new_folder() {
        assert_eq!(
            next_recording_action(CaptureState::Ended, true, true),
            RecordingAction::Continue
        );
        assert_eq!(
            next_recording_action(CaptureState::Ready, false, true),
            RecordingAction::StartNew
        );
        assert_eq!(
            next_recording_action(CaptureState::Recording, true, true),
            RecordingAction::End
        );
    }

    #[test]
    fn quit_then_new_start_creates_a_new_session_action() {
        assert_eq!(
            next_recording_action(CaptureState::Ready, false, true),
            RecordingAction::StartNew
        );
        assert_eq!(
            next_recording_action(CaptureState::Ended, false, true),
            RecordingAction::StartNew
        );
    }

    #[test]
    fn ended_session_starts_a_new_folder_when_append_is_off() {
        assert_eq!(
            next_recording_action(CaptureState::Ended, true, false),
            RecordingAction::StartNew
        );
        let mut app = test_app(PathBuf::from("/tmp/recall-append-toggle"));
        app.state = CaptureState::Ended;
        app.replace_next_action_notes();
        app.toggle_append_next();
        assert!(!app.append_next);
        assert!(app.toast.contains("new session"));
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("starts a new session folder")));
        app.toggle_append_next();
        assert!(app.append_next);
        assert!(app.toast.contains("append"));
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("continues this session")));
    }

    #[test]
    fn k_toggles_keep_audio_for_this_session_without_rewriting_config() {
        let config_dir = unique_storage("keep-audio-config");
        let config_path = config_dir.join("config.toml");
        fs::create_dir_all(&config_dir).unwrap();
        fs::write(&config_path, "keep_audio = true\n").unwrap();
        let before = fs::read_to_string(&config_path).unwrap();

        let mut app = test_app(PathBuf::from("/tmp/recall-keep-audio-toggle"));
        app.keep_audio = true;
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE))
            .unwrap();
        assert!(!app.keep_audio);
        assert_eq!(
            app.toast,
            "This session will discard audio after transcript (files still record during the take)."
        );

        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE))
            .unwrap();
        assert!(app.keep_audio);
        assert_eq!(app.toast, "This session will keep audio after transcript.");
        assert_eq!(fs::read_to_string(&config_path).unwrap(), before);

        let _ = fs::remove_dir_all(config_dir);
    }

    #[test]
    fn late_take_one_transcript_does_not_overwrite_take_two() {
        let current_session = PathBuf::from("/tmp/recall-continued-session");
        let (sender, receiver) = mpsc::channel();
        let mut app = test_app(current_session.clone());
        app.take_index = 2;
        app.completed_take = 2;
        app.transcription_status = TranscriptionStatus::queued();
        app.auto_analyze = true;
        app.agent = Some("grok".to_string());
        app.transcription_jobs.push(TranscriptionJob {
            session_path: current_session.clone(),
            generation: 1,
            receiver,
        });

        sender
            .send(TranscriptionUiEvent::Complete {
                session_path: current_session.clone(),
                generation: 1,
                transcript_path: current_session.join("stale-transcript.md"),
                published: true,
                notes: Vec::new(),
            })
            .unwrap();

        app.process_transcription_events();

        assert_eq!(app.transcription_status.label, "Finalizing transcript…");
        assert!(app.transcription_status.transcript_path.is_none());
        assert!(app.analysis_jobs.is_empty());
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("Ignored stale take 1 transcript")));
    }

    #[test]
    fn continue_is_allowed_while_take_one_jobs_are_running() {
        let current_session = PathBuf::from("/tmp/recall-continue-while-running");
        let (_sender, receiver) = mpsc::channel();
        let mut app = test_app(current_session.clone());
        app.state = CaptureState::Ended;
        app.take_index = 1;
        app.completed_take = 1;
        app.transcription_jobs.push(TranscriptionJob {
            session_path: current_session,
            generation: 1,
            receiver,
        });

        assert_eq!(
            next_recording_action(app.state, app.session_path.is_some(), app.append_next),
            RecordingAction::Continue
        );
        assert!(app.has_background_jobs());
        assert_eq!(app.older_transcription_take(), None);
        app.take_index = 2;
        assert_eq!(app.older_transcription_take(), Some(1));
    }

    #[test]
    fn late_take_one_analysis_does_not_replace_take_two_title() {
        let current_session = PathBuf::from("/tmp/recall-continued-analysis");
        let (sender, receiver) = mpsc::channel();
        let mut app = test_app(current_session.clone());
        app.take_index = 2;
        app.completed_take = 2;
        app.title = "Current Session".to_string();
        app.analysis_jobs.push(AnalysisJob {
            session_path: current_session.clone(),
            generation: 1,
            receiver,
        });

        sender
            .send(AnalysisUiEvent::Complete {
                original_session_path: current_session.clone(),
                session_path: current_session,
                generation: 1,
                meeting_path: PathBuf::from("/tmp/stale-meeting.md"),
                generated_title: Some("Stale Title".to_string()),
                overview: None,
                published: true,
            })
            .unwrap();

        app.process_analysis_events();

        assert_eq!(app.title, "Current Session");
        assert_eq!(app.analysis_status.label, "Analysis idle");
        assert!(app.analysis_jobs.is_empty());
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("Ignored stale take 1 analysis")));
    }

    #[test]
    fn resume_opens_ended_session_and_enter_continues_the_same_folder() {
        let storage = std::env::temp_dir().join(format!(
            "recall-tui-resume-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let session = start_session(&StartOptions {
            title: "Design Sync".to_string(),
            consent: ConsentMode::Noted,
            storage_dir: storage.clone(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
        })
        .unwrap();
        let audio = session.path.join("audio");
        fs::create_dir_all(&audio).unwrap();
        fs::write(audio.join("mic-001.m4a"), b"mic").unwrap();
        fs::write(audio.join("call-001.m4a"), b"call").unwrap();
        write_capture_progress(
            &session.path,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 724_000,
                transcribed_take: 0,
            },
        )
        .unwrap();

        let prepared = prepare_resume(&storage, &ResumeTarget::Latest, false).unwrap();
        assert_eq!(prepared.path, session.path);
        assert_eq!(prepared.title, "Design Sync");
        assert!(prepared.consent_noted);

        let mut app = test_app(session.path.clone());
        app.apply_resume(prepared);
        assert_eq!(app.state, CaptureState::Ended);
        assert_eq!(app.session_path.as_ref(), Some(&session.path));
        assert_eq!(app.accumulated, Duration::from_millis(724_000));
        assert!(app.ended_at.is_none());
        assert_eq!(
            next_recording_action(app.state, app.session_path.is_some(), app.append_next),
            RecordingAction::Continue
        );
        assert!(app.toast.contains("Resumed"));
        assert!(app.toast.contains("take 2"));
        assert!(app.toast.contains("12:04"));
        assert!(app.toast.contains("break not added"));
        assert!(!app.toast.contains("transcript-only"));

        let continued = prepare_continued_take(&session.path).unwrap();
        assert_eq!(continued.take_index, 2);
        assert_eq!(
            fs::read_dir(&storage)
                .unwrap()
                .filter_map(Result::ok)
                .filter(|entry| entry.path().is_dir())
                .count(),
            1
        );

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn resume_with_discarded_audio_allows_a_new_take_and_toasts_transcript_only() {
        let storage = std::env::temp_dir().join(format!(
            "recall-tui-resume-discarded-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let session = start_session(&StartOptions {
            title: "Mute Check".to_string(),
            consent: ConsentMode::Noted,
            storage_dir: storage.clone(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
        })
        .unwrap();
        fs::write(
            session.path.join("transcript.md"),
            "# Transcript\n\nGenerated by local Whisper transcription.\n",
        )
        .unwrap();
        write_capture_progress(
            &session.path,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 12_000,
                transcribed_take: 0,
            },
        )
        .unwrap();
        let _ = fs::remove_file(session.path.join("audio/mic-001.m4a"));
        let _ = fs::remove_file(session.path.join("audio/call-001.m4a"));

        let prepared = prepare_resume(&storage, &ResumeTarget::Latest, false).unwrap();
        let mut app = test_app(session.path.clone());
        app.apply_resume(prepared);
        assert!(app.toast.contains("transcript-only"));
        assert_eq!(
            next_recording_action(app.state, app.session_path.is_some(), app.append_next),
            RecordingAction::Continue
        );
        let continued = prepare_continued_take(&session.path).unwrap();
        assert_eq!(continued.take_index, 2);

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn quit_from_ended_session_discards_audio_when_keep_audio_is_false() {
        let storage = std::env::temp_dir().join(format!(
            "recall-tui-quit-discard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let session = start_session(&StartOptions {
            title: "Quit Discard".to_string(),
            consent: ConsentMode::Noted,
            storage_dir: storage.clone(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
        })
        .unwrap();
        fs::write(session.path.join("audio/mic-001.m4a"), b"mic").unwrap();
        fs::write(
            session.path.join("transcript.md"),
            "# Transcript\n\nGenerated by local Whisper transcription.\n",
        )
        .unwrap();
        crate::history::record_as_transcribed(&session.path, 1);
        let mut app = test_app(session.path.clone());
        app.keep_audio = false;
        app.state = CaptureState::Ended;
        assert!(app.request_quit().unwrap());
        assert_eq!(
            app.quit_notice.as_deref(),
            Some("Audio discarded after transcript.")
        );
        assert!(!session.path.join("audio/mic-001.m4a").exists());
        assert!(session.path.join("audio").is_dir());
        assert!(session.path.join("transcript.md").exists());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn quit_discard_honors_keep_audio_toggled_with_k() {
        let storage = std::env::temp_dir().join(format!(
            "recall-tui-quit-k-discard-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let session = start_session(&StartOptions {
            title: "Quit K Discard".to_string(),
            consent: ConsentMode::Noted,
            storage_dir: storage.clone(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
        })
        .unwrap();
        fs::write(session.path.join("audio/mic-001.m4a"), b"mic").unwrap();
        fs::write(
            session.path.join("transcript.md"),
            "# Transcript\n\nGenerated by local Whisper transcription.\n",
        )
        .unwrap();
        crate::history::record_as_transcribed(&session.path, 1);
        let mut app = test_app(session.path.clone());
        app.keep_audio = true;
        app.state = CaptureState::Ended;
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE))
            .unwrap();
        assert!(!app.keep_audio);
        assert!(app.request_quit().unwrap());
        assert_eq!(
            app.quit_notice.as_deref(),
            Some("Audio discarded after transcript.")
        );
        assert!(!session.path.join("audio/mic-001.m4a").exists());
        assert!(session.path.join("audio").is_dir());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn resume_refuses_an_in_progress_take() {
        let storage = std::env::temp_dir().join(format!(
            "recall-tui-resume-busy-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let session = start_session(&StartOptions {
            title: "Busy".to_string(),
            consent: ConsentMode::Noted,
            storage_dir: storage.clone(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
        })
        .unwrap();
        write_capture_progress(
            &session.path,
            CaptureProgress {
                take_count: 1,
                completed_take: 0,
                elapsed_ms: 1_000,
                transcribed_take: 0,
            },
        )
        .unwrap();

        let error =
            prepare_resume(&storage, &ResumeTarget::Named(session.id.clone()), false).unwrap_err();
        assert!(error.to_string().contains("unfinished take"));

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn resumed_ended_session_allows_notes_and_does_not_add_overnight_gap() {
        let mut app = test_app(PathBuf::from("/tmp/recall-resume-notes"));
        app.apply_resume(PreparedResume {
            path: PathBuf::from("/tmp/recall-resume-notes"),
            found_in: None,
            title: "Grill supper".to_string(),
            consent_noted: true,
            progress: CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 60_000,
                transcribed_take: 0,
            },
        });
        assert_eq!(app.elapsed_label(), "01:00");
        app.start_manual_note();
        assert!(app.note_draft.is_some());
        assert!(app.ended_at.is_none());
    }

    #[test]
    fn posix_single_quote_escapes_embedded_quotes() {
        assert_eq!(posix_single_quote("plain"), "'plain'");
        assert_eq!(posix_single_quote("it's"), "'it'\\''s'");
    }

    #[test]
    fn detached_transcribe_command_passes_generation() {
        let app = test_app(PathBuf::from("/tmp/recall-command-line"));
        let line =
            transcribe_command_line(Path::new("/tmp/recall"), &app, Path::new("/tmp/session"), 2);
        assert!(line.contains(" transcribe "));
        assert!(line.contains("--generation 2"));
        assert!(line.contains("'/tmp/session'"));
    }

    #[test]
    fn quit_detach_plan_reruns_transcribe_and_follow_on_analysis() {
        let session = PathBuf::from("/tmp/recall-detach-session");
        let (_sender, receiver) = mpsc::channel();
        let jobs = [TranscriptionJob {
            session_path: session.clone(),
            generation: 1,
            receiver,
        }];
        let plans = detach_plans_from_jobs(&jobs, &[], true, true);
        assert_eq!(
            plans,
            vec![DetachPlan {
                session_path: session,
                generation: 1,
                transcribe: true,
                analyze: true,
            }]
        );
    }

    #[test]
    fn quit_detach_plan_reruns_analysis_only_when_transcript_already_finished() {
        let session = PathBuf::from("/tmp/recall-detach-analysis");
        let (_sender, receiver) = mpsc::channel();
        let jobs = [AnalysisJob {
            session_path: session.clone(),
            generation: 1,
            receiver,
        }];
        let plans = detach_plans_from_jobs(&[], &jobs, true, true);
        assert_eq!(
            plans,
            vec![DetachPlan {
                session_path: session,
                generation: 1,
                transcribe: false,
                analyze: true,
            }]
        );
    }

    #[test]
    fn quit_detach_plan_keeps_the_newest_take_generation() {
        let session = PathBuf::from("/tmp/recall-detach-generations");
        let (_sender_one, receiver_one) = mpsc::channel();
        let (_sender_two, receiver_two) = mpsc::channel();
        let transcription = [TranscriptionJob {
            session_path: session.clone(),
            generation: 1,
            receiver: receiver_one,
        }];
        let analysis = [AnalysisJob {
            session_path: session.clone(),
            generation: 2,
            receiver: receiver_two,
        }];
        let plans = detach_plans_from_jobs(&transcription, &analysis, true, true);
        assert_eq!(
            plans,
            vec![DetachPlan {
                session_path: session,
                generation: 2,
                transcribe: true,
                analyze: true,
            }]
        );
    }

    fn unique_storage(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "recall-tui-note-image-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ))
    }

    fn tiny_png() -> Vec<u8> {
        vec![
            0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
        ]
    }

    fn type_note(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_note_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    fn note_session(label: &str) -> (PathBuf, PathBuf) {
        let storage = unique_storage(label);
        let session = start_session(&StartOptions {
            title: "Note Images".to_string(),
            consent: ConsentMode::Noted,
            storage_dir: storage.clone(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
        })
        .unwrap();
        (storage, session.path)
    }

    #[test]
    fn opening_a_note_does_not_paste_or_create_images() {
        let (storage, session_path) = note_session("open-empty");
        let mut app = test_app(session_path.clone());
        app.start_manual_note();
        assert_eq!(app.note_draft, Some(NoteDraft::default()));
        assert!(app.note_draft.as_ref().unwrap().caption().is_empty());
        assert!(app.note_draft.as_ref().unwrap().images().is_empty());
        assert!(!session_path.join("images").exists());
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn text_only_note_writes_one_bullet_without_images_dir() {
        let (storage, session_path) = note_session("text-only");
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        type_note(&mut app, "whiteboard");
        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(notes.contains("- `12:04` whiteboard"));
        assert!(!notes.contains("[image]"));
        assert!(!session_path.join("images").exists());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn image_paste_with_caption_writes_file_and_markdown_link() {
        let (storage, session_path) = note_session("captioned");
        let source = storage.join("board.png");
        fs::write(&source, tiny_png()).unwrap();
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        type_note(&mut app, "whiteboard");
        app.handle_note_paste(&source.to_string_lossy());
        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        let meeting = fs::read_to_string(session_path.join("meeting.md")).unwrap();
        assert!(session_path.join("images/12-04-note.png").is_file());
        assert!(notes.contains("- `12:04` whiteboard · [image](images/12-04-note.png)"));
        assert!(meeting.contains("[image](images/12-04-note.png)"));
        assert!(app.note_draft.is_none());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn esc_after_image_paste_removes_unused_files() {
        let (storage, session_path) = note_session("esc-discard");
        let source = storage.join("board.png");
        fs::write(&source, tiny_png()).unwrap();
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        app.handle_note_paste(&source.to_string_lossy());
        assert!(session_path.join("images/12-04-note.png").is_file());
        app.handle_note_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        assert!(app.note_draft.is_none());
        assert!(!session_path.join("images").exists());
        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(!notes.contains("[image]"));

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn image_paste_without_caption_still_saves() {
        let (storage, session_path) = note_session("no-caption");
        let source = storage.join("board.png");
        fs::write(&source, tiny_png()).unwrap();
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        app.handle_note_paste(&source.to_string_lossy());
        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(session_path.join("images/12-04-note.png").is_file());
        assert!(notes.contains("- `12:04` [image](images/12-04-note.png)"));

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn non_image_paste_does_not_create_images_dir() {
        let (storage, session_path) = note_session("non-image");
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        app.handle_note_paste("just some copied text");
        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(notes.contains("- `12:04` just some copied text"));
        assert!(!session_path.join("images").exists());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn multiline_paste_does_not_save_until_enter() {
        let (storage, session_path) = note_session("multiline-paste");
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        app.handle_note_paste("first line\nsecond line");
        assert!(app.note_draft.is_some());
        assert_eq!(
            app.note_draft.as_ref().unwrap().caption(),
            "first line\nsecond line"
        );
        let notes_before = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(!notes_before.contains("first line"));

        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        let meeting = fs::read_to_string(session_path.join("meeting.md")).unwrap();
        assert!(notes.contains("- `12:04` first line\n  second line"));
        assert!(meeting.contains("first line"));
        assert!(meeting.contains("second line"));
        assert!(app.note_draft.is_none());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn shift_nine_inserts_an_open_paren_not_a_digit() {
        let (storage, session_path) = note_session("shift-nine");
        let mut app = test_app(session_path);
        app.start_manual_note();
        app.handle_note_key(KeyEvent::new(KeyCode::Char('9'), KeyModifiers::SHIFT));
        app.handle_note_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT));
        app.handle_note_key(KeyEvent::new(KeyCode::Char('('), KeyModifiers::SHIFT));
        let draft = app.note_draft.as_ref().unwrap();
        assert_eq!(draft.caption(), "(A(");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn shift_a_changes_the_agent_and_never_flips_auto_analyze() {
        let (storage, session_path) = note_session("shift-a");
        let mut app = test_app(session_path);
        let auto_analyze = app.auto_analyze;
        let agent = app.agent.clone();

        // As Ghostty sends it: the plain letter, with Shift held.
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::SHIFT))
            .unwrap();
        assert_eq!(app.auto_analyze, auto_analyze);
        assert_ne!(app.agent, agent);
        // As an older terminal sends it: the capital itself.
        let agent = app.agent.clone();
        app.handle_key(KeyEvent::new(KeyCode::Char('A'), KeyModifiers::SHIFT))
            .unwrap();
        assert_eq!(app.auto_analyze, auto_analyze);
        assert_ne!(app.agent, agent);
        // The plain key still switches auto-analyze, and leaves the agent.
        let agent = app.agent.clone();
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE))
            .unwrap();
        assert_ne!(app.auto_analyze, auto_analyze);
        assert_eq!(app.agent, agent);

        // Shift+O is the capital too, and a shifted key with no action of its
        // own does not fall back to the plain key's.
        let shifted = |ch| dashboard_key(&KeyEvent::new(KeyCode::Char(ch), KeyModifiers::SHIFT));
        assert_eq!(shifted('o'), KeyCode::Char('O'));
        assert_eq!(shifted('q'), KeyCode::Char('Q'));
        assert_eq!(
            dashboard_key(&KeyEvent::new(KeyCode::Char('o'), KeyModifiers::NONE)),
            KeyCode::Char('o')
        );
        assert_eq!(
            dashboard_key(&KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT)),
            KeyCode::Enter
        );
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn shift_c_is_ignored_while_recording() {
        let (storage, session_path) = note_session("shift-c-rec");
        let mut app = test_app(session_path);
        app.state = CaptureState::Recording;
        app.agent = Some("claude".to_string());
        app.toast = "recording".to_string();

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SHIFT))
            .unwrap();
        assert!(
            app.pending_chat.is_none(),
            "C must not request chat while recording"
        );
        assert_eq!(app.toast, "recording");

        app.handle_key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT))
            .unwrap();
        assert!(
            app.pending_chat.is_none(),
            "capital C must not request chat while recording"
        );
        assert_eq!(app.toast, "recording");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn shift_c_requests_chat_when_ended() {
        let (storage, session_path) = note_session("shift-c-ended");
        let session_name = session_path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap()
            .to_string();
        let mut app = test_app(session_path.clone());
        app.state = CaptureState::Ended;
        app.agent = Some("claude".to_string());

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SHIFT))
            .unwrap();
        let plan = app
            .pending_chat
            .take()
            .expect("ended C should request chat handoff");
        assert_eq!(plan.agent, "claude");
        assert_eq!(plan.session_path, session_path);
        assert!(
            app.toast.contains("Opening claude") && app.toast.contains(&session_name),
            "toast should name the agent and session: {}",
            app.toast
        );
        assert!(
            app.toast.contains("may leave this machine"),
            "toast should warn that meeting text may leave: {}",
            app.toast
        );
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn chat_handoff_emits_privacy_warning_after_restore_before_spawn() {
        let steps = chat_handoff_after_restore("claude", "20260526-chat-session");
        assert_eq!(
            steps,
            vec![
                ChatHandoffAfterRestore::EmitPrivacyWarning(
                    "Opening claude in 20260526-chat-session… Meeting text may leave this machine."
                        .to_string()
                ),
                ChatHandoffAfterRestore::Spawn,
            ],
            "privacy warning must be the first primary-screen step after restore"
        );
        let mut buf = Vec::new();
        emit_chat_privacy_warning(
            &mut buf,
            &chat_privacy_warning("claude", "20260526-chat-session"),
        )
        .unwrap();
        let text = String::from_utf8(buf).unwrap();
        assert!(
            text.contains(
                "Opening claude in 20260526-chat-session… Meeting text may leave this machine."
            ),
            "handoff must print the privacy sentence after restore: {text}"
        );
        assert!(
            text.ends_with('\n'),
            "privacy warning must end with a newline so it stays above the agent"
        );
    }

    #[test]
    fn shift_c_refuses_live_capture_lock_when_ended() {
        let (storage, session_path) = note_session("shift-c-lock");
        let state_dir = session_path.join(".recall/state");
        fs::create_dir_all(&state_dir).unwrap();
        fs::write(
            state_dir.join("capture.lock"),
            format!("{}\n1\n", std::process::id()),
        )
        .unwrap();
        let mut app = test_app(session_path);
        app.state = CaptureState::Ended;
        app.agent = Some("claude".to_string());

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::SHIFT))
            .unwrap();
        assert!(
            app.pending_chat.is_none(),
            "live capture.lock must not queue a chat handoff"
        );
        assert!(
            app.toast.contains("already recording"),
            "toast must use the live lock message: {}",
            app.toast
        );
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn caps_lock_types_capital_letters_and_shift_turns_it_around() {
        use crossterm::event::KeyEventState;
        let (storage, session_path) = note_session("caps-lock");
        let mut app = test_app(session_path);
        app.start_manual_note();
        let mut press = |ch: char, modifiers: KeyModifiers, state: KeyEventState| {
            app.handle_note_key(KeyEvent::new_with_kind_and_state(
                KeyCode::Char(ch),
                modifiers,
                KeyEventKind::Press,
                state,
            ));
        };
        // Caps Lock on: letters are capital, digits and symbols are not changed.
        press('h', KeyModifiers::NONE, KeyEventState::CAPS_LOCK);
        press('i', KeyModifiers::NONE, KeyEventState::CAPS_LOCK);
        press('9', KeyModifiers::NONE, KeyEventState::CAPS_LOCK);
        press('/', KeyModifiers::NONE, KeyEventState::CAPS_LOCK);
        // Shift with Caps Lock on gives a small letter, and still shifts a digit.
        press('x', KeyModifiers::SHIFT, KeyEventState::CAPS_LOCK);
        press('1', KeyModifiers::SHIFT, KeyEventState::CAPS_LOCK);
        // Caps Lock off: as before.
        press('y', KeyModifiers::NONE, KeyEventState::NONE);
        press('z', KeyModifiers::SHIFT, KeyEventState::NONE);
        let draft = app.note_draft.as_ref().unwrap();
        assert_eq!(draft.caption(), "HI9/x!yZ");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn shift_enter_inserts_a_newline_without_saving() {
        let (storage, session_path) = note_session("shift-enter");
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        type_note(&mut app, "first");
        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "first\n");
        assert_eq!(app.note_draft.as_ref().unwrap().caret_line_cells(), (1, 0));
        type_note(&mut app, "second");
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "first\nsecond");
        let notes_before = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(!notes_before.contains("first"));

        for _ in 0.."\nsecond".len() {
            app.handle_note_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        }
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "first");

        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "first\n");
        assert!(app.note_draft.is_some());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn typing_inserts_at_the_cursor_not_only_at_the_end() {
        let (storage, session_path) = note_session("cursor-insert");
        let mut app = test_app(session_path);
        app.start_manual_note();
        type_note(&mut app, "testing 123");
        app.note_draft
            .as_mut()
            .unwrap()
            .set_caption_cursor("testing ".chars().count());
        type_note(&mut app, "xx");
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "testing xx123");
        assert_eq!(
            app.note_draft.as_ref().unwrap().caption_cursor(),
            "testing xx".chars().count()
        );

        let _ = fs::remove_dir_all(storage);
    }

    /// A note box at a known place, so a test can aim the mouse at a character.
    fn place_note_box(app: &mut App) {
        app.note_footer = ratatui::layout::Rect::new(0, 20, 60, 6);
    }

    /// The screen cell of character `index` on a visible row of the note box.
    fn note_cell(row: u16, index: u16) -> (u16, u16) {
        let prefix = if row == 0 {
            note_prefix_width()
        } else {
            UnicodeWidthStr::width(NOTE_CONT) as u16
        };
        (1 + prefix + index, 21 + row)
    }

    fn mouse(app: &mut App, kind: MouseEventKind, cell: (u16, u16)) {
        app.handle_note_mouse(MouseEvent {
            kind,
            column: cell.0,
            row: cell.1,
            modifiers: KeyModifiers::NONE,
        });
    }

    fn drag(app: &mut App, from: (u16, u16), to: (u16, u16)) {
        mouse(app, MouseEventKind::Down(MouseButton::Left), from);
        mouse(app, MouseEventKind::Drag(MouseButton::Left), to);
        mouse(app, MouseEventKind::Up(MouseButton::Left), to);
    }

    fn press(app: &mut App, code: KeyCode) {
        app.handle_note_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn caption(app: &App) -> String {
        app.note_draft.as_ref().unwrap().caption()
    }

    #[test]
    fn a_drag_selects_text_and_backspace_or_delete_removes_all_of_it() {
        let (storage, session_path) = note_session("drag-delete");
        for key in [KeyCode::Backspace, KeyCode::Delete] {
            let mut app = test_app(session_path.clone());
            app.start_manual_note();
            place_note_box(&mut app);
            type_note(&mut app, "hello brave new world");
            // Drag over "brave new ", left to right.
            drag(&mut app, note_cell(0, 6), note_cell(0, 16));
            assert!(app.note_has_selection());
            press(&mut app, key);
            assert_eq!(caption(&app), "hello world");
            assert_eq!(app.note_draft.as_ref().unwrap().caption_cursor(), 6);
            assert!(!app.note_has_selection());
            // With nothing selected the key is back to one character.
            press(&mut app, key);
            let expected = if key == KeyCode::Backspace {
                "helloworld"
            } else {
                "hello orld"
            };
            assert_eq!(caption(&app), expected);
        }

        // The same span dragged right to left.
        let mut app = test_app(session_path);
        app.start_manual_note();
        place_note_box(&mut app);
        type_note(&mut app, "hello brave new world");
        drag(&mut app, note_cell(0, 16), note_cell(0, 6));
        press(&mut app, KeyCode::Backspace);
        assert_eq!(caption(&app), "hello world");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn a_drag_across_lines_removes_the_lines_between() {
        let (storage, session_path) = note_session("drag-lines");
        let mut app = test_app(session_path);
        app.start_manual_note();
        place_note_box(&mut app);
        app.handle_note_paste("one\ntwo\nthree");
        // From after "o" on the first line to after "th" on the third.
        drag(&mut app, note_cell(0, 1), note_cell(2, 2));
        press(&mut app, KeyCode::Backspace);
        assert_eq!(caption(&app), "oree");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn typing_or_pasting_replaces_the_selection() {
        let (storage, session_path) = note_session("drag-replace");
        let mut app = test_app(session_path);
        app.start_manual_note();
        place_note_box(&mut app);
        type_note(&mut app, "call Sam today");
        drag(&mut app, note_cell(0, 5), note_cell(0, 8));
        type_note(&mut app, "Ana");
        assert_eq!(caption(&app), "call Ana today");
        drag(&mut app, note_cell(0, 9), note_cell(0, 14));
        app.handle_note_paste("on Friday");
        assert_eq!(caption(&app), "call Ana on Friday");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn an_arrow_or_one_escape_lets_go_of_the_selection_and_keeps_the_text() {
        let (storage, session_path) = note_session("drag-release");
        let mut app = test_app(session_path);
        app.start_manual_note();
        place_note_box(&mut app);
        type_note(&mut app, "keep all of this");
        drag(&mut app, note_cell(0, 0), note_cell(0, 8));
        press(&mut app, KeyCode::Left);
        assert!(!app.note_has_selection());
        press(&mut app, KeyCode::Backspace);
        assert_eq!(caption(&app), "keep al of this");

        // Ctrl+A and Ctrl+E move the caret too, so they let go as the arrows do.
        for jump in ['a', 'e'] {
            drag(&mut app, note_cell(0, 2), note_cell(0, 6));
            app.handle_note_key(KeyEvent::new(KeyCode::Char(jump), KeyModifiers::CONTROL));
            assert!(!app.note_has_selection());
            assert_eq!(caption(&app), "keep al of this");
        }

        drag(&mut app, note_cell(0, 0), note_cell(0, 4));
        press(&mut app, KeyCode::Esc);
        // The first Esc only lets go; the note is still open.
        assert!(app.note_draft.is_some());
        assert!(!app.note_has_selection());
        assert_eq!(caption(&app), "keep al of this");
        press(&mut app, KeyCode::Esc);
        assert!(app.note_draft.is_none());
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn a_click_with_no_drag_selects_nothing() {
        let (storage, session_path) = note_session("click-only");
        let mut app = test_app(session_path);
        app.start_manual_note();
        place_note_box(&mut app);
        type_note(&mut app, "abcdef");
        // Press and release in one place, then move and type.
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            note_cell(0, 2),
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            note_cell(0, 2),
        );
        assert!(!app.note_has_selection());
        type_note(&mut app, "X");
        assert_eq!(caption(&app), "abXcdef");
        // A press whose release never arrives must not select when keys move the caret.
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            note_cell(0, 1),
        );
        press(&mut app, KeyCode::End);
        assert!(!app.note_has_selection());
        press(&mut app, KeyCode::Backspace);
        assert_eq!(caption(&app), "abXcde");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn a_drag_follows_the_pointer_to_the_edge_of_the_box_and_needs_a_press_inside() {
        let (storage, session_path) = note_session("drag-edges");
        let mut app = test_app(session_path);
        app.start_manual_note();
        place_note_box(&mut app);
        type_note(&mut app, "first line");
        // The pointer leaves by the right edge: the selection runs to the line's end.
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            note_cell(0, 6),
        );
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), (200, 21));
        press(&mut app, KeyCode::Delete);
        assert_eq!(caption(&app), "first ");
        // It leaves by the top: the selection runs to the start.
        type_note(&mut app, "line");
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            note_cell(0, 5),
        );
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), (3, 2));
        press(&mut app, KeyCode::Delete);
        assert_eq!(caption(&app), " line");
        // A drag that began outside the box selects nothing.
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (3, 2));
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            note_cell(0, 3),
        );
        assert!(!app.note_has_selection());

        // Nor does it stretch a selection that an earlier drag left behind.
        drag(&mut app, note_cell(0, 1), note_cell(0, 3));
        assert!(app.note_has_selection());
        mouse(&mut app, MouseEventKind::Down(MouseButton::Left), (3, 2));
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            note_cell(0, 5),
        );
        assert!(!app.note_has_selection());
        // The caret is still where the earlier drag ended, after " li", and
        // Backspace takes one character there, not a span.
        press(&mut app, KeyCode::Backspace);
        assert_eq!(caption(&app), " lne");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn a_drag_in_a_long_note_selects_the_lines_under_the_pointer() {
        let (storage, session_path) = note_session("drag-long");
        let mut app = test_app(session_path);
        app.start_manual_note();
        place_note_box(&mut app);
        // Six lines in a box that shows three. With the caret at the end the
        // box shows the last three.
        app.handle_note_paste("l0\nl1\nl2\nl3\nl4\nline5");
        assert_eq!(app.note_draft.as_ref().unwrap().first_visible_line(3), 3);

        // Press on the first row shown (l3) and drag to the third (line5).
        // The view must not slide when the caret lands on the first row.
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            note_cell(0, 0),
        );
        assert_eq!(app.note_draft.as_ref().unwrap().first_visible_line(3), 3);
        mouse(
            &mut app,
            MouseEventKind::Drag(MouseButton::Left),
            note_cell(2, 2),
        );
        mouse(
            &mut app,
            MouseEventKind::Up(MouseButton::Left),
            note_cell(2, 2),
        );
        press(&mut app, KeyCode::Backspace);
        assert_eq!(caption(&app), "l0\nl1\nl2\nne5");

        // A drag past the top edge scrolls up one line for each move.
        app.handle_note_paste("\nl6\nl7");
        assert_eq!(app.note_draft.as_ref().unwrap().first_visible_line(3), 3);
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            note_cell(2, 2),
        );
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), (5, 2));
        assert_eq!(app.note_draft.as_ref().unwrap().first_visible_line(3), 2);
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), (5, 2));
        assert_eq!(app.note_draft.as_ref().unwrap().first_visible_line(3), 1);
        // A key lets the view follow the caret again.
        press(&mut app, KeyCode::End);
        assert_eq!(app.note_draft.as_ref().unwrap().pinned_first_line, None);
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn deleting_a_selection_takes_the_image_chips_inside_it() {
        let (storage, session_path) = note_session("drag-chips");
        let source = storage.join("board.png");
        fs::write(&source, tiny_png()).unwrap();
        let mut app = test_app(session_path.clone());
        app.start_manual_note();
        place_note_box(&mut app);
        type_note(&mut app, "ab");
        app.handle_note_paste(&source.to_string_lossy());
        type_note(&mut app, "cd");
        let image = app.note_draft.as_ref().unwrap().images()[0].clone();
        assert!(session_path.join(&image).exists());

        // From after "a" to the end of the line: "b", the chip, and "cd".
        mouse(
            &mut app,
            MouseEventKind::Down(MouseButton::Left),
            note_cell(0, 1),
        );
        mouse(&mut app, MouseEventKind::Drag(MouseButton::Left), (200, 21));
        // The run under the chip is drawn selected.
        let draft = app.note_draft.as_ref().unwrap();
        let chip_run = draft.visual_lines()[0]
            .iter()
            .find(|run| run.image)
            .map(|run| draft.selected_chars(run))
            .unwrap();
        assert!(chip_run.is_some());
        press(&mut app, KeyCode::Backspace);
        assert_eq!(caption(&app), "a");
        assert!(app.note_draft.as_ref().unwrap().images().is_empty());
        assert!(!session_path.join(&image).exists());
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn a_selection_that_starts_behind_a_chip_leaves_the_chip() {
        let mut draft = NoteDraft::default();
        draft.insert_str("ab");
        draft.insert_image("images/one.png".to_string());
        draft.insert_str("cd");
        // Put the caret right after the chip (one step reaches its front,
        // the next its back), and select from there to the end.
        draft.set_caption_cursor(2);
        draft.move_right();
        draft.move_right();
        assert_eq!(draft.caret_after_chip(), Some(0));
        draft.anchor_at_caret();
        draft.move_line_end();
        let removed = draft.delete_selection().unwrap();
        assert!(removed.is_empty());
        assert_eq!(draft.caption(), "ab");
        assert_eq!(draft.images().len(), 1);
        // Nothing selected: nothing to remove.
        assert_eq!(draft.delete_selection(), None);
    }

    #[test]
    fn the_drawn_selection_covers_the_dragged_characters_only() {
        let mut draft = NoteDraft::default();
        draft.insert_str("hello\nworld");
        draft.click_to_cursor(0, 3);
        draft.anchor_at_caret();
        draft.click_to_cursor(1, 2);
        let lines = draft.visual_lines();
        assert_eq!(draft.selected_chars(&lines[0][0]), Some(3..5));
        assert_eq!(draft.selected_chars(&lines[1][0]), Some(0..2));
        draft.clear_selection();
        assert_eq!(draft.selected_chars(&lines[0][0]), None);
    }

    #[test]
    fn click_moves_the_note_cursor() {
        let mut draft = NoteDraft::default();
        draft.insert_str("testing 123testing123");
        draft.click_to_cursor(0, 8);
        assert_eq!(draft.caption_cursor(), 8);
        draft.click_to_cursor(0, 0);
        assert_eq!(draft.caption_cursor(), 0);
        draft.insert_str("hello\nworld");
        draft.click_to_cursor(1, 2);
        assert_eq!(draft.caption_cursor(), "hello\nwo".chars().count());
    }

    #[test]
    fn caret_and_click_use_terminal_cell_width() {
        let mut draft = NoteDraft::default();
        draft.insert_str("测a试");
        // 测 is two cells, a is one, 试 is two.
        draft.set_caption_cursor(1);
        assert_eq!(draft.caret_cell_col(), 2);
        draft.click_to_cursor(0, 2);
        assert_eq!(draft.caption_cursor(), 1);
        draft.click_to_cursor(0, 1);
        assert_eq!(draft.caption_cursor(), 0);
        draft.click_to_cursor(0, 3);
        assert_eq!(draft.caption_cursor(), 2);
        draft.set_caption_cursor(2);
        assert_eq!(draft.caret_cell_col(), 3);
    }

    #[test]
    fn pasted_images_are_numbered_chips_the_caret_can_reach() {
        let (storage, session_path) = note_session("image-chips");
        let source = storage.join("board.png");
        fs::write(&source, tiny_png()).unwrap();
        let mut app = test_app(session_path);
        app.start_manual_note();
        type_note(&mut app, "testing");
        app.handle_note_paste(&source.to_string_lossy());
        app.handle_note_paste(&source.to_string_lossy());
        let draft = app.note_draft.as_ref().unwrap();
        assert_eq!(NoteDraft::chip_label(0), "[Image #1]");
        assert_eq!(NoteDraft::chip_label(1), "[Image #2]");
        assert_eq!(draft.caret_after_chip(), Some(1));
        assert_eq!(draft.images().len(), 2);

        let mut app_end = app;
        app_end.handle_note_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app_end.handle_note_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(
            app_end.note_draft.as_ref().unwrap().caret_after_chip(),
            Some(0)
        );
        app_end.handle_note_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app_end.handle_note_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        let draft = app_end.note_draft.as_ref().unwrap();
        assert_eq!(draft.caret_after_chip(), None);
        assert_eq!(draft.caption_cursor(), "testing".chars().count());
        app_end.handle_note_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        let (line, cells) = app_end.note_draft.as_ref().unwrap().caret_line_cells();
        assert_eq!(line, 0);
        assert!(cells > "testing".chars().count());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn ctrl_j_inserts_a_newline_without_saving() {
        let (storage, session_path) = note_session("ctrl-j");
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        type_note(&mut app, "first");
        app.handle_note_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL));
        type_note(&mut app, "second");
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "first\nsecond");
        let notes_before = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(!notes_before.contains("first"));

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn forward_delete_at_end_does_not_backspace() {
        let mut draft = NoteDraft::default();
        draft.insert_str("hello");
        assert_eq!(draft.delete_forward(), None);
        assert_eq!(draft.caption(), "hello");
        draft.set_caption_cursor(1);
        assert_eq!(draft.delete_forward(), None);
        assert_eq!(draft.caption(), "hllo");
    }

    #[test]
    fn typing_after_an_image_chip_stays_to_the_right() {
        let (storage, session_path) = note_session("type-after-chip");
        let source = storage.join("board.png");
        fs::write(&source, tiny_png()).unwrap();
        let mut app = test_app(session_path);
        app.start_manual_note();
        type_note(&mut app, "test");
        app.handle_note_paste(&source.to_string_lossy());
        assert_eq!(app.note_draft.as_ref().unwrap().caret_after_chip(), Some(0));
        type_note(&mut app, " word");
        let draft = app.note_draft.as_ref().unwrap();
        assert_eq!(draft.caption(), "test word");
        assert_eq!(draft.caret_after_chip(), None);
        assert_eq!(draft.caption_cursor(), "test word".chars().count());
        let lines = draft.visual_lines();
        assert!(lines[0].iter().any(|run| run.image));
        assert_eq!(lines[0].last().map(|run| run.text.as_str()), Some(" word"));

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn url_in_caption_becomes_a_markdown_link_on_save() {
        let (storage, session_path) = note_session("url-link");
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        type_note(&mut app, "see https://example.com/foo");
        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        let meeting = fs::read_to_string(session_path.join("meeting.md")).unwrap();
        assert!(notes.contains("- `12:04` see [https://example.com/foo](https://example.com/foo)"));
        assert!(meeting.contains("[https://example.com/foo](https://example.com/foo)"));
        assert!(!session_path.join("images").exists());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn two_image_pastes_in_the_same_second_get_counter_suffix() {
        let (storage, session_path) = note_session("two-pastes");
        let source = storage.join("board.png");
        fs::write(&source, tiny_png()).unwrap();
        let mut app = test_app(session_path.clone());
        app.accumulated = Duration::from_secs(12 * 60 + 4);
        app.start_manual_note();
        app.handle_note_paste(&source.to_string_lossy());
        app.handle_note_paste(&source.to_string_lossy());
        app.handle_note_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(session_path.join("images/12-04-note.png").is_file());
        assert!(session_path.join("images/12-04-note-2.png").is_file());
        assert!(notes.contains("[image](images/12-04-note.png)"));
        assert!(notes.contains("[image](images/12-04-note-2.png)"));

        let _ = fs::remove_dir_all(storage);
    }

    fn space_key() -> KeyEvent {
        KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE)
    }

    fn enter_key() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    #[test]
    fn a_blocked_start_stops_the_recording_clock() {
        let mut app = test_app(PathBuf::from("/tmp/recall-blocked-start"));
        app.state = CaptureState::Ready;
        app.started_at = Some(Instant::now());
        app.accumulated = Duration::from_secs(5);
        app.leave_recording_clock();
        assert_eq!(app.state, CaptureState::Ended);
        assert!(app.capture_clock_holds(), "started_at={:?}", app.started_at);
        assert_eq!(app.elapsed(), Duration::from_secs(5));
        assert_eq!(app.status_label(), "ENDED");
    }

    #[test]
    fn space_does_not_start_end_or_continue_outside_recording() {
        let mut ready = test_app(PathBuf::from("/tmp/recall-space-ready"));
        ready.state = CaptureState::Ready;
        ready.session_path = None;
        ready.handle_key(space_key()).unwrap();
        assert_eq!(ready.state, CaptureState::Ready);
        assert!(!ready.mic_muted);
        assert_eq!(ready.toast, "Start recording before muting the mic.");

        let mut ended = test_app(PathBuf::from("/tmp/recall-space-ended"));
        ended.state = CaptureState::Ended;
        ended.handle_key(space_key()).unwrap();
        assert_eq!(ended.state, CaptureState::Ended);
        assert!(!ended.mic_muted);
        assert_eq!(ended.toast, "Start recording before muting the mic.");
        assert_eq!(
            next_recording_action(ended.state, ended.session_path.is_some(), ended.append_next),
            RecordingAction::Continue
        );
    }

    #[test]
    fn space_toggles_mute_only_while_recording() {
        let (storage, session_path) = note_session("mute-toggle");
        let mut app = test_app(session_path.clone());
        app.state = CaptureState::Recording;
        app.started_at = Some(Instant::now());
        app.mic_level_db = Some(-18.0);
        app.mic_level_percent = db_to_percent(-18.0);

        app.handle_key(space_key()).unwrap();
        assert_eq!(app.state, CaptureState::Recording);
        assert!(app.mic_muted);
        let muted = app.mic_readout();
        assert_eq!(muted.value, "muted");
        assert_eq!(muted.percent, 0);
        assert!(app.toast.contains("Mic muted for Recall"));
        assert!(app.toast.contains("You are not muted in Zoom/Teams."));
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("Mic muted for Recall at `")));
        assert!(crate::mic_recorder::mute_mic_path(&session_path).exists());
        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(notes.contains("Mic muted for Recall"));

        app.handle_key(space_key()).unwrap();
        assert_eq!(app.state, CaptureState::Recording);
        assert!(!app.mic_muted);
        assert_eq!(app.toast, "Mic unmuted.");
        assert!(app
            .live_notes
            .iter()
            .any(|note| note.contains("Mic unmuted at `")));
        assert!(!crate::mic_recorder::mute_mic_path(&session_path).exists());
        let notes = fs::read_to_string(session_path.join(".recall/notes.md")).unwrap();
        assert!(notes.contains("Mic unmuted"));

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn space_in_note_draft_inserts_a_space_and_does_not_mute() {
        let (storage, session_path) = note_session("mute-note-space");
        let mut app = test_app(session_path.clone());
        app.state = CaptureState::Recording;
        app.start_manual_note();
        type_note(&mut app, "hello");
        app.handle_key(space_key()).unwrap();
        type_note(&mut app, "world");
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "hello world");
        assert!(!app.mic_muted);
        assert_eq!(app.state, CaptureState::Recording);
        assert!(!crate::mic_recorder::mute_mic_path(&session_path).exists());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn helper_restart_is_skipped_when_not_recording_or_stop_requested() {
        let (storage, session_path) = note_session("mic-restart-skip");
        let mut app = test_app(session_path.clone());
        app.state = CaptureState::Ended;
        app.take_index = 1;
        app.restart_mic_capture();
        assert_eq!(app.mic_restarts, 0);
        assert!(app.mic_recorder.is_none());

        app.state = CaptureState::Recording;
        fs::create_dir_all(session_path.join(".recall/state")).unwrap();
        fs::write(stop_mic_path(&session_path), b"stop").unwrap();
        app.restart_mic_capture();
        assert_eq!(app.mic_restarts, 0);
        assert!(!app.toast.contains("restarting"));

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn helper_restart_cap_toasts_to_start_a_new_take() {
        let (storage, session_path) = note_session("mic-restart-cap");
        let mut app = test_app(session_path);
        app.state = CaptureState::Recording;
        app.take_index = 1;
        app.mic_restarts = 3;
        app.call_restarts = 3;
        app.restart_mic_capture();
        assert_eq!(
            app.toast,
            "Mic capture stopped. End this take and start a new one."
        );
        app.restart_call_capture();
        assert_eq!(
            app.toast,
            "Call capture stopped. End this take and start a new one."
        );
        assert!(app.system_capture_failed);

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn enter_still_ends_a_take_and_m_still_drops_a_marker() {
        let (storage, session_path) = note_session("enter-end-marker");
        let mut app = test_app(session_path.clone());
        app.state = CaptureState::Recording;
        app.started_at = Some(Instant::now());
        app.take_index = 1;
        app.completed_take = 0;
        app.auto_analyze = false;

        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE))
            .unwrap();
        assert_eq!(app.state, CaptureState::Recording);
        assert!(app.markers.iter().any(|marker| marker.contains("marker")));
        let markers = fs::read_to_string(session_path.join(".recall/markers.md")).unwrap();
        assert!(markers.contains("Marker"));

        app.handle_key(space_key()).unwrap();
        assert!(app.mic_muted);
        app.handle_key(enter_key()).unwrap();
        assert_eq!(app.state, CaptureState::Ended);
        assert!(!app.mic_muted);
        assert!(!crate::mic_recorder::mute_mic_path(&session_path).exists());
        assert_eq!(
            next_recording_action(app.state, app.session_path.is_some(), app.append_next),
            RecordingAction::Continue
        );

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn ending_a_take_clears_mute_without_a_second_space() {
        let (storage, session_path) = note_session("end-clears-mute");
        let mut app = test_app(session_path.clone());
        app.state = CaptureState::Recording;
        app.started_at = Some(Instant::now());
        app.take_index = 1;
        app.completed_take = 0;
        app.auto_analyze = false;
        app.handle_key(space_key()).unwrap();
        assert!(app.mic_muted);
        app.end_capture();
        assert_eq!(app.state, CaptureState::Ended);
        assert!(!app.mic_muted);
        let ended = app.mic_readout();
        assert_eq!(ended.value, "saved");
        assert_eq!(ended.percent, 0);
        assert!(!crate::mic_recorder::mute_mic_path(&session_path).exists());

        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn muted_level_events_stay_at_zero_percent() {
        assert_eq!(db_to_percent(f32::NEG_INFINITY), 0);
        assert_eq!(db_to_percent(-160.0), 0);
        let mut app = test_app(PathBuf::from("/tmp/recall-muted-meter"));
        app.state = CaptureState::Recording;
        app.mic_muted = true;
        app.mic_level_db = Some(-12.0);
        app.mic_level_percent = 88;
        let muted = app.mic_readout();
        assert_eq!(muted.value, "muted");
        assert_eq!(muted.percent, 0);
    }
    fn overview(tldr: Option<&str>, actions: &[&str]) -> AnalysisOverview {
        AnalysisOverview {
            tldr: tldr.map(str::to_string),
            decisions: 3,
            actions: actions.len(),
            insights: 2,
            first_actions: actions
                .iter()
                .take(3)
                .map(|task| task.to_string())
                .collect(),
        }
    }

    #[test]
    fn the_summary_panel_leads_with_title_and_counts_then_the_tldr() {
        let lines = analysis_summary_lines(
            "Launch Sync",
            &overview(Some("Launch Friday.\n- Sam sends the checklist"), &["a"; 5]),
            80,
        );
        assert_eq!(
            lines,
            vec![
                "Launch Sync".to_string(),
                "3 decisions, 5 actions, 2 insights".to_string(),
                "TL;DR: Launch Friday. - Sam sends the checklist".to_string(),
            ]
        );
        let one = AnalysisOverview {
            decisions: 1,
            actions: 1,
            insights: 1,
            ..overview(None, &["a"])
        };
        let lines = analysis_summary_lines("T", &one, 80);
        assert_eq!(lines[1], "1 decision, 1 action, 1 insight");
        assert_eq!(lines.len(), 2, "no TL;DR line when none was returned");
    }

    #[test]
    fn long_summary_text_is_cut_on_a_character_boundary() {
        let long = "é".repeat(2000);
        let lines = analysis_summary_lines("T", &overview(Some(&long), &[]), 80);
        let tldr = lines.last().unwrap();
        assert!(tldr.ends_with('…'));
        assert!(tldr.chars().count() <= "TL;DR: ".len() + TLDR_CHARS + 1);
    }

    #[test]
    fn a_narrow_panel_keeps_the_title_to_one_row_so_the_tldr_stays() {
        let title = "Weekly Launch Planning Sync With Design And Eng";
        let lines = analysis_summary_lines(
            title,
            &overview(Some("Ship Friday. Sam owns the checklist."), &["a"]),
            24,
        );
        assert_eq!(lines.len(), 3, "{lines:?}");
        assert!(
            UnicodeWidthStr::width(lines[0].as_str()) <= 24,
            "title must fit one row at panel width: {}",
            lines[0]
        );
        assert!(
            lines[2].starts_with("TL;DR:"),
            "TL;DR must remain a line of its own: {lines:?}"
        );
        assert_ne!(
            lines[0], title,
            "a long title must be clipped for a narrow pane"
        );
    }

    #[test]
    fn continuing_a_session_clears_the_finished_overview() {
        let mut app = test_app(PathBuf::from("/tmp/recall-continue-clears-overview"));
        app.state = CaptureState::Ended;
        app.analysis_status.percent = 100;
        app.analysis_status.overview = Some(overview(Some("Launch Friday."), &["a"]));
        assert!(app.analysis_overview().is_some());

        app.wait_analysis_for_this_take();

        assert!(
            app.analysis_status.overview.is_none(),
            "continue must drop the finished overview, not leave a stale Option"
        );
        assert_eq!(app.analysis_status.percent, 0);
        assert!(!app.analysis_status.failed);
        assert!(
            app.analysis_status.label.contains("waits for this take"),
            "{}",
            app.analysis_status.label
        );
        assert!(app.analysis_overview().is_none());
    }

    #[test]
    fn the_actions_panel_lists_the_first_few_and_points_at_meeting_md() {
        let lines = analysis_action_lines(&overview(None, &["a", "b", "c", "d", "e"]));
        assert_eq!(
            lines,
            vec![
                "- a".to_string(),
                "- b".to_string(),
                "- c".to_string(),
                "Full list in meeting.md (+2 more)".to_string(),
            ]
        );
        let lines = analysis_action_lines(&overview(None, &["a"]));
        assert_eq!(lines, vec!["- a", "Full list in meeting.md"]);
        let lines = analysis_action_lines(&overview(None, &[]));
        assert_eq!(
            lines,
            vec!["No action items identified", "Full list in meeting.md"]
        );
    }

    #[test]
    fn a_finished_analysis_fills_the_panels_and_a_new_one_clears_them() {
        let session = PathBuf::from("/tmp/recall-overview");
        let (sender, receiver) = mpsc::channel();
        let mut app = test_app(session.clone());
        app.analysis_jobs.push(AnalysisJob {
            session_path: session.clone(),
            generation: 1,
            receiver,
        });
        assert!(app.analysis_overview().is_none());

        sender
            .send(AnalysisUiEvent::Complete {
                original_session_path: session.clone(),
                session_path: session.clone(),
                generation: 1,
                meeting_path: session.join("meeting.md"),
                generated_title: None,
                overview: Some(overview(Some("Launch Friday."), &["a"])),
                published: true,
            })
            .unwrap();
        app.process_analysis_events();
        assert_eq!(
            app.analysis_overview().and_then(|o| o.tldr.as_deref()),
            Some("Launch Friday.")
        );

        app.analysis_status = AnalysisStatus::running("grok");
        assert!(app.analysis_overview().is_none());
    }

    fn resumed_app_with_saved_notes(label: &str) -> (App, PathBuf) {
        let storage = std::env::temp_dir().join(format!(
            "recall-tui-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        let session = start_session(&StartOptions {
            title: "Design Sync".to_string(),
            consent: ConsentMode::Noted,
            storage_dir: storage.clone(),
            timezone: crate::session::FALLBACK_TIMEZONE.to_string(),
        })
        .unwrap();
        write_capture_progress(
            &session.path,
            CaptureProgress {
                take_count: 1,
                completed_take: 1,
                elapsed_ms: 60_000,
                transcribed_take: 1,
            },
        )
        .unwrap();
        crate::analysis::save_overview(
            &session.path,
            &overview(Some("Launch Friday."), &["Sam sends the checklist"]),
            1,
        )
        .unwrap();

        let prepared = prepare_resume(&storage, &ResumeTarget::Latest, false).unwrap();
        let mut app = test_app(session.path.clone());
        app.apply_resume(prepared);
        (app, storage)
    }

    #[test]
    fn resuming_a_session_with_finished_notes_shows_the_saved_overview() {
        let (app, storage) = resumed_app_with_saved_notes("resume-overview");
        let overview = app.analysis_overview();
        assert_eq!(
            overview.and_then(|o| o.tldr.as_deref()),
            Some("Launch Friday.")
        );
        assert_eq!(
            overview.map(|o| o.first_actions.clone()),
            Some(vec!["Sam sends the checklist".to_string()])
        );
        assert_eq!(app.analysis_status.label, "Meeting notes ready");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn continuing_a_resumed_session_clears_the_saved_overview() {
        let (mut app, storage) = resumed_app_with_saved_notes("resume-continue");
        assert!(app.analysis_overview().is_some());

        app.wait_analysis_for_this_take();

        assert!(app.analysis_status.overview.is_none());
        assert!(app.analysis_overview().is_none());
        let _ = fs::remove_dir_all(storage);
    }

    use crate::mic_recorder::MicEvent;
    use crate::system_recorder::SystemEvent;
    use ratatui::backend::TestBackend;
    use ratatui::buffer::{Buffer, Cell};
    use ratatui::Terminal;

    const PINNED_SIZES: [(u16, u16); 2] = [(80, 24), (120, 40)];

    fn pinned_app() -> App {
        let mut app = test_app(PathBuf::from("/tmp/recall-pinned-state"));
        app.title = "Weekly design sync".to_string();
        app.consent_noted = true;
        app.append_next = true;
        app.started_at = None;
        app.toast = "Recording mic + system audio: /tmp/recall-tui-polish/session".to_string();
        app
    }

    fn attach_recorders(app: &mut App) -> std::sync::mpsc::Sender<SystemEvent> {
        let (mic, _mic_tx) = MicRecorder::harness();
        let (call, call_tx) = SystemRecorder::harness();
        app.mic_recorder = Some(mic);
        app.system_recorder = Some(call);
        call_tx
    }

    fn dump_frame(name: &str, grid: &[String]) {
        let Ok(dir) = std::env::var("RECALL_PINNED_FRAMES") else {
            return;
        };
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            PathBuf::from(dir).join(name),
            format!("{}\n", grid.join("\n")),
        )
        .unwrap();
    }

    fn paint(app: &mut App, width: u16, height: u16) -> Vec<String> {
        let buffer = paint_buffer(app, width, height);
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buffer[(x, y)].symbol().to_string())
                    .collect()
            })
            .collect()
    }

    fn paint_buffer(app: &mut App, width: u16, height: u16) -> Buffer {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).expect("test terminal");
        terminal.draw(|frame| app.render(frame)).expect("draw");
        terminal.backend().buffer().clone()
    }

    fn column_of(buffer: &Buffer, y: u16, token: &str) -> u16 {
        let width = buffer.area.width;
        let row: String = (0..width)
            .map(|x| buffer[(x, y)].symbol().to_string())
            .collect();
        let byte = row
            .find(token)
            .unwrap_or_else(|| panic!("missing {token} in {row}"));
        row[..byte].chars().count() as u16
    }

    fn cell_of<'a>(buffer: &'a Buffer, y: u16, token: &str) -> &'a Cell {
        let x = column_of(buffer, y, token);
        &buffer[(x, y)]
    }

    fn assert_bar_color(buffer: &Buffer, y: u16, color: Color) {
        let width = buffer.area.width;
        let mut saw = false;
        for x in 0..width {
            let cell = &buffer[(x, y)];
            if cell.symbol() == "█" || cell.symbol() == "░" {
                assert_eq!(cell.fg, color, "bar x={x} symbol={}", cell.symbol());
                assert!(
                    cell.modifier.contains(Modifier::BOLD),
                    "bar x={x} should be bold"
                );
                saw = true;
            }
        }
        assert!(saw, "row {y} has no meter bar");
    }

    fn status_content(grid: &[String]) -> Vec<String> {
        let start = grid
            .iter()
            .position(|row| row.contains(" Status "))
            .expect("status box");
        let mut rows = Vec::new();
        for row in grid.iter().skip(start + 1) {
            if row.contains('─') {
                break;
            }
            rows.push(row.clone());
        }
        rows
    }

    fn inner_text(row: &str) -> String {
        let chars: Vec<char> = row.chars().collect();
        if chars.len() < 2 {
            return String::new();
        }
        chars[1..chars.len() - 1].iter().collect()
    }

    fn header_slot(row: &str) -> String {
        let inner = inner_text(row);
        let count = inner.chars().count();
        inner.chars().skip(count.saturating_sub(22)).collect()
    }

    fn expected_slot(word: &str, clock: &str, muted: bool) -> String {
        let raw = if muted {
            format!("  {word} {clock}  MIC MUTED")
        } else {
            format!("  {word} {clock}")
        };
        format!("{raw:<22}")
    }

    fn level_bar(percent: u16, columns: usize) -> String {
        let filled = ((columns * percent as usize) + 50) / 100;
        let filled = filled.min(columns);
        format!("{}{}", "█".repeat(filled), "░".repeat(columns - filled))
    }

    fn meter_line(width: u16, name: &str, value: &str, percent: u16, note: &str) -> String {
        let columns = if width == 80 { 32 } else { 64 };
        format!(
            " {name:<4}  {value:<8} {}  {note}",
            level_bar(percent, columns)
        )
    }

    fn assert_padded_line(row: &str, text: &str) {
        let inner = inner_text(row);
        assert!(
            inner.starts_with(text),
            "expected line to start with {text:?}\nrow {row}"
        );
        let rest: String = inner.chars().skip(text.chars().count()).collect();
        assert!(
            rest.chars().all(|ch| ch == ' '),
            "unexpected trailing glyphs {rest:?} after {text:?}\nrow {row}"
        );
    }

    fn system_level(level_db: Option<f32>) -> SystemEvent {
        SystemEvent {
            event_type: "level".to_string(),
            path: None,
            elapsed_seconds: None,
            level_db,
            message: None,
            text: None,
            volatile: None,
        }
    }

    fn mic_level(level_db: Option<f32>) -> MicEvent {
        MicEvent {
            event_type: "level".to_string(),
            path: None,
            elapsed_seconds: None,
            level_db,
            message: None,
            device_name: None,
            device_id: None,
            text: None,
            volatile: None,
            revision: None,
        }
    }

    #[test]
    fn pinned_header_reserves_last_22_columns() {
        for (width, height) in PINNED_SIZES {
            let mut idle = pinned_app();
            idle.state = CaptureState::Ready;
            idle.accumulated = Duration::ZERO;
            let grid = paint(&mut idle, width, height);
            assert_eq!(grid.len(), height as usize);
            assert_eq!(grid[1].chars().count(), width as usize);
            assert_eq!(
                header_slot(&grid[1]),
                expected_slot("READY", "00:00", false)
            );
            assert!(grid[1].contains(env!("CARGO_PKG_VERSION")));
            assert!(!grid[1].contains("Local meeting memory"), "{}", grid[1]);
            assert!(!grid[1].contains("consent"), "{}", grid[1]);
            assert!(!grid[1].contains("next:"), "{}", grid[1]);
            assert!(!grid[1].contains("audio:"), "{}", grid[1]);

            let mut recording = pinned_app();
            recording.state = CaptureState::Recording;
            recording.accumulated = Duration::from_secs(12 * 60 + 4);
            let _tx = attach_recorders(&mut recording);
            let grid = paint(&mut recording, width, height);
            assert_eq!(header_slot(&grid[1]), expected_slot("REC", "12:04", false));
            assert!(!grid[1].contains("MIC MUTED"), "{}", grid[1]);

            let mut muted = pinned_app();
            muted.state = CaptureState::Recording;
            muted.accumulated = Duration::from_secs(12 * 60 + 4);
            muted.mic_muted = true;
            muted.title = "Weekly design sync and a much longer title that used to cover the badge"
                .to_string();
            let _tx = attach_recorders(&mut muted);
            let grid = paint(&mut muted, width, height);
            let slot = header_slot(&grid[1]);
            assert_eq!(slot, expected_slot("REC", "12:04", true), "{slot}");
            assert!(slot.contains("MIC MUTED"));
            assert_eq!(slot.chars().count(), 22);
            assert!(!inner_text(&grid[1]).contains("consent"));

            let mut ended = pinned_app();
            ended.state = CaptureState::Ended;
            ended.accumulated = Duration::from_secs(12 * 60 + 34);
            let grid = paint(&mut ended, width, height);
            assert_eq!(
                header_slot(&grid[1]),
                expected_slot("ENDED", "12:34", false)
            );
        }
    }

    #[test]
    fn pinned_levels_show_percent_bar_and_word() {
        for (width, height) in PINNED_SIZES {
            let mut idle = pinned_app();
            idle.state = CaptureState::Ready;
            let grid = paint(&mut idle, width, height);
            assert_padded_line(
                &grid[4],
                &meter_line(width, "Mic", "idle", 0, "not recording"),
            );
            assert_padded_line(
                &grid[5],
                &meter_line(width, "Call", "idle", 0, "not recording"),
            );

            let mut recording = pinned_app();
            recording.state = CaptureState::Recording;
            recording.accumulated = Duration::from_secs(12 * 60 + 4);
            recording.mic_level_db = Some(-18.0);
            recording.mic_level_percent = db_to_percent(-18.0);
            recording.call_level_db = Some(-24.0);
            recording.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut recording);
            let grid = paint(&mut recording, width, height);
            assert_padded_line(&grid[4], &meter_line(width, "Mic", "70%", 70, "live"));
            assert_padded_line(&grid[5], &meter_line(width, "Call", "60%", 60, "live"));
            assert!(
                !grid[4].contains("dB") && !grid[4].contains('-'),
                "mic meter must show a percent, not a negative dB: {}",
                grid[4]
            );
            assert!(
                !grid[5].contains("dB") && !grid[5].contains('-'),
                "call meter must show a percent, not a negative dB: {}",
                grid[5]
            );

            let mut muted = pinned_app();
            muted.state = CaptureState::Recording;
            muted.mic_muted = true;
            muted.mic_level_db = Some(f32::NEG_INFINITY);
            muted.call_level_db = Some(-24.0);
            muted.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut muted);
            let grid = paint(&mut muted, width, height);
            assert_padded_line(
                &grid[4],
                &meter_line(width, "Mic", "muted", 0, "Recall only"),
            );
            assert_padded_line(&grid[5], &meter_line(width, "Call", "60%", 60, "live"));

            let mut ended = pinned_app();
            ended.state = CaptureState::Ended;
            let grid = paint(&mut ended, width, height);
            assert_padded_line(
                &grid[4],
                &meter_line(width, "Mic", "saved", 0, "take ended"),
            );
            assert_padded_line(
                &grid[5],
                &meter_line(width, "Call", "idle", 0, "take ended"),
            );
        }
    }

    #[test]
    fn pinned_null_call_level_after_minus_12_db_draws_silence() {
        let mut problems = Vec::new();
        for (width, height) in PINNED_SIZES {
            let mut app = pinned_app();
            app.state = CaptureState::Recording;
            app.accumulated = Duration::from_secs(12 * 60 + 4);
            app.take_index = 1;
            let (mic, mic_tx) = MicRecorder::harness();
            let (call, call_tx) = SystemRecorder::harness();
            app.mic_recorder = Some(mic);
            app.system_recorder = Some(call);
            mic_tx.send(mic_level(Some(-18.0))).unwrap();
            app.process_mic_events();
            call_tx.send(system_level(Some(-12.0))).unwrap();
            app.process_system_events();

            let after_level = paint(&mut app, width, height);
            let call_row = &after_level[5];
            if !call_row.contains("80%")
                || call_row.contains("dB")
                || call_row.contains("-12")
                || !call_row.contains('█')
            {
                problems.push(format!(
                    "{width}x{height} after -12 dB still lacks a percent bar: {call_row} db={:?}",
                    app.call_level_db
                ));
            }

            call_tx.send(system_level(None)).unwrap();
            app.process_system_events();
            let after_null = paint(&mut app, width, height);
            let call_row = &after_null[5];
            let status = &after_null[8];
            let silent = meter_line(width, "Call", "silent", 0, "no level");
            let inner = inner_text(call_row);
            if !inner.starts_with(&silent)
                || call_row.contains("-12")
                || call_row.contains("80%")
                || call_row.contains('█')
                || app.call_level_db.is_some()
            {
                problems.push(format!(
                    "{width}x{height} null levelDb left a stale call meter: {call_row} db={:?}",
                    app.call_level_db
                ));
            }
            if !status.contains("call silent") || status.contains("Call active") {
                problems.push(format!(
                    "{width}x{height} status still treats a silent call as active: {status}"
                ));
            }
        }
        assert!(problems.is_empty(), "{}", problems.join("\n"));
    }

    #[test]
    fn pinned_status_and_footer_follow_the_state() {
        for (width, height) in PINNED_SIZES {
            let footer = (height - 2) as usize;
            let decisions = (height - 5) as usize;

            let mut idle = pinned_app();
            idle.state = CaptureState::Ready;
            idle.session_path = None;
            let grid = paint(&mut idle, width, height);
            dump_frame(&format!("{width}x{height}-idle.txt"), &grid);
            assert_padded_line(&grid[8], " Ready · mic idle · call idle · consent noted");
            assert_padded_line(&grid[decisions], " No session yet. Enter starts the take.");
            assert_padded_line(&grid[footer], " Enter  start     c  consent     q  quit");
            assert!(
                !grid[footer].contains("start/end/continue"),
                "{}",
                grid[footer]
            );
            assert!(!grid[footer].contains("Recording mic"), "{}", grid[footer]);
            assert!(!grid[8].contains("Call active"), "{}", grid[8]);

            let mut recording = pinned_app();
            recording.state = CaptureState::Recording;
            recording.accumulated = Duration::from_secs(12 * 60 + 4);
            recording.take_index = 1;
            recording.mic_level_db = Some(-18.0);
            recording.mic_level_percent = db_to_percent(-18.0);
            recording.call_level_db = Some(-24.0);
            recording.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut recording);
            let grid = paint(&mut recording, width, height);
            dump_frame(&format!("{width}x{height}-recording.txt"), &grid);
            assert_padded_line(&grid[8], " Recording · mic live 70% · call live 60%");
            assert_padded_line(
                &grid[decisions],
                " Writing audio/mic-001.m4a and audio/call-001.m4a.",
            );
            assert_padded_line(
                &grid[footer],
                " Enter  end     Space  mute     n  note     q  quit",
            );
            assert!(!grid[footer].contains("Recording mic"), "{}", grid[footer]);
            assert!(!grid[8].contains("Call active"), "{}", grid[8]);

            let mut muted = pinned_app();
            muted.state = CaptureState::Recording;
            muted.accumulated = Duration::from_secs(12 * 60 + 4);
            muted.mic_muted = true;
            muted.call_level_db = Some(-24.0);
            muted.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut muted);
            let grid = paint(&mut muted, width, height);
            dump_frame(&format!("{width}x{height}-muted.txt"), &grid);
            assert_padded_line(
                &grid[8],
                " Recording · MIC MUTED for Recall · call live 60% · not muted in Zoom",
            );
            assert_padded_line(
                &grid[decisions],
                " Mic file is silence. Call file is still recording.",
            );
            assert_padded_line(&grid[footer], " Space  unmute     Enter  end     q  quit");

            let mut silent = pinned_app();
            silent.state = CaptureState::Recording;
            silent.accumulated = Duration::from_secs(12 * 60 + 4);
            silent.mic_level_db = Some(-18.0);
            silent.mic_level_percent = db_to_percent(-18.0);
            silent.call_level_db = None;
            let _tx = attach_recorders(&mut silent);
            let grid = paint(&mut silent, width, height);
            dump_frame(&format!("{width}x{height}-call-silent.txt"), &grid);
            assert_padded_line(
                &grid[8],
                " Recording · mic live 70% · call silent · meter cleared",
            );
            assert!(!grid[8].contains("Call active"), "{}", grid[8]);
            assert_padded_line(&grid[decisions], " Call is silent. Mic is still recording.");
            assert_padded_line(
                &grid[footer],
                " Enter  end     Space  mute     n  note     q  quit",
            );

            let mut ended = pinned_app();
            ended.state = CaptureState::Ended;
            ended.accumulated = Duration::from_secs(12 * 60 + 34);
            ended.transcription_status = TranscriptionStatus::queued();
            let grid = paint(&mut ended, width, height);
            dump_frame(&format!("{width}x{height}-take-ended.txt"), &grid);
            assert_padded_line(
                &grid[8],
                " Take ended 12:34 · finalizing transcript · next take appends",
            );
            assert_padded_line(
                &grid[decisions],
                " Audio finalized. Enter records another take in this session.",
            );
            assert_padded_line(
                &grid[footer],
                " Enter  continue     s  append/new     q  quit",
            );
            assert!(
                !grid[footer].contains("start/end/continue"),
                "{}",
                grid[footer]
            );
        }
    }

    #[test]
    fn muted_without_a_call_recorder_does_not_claim_the_call_file_is_recording() {
        let mut app = pinned_app();
        app.state = CaptureState::Recording;
        app.mic_muted = true;
        app.system_recorder = None;
        app.system_capture_failed = true;
        let (mic, _mic_tx) = MicRecorder::harness();
        app.mic_recorder = Some(mic);

        let line = app.now_line();
        assert!(
            !line.to_ascii_lowercase().contains("call file"),
            "mute with no call recorder must not say a call file is recording: {line}"
        );
        assert!(
            !line.contains("call-"),
            "mute with no call recorder must not name a call segment: {line}"
        );

        app.mic_muted = false;
        let writing = app.now_line();
        assert!(
            !writing.contains("call-"),
            "a missing call helper must not be named as a call file: {writing}"
        );
        assert!(
            writing.contains("mic-001.m4a"),
            "the mic file that is actually open should still be named: {writing}"
        );
    }

    fn dashboard_press(app: &mut App, code: KeyCode) -> bool {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
            .expect("key")
    }

    #[test]
    fn quiet_mode_starts_off_and_z_toggles_without_colliding() {
        let mut app = pinned_app();
        assert!(!app.quiet_mode);
        app.state = CaptureState::Recording;
        app.live_transcript_enabled = true;
        app.live_transcript_visible = true;
        app.live_scroll = 0;
        app.consent_noted = true;
        app.append_next = true;
        app.keep_audio = true;
        app.auto_analyze = false;
        app.mic_muted = false;
        app.agent = Some("claude".to_string());

        assert!(!dashboard_press(&mut app, KeyCode::Up));
        assert_eq!(app.live_scroll, 1);
        assert!(!app.quiet_mode, "scroll keys must not toggle quiet mode");

        let before_flags = (
            app.consent_noted,
            app.append_next,
            app.keep_audio,
            app.auto_analyze,
            app.mic_muted,
            app.live_transcript_visible,
            app.note_draft.is_some(),
        );
        let before_rest = (
            app.markers.len(),
            app.agent.clone(),
            app.pending_chat.clone(),
            app.toast.clone(),
            app.live_scroll,
        );
        assert!(!dashboard_press(&mut app, KeyCode::Char('z')));
        assert!(app.quiet_mode);
        assert!(matches!(app.state, CaptureState::Recording));
        assert_eq!(
            (
                app.consent_noted,
                app.append_next,
                app.keep_audio,
                app.auto_analyze,
                app.mic_muted,
                app.live_transcript_visible,
                app.note_draft.is_some(),
            ),
            before_flags,
            "z must not run another dashboard or live-transcript command"
        );
        assert_eq!(
            (
                app.markers.len(),
                app.agent.clone(),
                app.pending_chat.clone(),
                app.toast.clone(),
                app.live_scroll,
            ),
            before_rest,
            "z must not run another dashboard or live-transcript command"
        );
        assert!(!dashboard_press(&mut app, KeyCode::Char('z')));
        assert!(!app.quiet_mode);

        app.state = CaptureState::Ready;
        assert!(!dashboard_press(&mut app, KeyCode::Char('z')));
        assert!(app.quiet_mode, "z toggles on the ready dashboard");
        app.state = CaptureState::Ended;
        assert!(!dashboard_press(&mut app, KeyCode::Char('z')));
        assert!(!app.quiet_mode, "z toggles on the ended dashboard");

        app.handle_key(KeyEvent::new(KeyCode::Char('z'), KeyModifiers::SHIFT))
            .unwrap();
        assert!(
            !app.quiet_mode,
            "Shift+z is Z, which is not the quiet-mode key"
        );

        app.quiet_mode = true;
        app.state = CaptureState::Ready;
        app.mic_muted = false;
        assert_eq!(
            app.footer_keys(),
            " Enter  start     c  consent     q  quit"
        );
        app.state = CaptureState::Recording;
        app.mic_muted = false;
        assert_eq!(
            app.footer_keys(),
            " Enter  end     Space  mute     n  note     q  quit"
        );
        app.mic_muted = true;
        assert_eq!(
            app.footer_keys(),
            " Space  unmute     Enter  end     q  quit"
        );
        app.state = CaptureState::Ended;
        app.mic_muted = false;
        assert_eq!(
            app.footer_keys(),
            " Enter  continue     s  append/new     q  quit"
        );
    }

    #[test]
    fn z_types_into_an_open_note_and_does_not_toggle_quiet_mode() {
        let (storage, session_path) = note_session("quiet-note-z");
        let mut app = test_app(session_path);
        app.start_manual_note();
        assert!(!app.quiet_mode);
        assert!(!dashboard_press(&mut app, KeyCode::Char('z')));
        assert!(!app.quiet_mode);
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "z");
        assert!(!dashboard_press(&mut app, KeyCode::Char('z')));
        assert_eq!(app.note_draft.as_ref().unwrap().caption(), "zz");
        let _ = fs::remove_dir_all(storage);
    }

    #[test]
    fn quiet_mode_steadies_meters_drops_db_and_keeps_the_pinned_header() {
        for (width, height) in PINNED_SIZES {
            let footer = (height - 2) as usize;
            let decisions = (height - 5) as usize;

            let mut recording = pinned_app();
            recording.state = CaptureState::Recording;
            recording.accumulated = Duration::from_secs(12 * 60 + 4);
            recording.take_index = 1;
            recording.mic_level_db = Some(-18.0);
            recording.mic_level_percent = db_to_percent(-18.0);
            recording.call_level_db = Some(-24.0);
            recording.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut recording);

            let loud = paint(&mut recording, width, height);
            assert!(loud[4].contains("70%"), "{}", loud[4]);
            assert!(
                !loud[4].contains("dB") && !loud[4].contains('-'),
                "{}",
                loud[4]
            );
            assert!(loud[4].contains('█'), "{}", loud[4]);
            assert!(!dashboard_press(&mut recording, KeyCode::Char('z')));
            assert!(recording.quiet_mode);

            recording.mic_level_db = Some(-6.0);
            recording.mic_level_percent = db_to_percent(-6.0);
            recording.call_level_db = Some(-3.0);
            recording.call_level_percent = db_to_percent(-3.0);
            let quiet = paint(&mut recording, width, height);
            assert_padded_line(&quiet[4], &meter_line(width, "Mic", "live", 0, "live"));
            assert_padded_line(&quiet[5], &meter_line(width, "Call", "live", 0, "live"));
            assert!(
                !quiet[4].contains("dB") && !quiet[4].contains('█'),
                "{}",
                quiet[4]
            );
            assert!(
                !quiet[5].contains("dB") && !quiet[5].contains('█'),
                "{}",
                quiet[5]
            );
            assert!(quiet[4].contains('░') && quiet[5].contains('░'));
            assert_padded_line(&quiet[8], " Recording · mic live · call live · quiet");
            assert!(!quiet[8].contains("dB"), "{}", quiet[8]);
            assert_eq!(header_slot(&quiet[1]), expected_slot("REC", "12:04", false));
            assert_padded_line(
                &quiet[footer],
                " Enter  end     Space  mute     n  note     q  quit",
            );
            assert_padded_line(
                &quiet[decisions],
                " Writing audio/mic-001.m4a and audio/call-001.m4a.",
            );

            recording.mic_level_db = Some(-30.0);
            recording.mic_level_percent = db_to_percent(-30.0);
            let held = paint(&mut recording, width, height);
            assert_eq!(
                held[4], quiet[4],
                "a new dB must not move the quiet mic row"
            );
            assert_eq!(
                held[8], quiet[8],
                "a new dB must not change the quiet status"
            );

            let mut silent = pinned_app();
            silent.state = CaptureState::Recording;
            silent.quiet_mode = true;
            silent.accumulated = Duration::from_secs(12 * 60 + 4);
            let (mic, mic_tx) = MicRecorder::harness();
            let (call, call_tx) = SystemRecorder::harness();
            silent.mic_recorder = Some(mic);
            silent.system_recorder = Some(call);
            mic_tx.send(mic_level(Some(-18.0))).unwrap();
            silent.process_mic_events();
            call_tx.send(system_level(Some(-12.0))).unwrap();
            silent.process_system_events();
            call_tx.send(system_level(None)).unwrap();
            silent.process_system_events();
            mic_tx.send(mic_level(None)).unwrap();
            silent.process_mic_events();
            let grid = paint(&mut silent, width, height);
            assert_padded_line(&grid[4], &meter_line(width, "Mic", "silent", 0, "no level"));
            assert_padded_line(
                &grid[5],
                &meter_line(width, "Call", "silent", 0, "no level"),
            );
            assert!(
                !grid[4].contains("-18") && !grid[5].contains("-12"),
                "{grid:?}"
            );
            assert!(!grid[4].contains('█') && !grid[5].contains('█'));
            assert_padded_line(
                &grid[8],
                " Recording · mic silent · call silent · meter cleared · quiet",
            );

            let mut warned = pinned_app();
            warned.state = CaptureState::Recording;
            warned.quiet_mode = true;
            warned.mic_capture_warning = Some("no samples".to_string());
            warned.call_level_db = Some(-24.0);
            warned.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut warned);
            let grid = paint(&mut warned, width, height);
            assert_padded_line(
                &grid[8],
                " Recording · mic warning: no samples · call live · quiet",
            );
            assert!(!grid[8].contains("dB"), "{}", grid[8]);

            let mut call_warned = pinned_app();
            call_warned.state = CaptureState::Recording;
            call_warned.quiet_mode = true;
            call_warned.mic_level_db = Some(-18.0);
            call_warned.mic_level_percent = db_to_percent(-18.0);
            call_warned.system_capture_warning = Some("no samples".to_string());
            let _tx = attach_recorders(&mut call_warned);
            let grid = paint(&mut call_warned, width, height);
            assert_padded_line(
                &grid[8],
                " Recording · mic live · call warning: no samples · quiet",
            );
            assert!(!grid[8].contains("dB"), "{}", grid[8]);

            let mut alarm = pinned_app();
            alarm.state = CaptureState::Recording;
            alarm.quiet_mode = true;
            alarm.toast = "Mic capture stopped".to_string();
            alarm.mic_level_db = Some(-18.0);
            alarm.mic_level_percent = db_to_percent(-18.0);
            alarm.call_level_db = Some(-24.0);
            alarm.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut alarm);
            let grid = paint(&mut alarm, width, height);
            assert_padded_line(&grid[8], " Mic capture stopped");
            assert!(!grid[8].contains("quiet"), "{}", grid[8]);
            assert!(!grid[8].contains("dB"), "{}", grid[8]);

            let mut muted = pinned_app();
            muted.state = CaptureState::Recording;
            muted.quiet_mode = true;
            muted.mic_muted = true;
            muted.accumulated = Duration::from_secs(12 * 60 + 4);
            muted.call_level_db = Some(-24.0);
            muted.call_level_percent = db_to_percent(-24.0);
            muted.title = "Weekly design sync and a much longer title that used to cover the badge"
                .to_string();
            let _tx = attach_recorders(&mut muted);
            let grid = paint(&mut muted, width, height);
            let slot = header_slot(&grid[1]);
            assert_eq!(slot, "  REC 12:04  MIC MUTED");
            assert_eq!(slot.chars().count(), 22, "{slot}");
            assert_eq!(slot, expected_slot("REC", "12:04", true));
            assert_padded_line(
                &grid[4],
                &meter_line(width, "Mic", "muted", 0, "Recall only"),
            );
            assert_padded_line(&grid[5], &meter_line(width, "Call", "live", 0, "live"));
            assert!(
                !grid[5].contains("dB") && !grid[5].contains('█'),
                "{}",
                grid[5]
            );
            assert_padded_line(
                &grid[8],
                " Recording · MIC MUTED for Recall · call live · not muted in Zoom · quiet",
            );
            assert!(!grid[8].contains("dB"), "{}", grid[8]);
            assert_padded_line(&grid[footer], " Space  unmute     Enter  end     q  quit");
            assert_padded_line(
                &grid[decisions],
                " Mic file is silence. Call file is still recording.",
            );

            let mut ready = pinned_app();
            ready.state = CaptureState::Ready;
            ready.quiet_mode = true;
            ready.session_path = None;
            ready.accumulated = Duration::ZERO;
            let grid = paint(&mut ready, width, height);
            assert_padded_line(
                &grid[4],
                &meter_line(width, "Mic", "idle", 0, "not recording"),
            );
            assert_padded_line(
                &grid[5],
                &meter_line(width, "Call", "idle", 0, "not recording"),
            );
            assert_padded_line(
                &grid[8],
                " Ready · mic idle · call idle · consent noted · quiet",
            );
            assert_eq!(
                header_slot(&grid[1]),
                expected_slot("READY", "00:00", false)
            );
            assert_padded_line(&grid[footer], " Enter  start     c  consent     q  quit");

            let mut ended = pinned_app();
            ended.state = CaptureState::Ended;
            ended.quiet_mode = true;
            ended.accumulated = Duration::from_secs(12 * 60 + 34);
            ended.transcription_status = TranscriptionStatus::queued();
            let grid = paint(&mut ended, width, height);
            assert_padded_line(
                &grid[4],
                &meter_line(width, "Mic", "saved", 0, "take ended"),
            );
            assert_padded_line(
                &grid[5],
                &meter_line(width, "Call", "idle", 0, "take ended"),
            );
            assert_padded_line(
                &grid[8],
                " Take ended 12:34 · finalizing transcript · next take appends · quiet",
            );
            assert_eq!(
                header_slot(&grid[1]),
                expected_slot("ENDED", "12:34", false)
            );
            assert_padded_line(
                &grid[footer],
                " Enter  continue     s  append/new     q  quit",
            );
        }
    }

    fn bar_column(line: &str) -> Option<usize> {
        let byte = line.find('█').or_else(|| line.find('░'))?;
        Some(line[..byte].chars().count())
    }

    #[test]
    fn colored_meter_bars_and_footer_keycaps_keep_pinned_columns() {
        for (width, height) in PINNED_SIZES {
            let legacy = meter_line(width, "Mic", "-18 dB", 70, "live");
            let shown = meter_line(width, "Mic", "70%", 70, "live");

            let mut recording = pinned_app();
            recording.state = CaptureState::Recording;
            recording.accumulated = Duration::from_secs(12 * 60 + 4);
            recording.mic_level_db = Some(-18.0);
            recording.mic_level_percent = db_to_percent(-18.0);
            recording.call_level_db = Some(-24.0);
            recording.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut recording);
            let grid = paint(&mut recording, width, height);
            let buffer = paint_buffer(&mut recording, width, height);
            assert_bar_color(&buffer, 4, Color::Cyan);
            assert_bar_color(&buffer, 5, Color::Magenta);
            assert_eq!(
                bar_column(&grid[4]),
                bar_column(&legacy).map(|column| column + 1),
                "painted mic bar moved off the dB-era column\n{}",
                grid[4]
            );
            assert_padded_line(&grid[4], &shown);
            assert_padded_line(&grid[5], &meter_line(width, "Call", "60%", 60, "live"));
            assert_eq!(header_slot(&grid[1]), expected_slot("REC", "12:04", false));
            assert_eq!(header_slot(&grid[1]).chars().count(), 22);
            assert_eq!(cell_of(&buffer, 4, "Mic").fg, Color::Cyan);
            assert_eq!(cell_of(&buffer, 5, "Call").fg, Color::Magenta);
            assert_eq!(cell_of(&buffer, 7, "Status").fg, Color::Red);
            assert_eq!(cell_of(&buffer, 8, "Recording").fg, Color::Red);
            assert!(cell_of(&buffer, 8, "Recording")
                .modifier
                .contains(Modifier::BOLD));
            assert_eq!(cell_of(&buffer, 8, "mic").fg, Color::Cyan);
            assert_eq!(cell_of(&buffer, 8, "call").fg, Color::Magenta);
            assert_eq!(cell_of(&buffer, 8, "·").fg, Color::DarkGray);
            let footer = height - 2;
            assert_padded_line(
                &grid[footer as usize],
                " Enter  end     Space  mute     n  note     q  quit",
            );
            assert_eq!(cell_of(&buffer, footer, "Enter").fg, Color::Black);
            assert_eq!(cell_of(&buffer, footer, "Enter").bg, Color::Green);
            assert_eq!(cell_of(&buffer, footer, "Space").bg, Color::Yellow);
            let note_key = column_of(&buffer, footer, " n ") + 1;
            assert_eq!(buffer[(note_key, footer)].bg, Color::Blue);
            assert_eq!(cell_of(&buffer, footer, "q").bg, Color::Gray);

            let mut muted = pinned_app();
            muted.state = CaptureState::Recording;
            muted.mic_muted = true;
            muted.accumulated = Duration::from_secs(12 * 60 + 4);
            muted.call_level_db = Some(-24.0);
            muted.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut muted);
            let grid = paint(&mut muted, width, height);
            let buffer = paint_buffer(&mut muted, width, height);
            assert_padded_line(
                &grid[4],
                &meter_line(width, "Mic", "muted", 0, "Recall only"),
            );
            assert_eq!(header_slot(&grid[1]).chars().count(), 22);
            assert_bar_color(&buffer, 4, Color::Yellow);
            assert_bar_color(&buffer, 5, Color::Magenta);
            assert_eq!(cell_of(&buffer, 8, "MIC").fg, Color::Yellow);
            assert_padded_line(
                &grid[footer as usize],
                " Space  unmute     Enter  end     q  quit",
            );
            assert_eq!(cell_of(&buffer, footer, "Space").bg, Color::Yellow);
            assert_eq!(cell_of(&buffer, footer, "Enter").bg, Color::Green);

            let mut warned = pinned_app();
            warned.state = CaptureState::Recording;
            warned.mic_capture_warning = Some("no samples".to_string());
            warned.mic_level_db = Some(-18.0);
            warned.mic_level_percent = db_to_percent(-18.0);
            warned.call_level_db = Some(-24.0);
            warned.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut warned);
            let buffer = paint_buffer(&mut warned, width, height);
            assert_bar_color(&buffer, 4, Color::Yellow);
            assert_bar_color(&buffer, 5, Color::Magenta);
            assert_eq!(cell_of(&buffer, 8, "warning").fg, Color::Yellow);
        }

        let mut ready = pinned_app();
        ready.state = CaptureState::Ready;
        ready.session_path = None;
        let buffer = paint_buffer(&mut ready, 80, 24);
        assert_eq!(cell_of(&buffer, 22, "Enter").bg, Color::Green);
        assert_eq!(cell_of(&buffer, 22, "c").bg, Color::Cyan);
        assert_eq!(cell_of(&buffer, 22, "q").bg, Color::Gray);
        assert_eq!(cell_of(&buffer, 7, "Status").fg, Color::Cyan);

        let mut ended = pinned_app();
        ended.state = CaptureState::Ended;
        let buffer = paint_buffer(&mut ended, 80, 24);
        assert_eq!(cell_of(&buffer, 22, "Enter").bg, Color::Green);
        assert_eq!(cell_of(&buffer, 22, "s").bg, Color::Cyan);
        assert_eq!(cell_of(&buffer, 22, "q").bg, Color::Gray);
        assert_eq!(cell_of(&buffer, 7, "Status").fg, Color::Green);

        let mut warned_ended = pinned_app();
        warned_ended.state = CaptureState::Ended;
        warned_ended.mic_capture_warning = Some("no samples".to_string());
        warned_ended.system_capture_warning = Some("no samples".to_string());
        let buffer = paint_buffer(&mut warned_ended, 80, 24);
        assert_bar_color(&buffer, 4, Color::Cyan);
        assert_bar_color(&buffer, 5, Color::Magenta);
    }

    #[test]
    fn meter_readout_is_percent_and_quiet_mode_stays_static() {
        for (width, height) in PINNED_SIZES {
            assert_eq!(db_to_percent(-18.1), 70);
            assert_eq!(db_to_percent(-18.0), 70);
            assert_eq!(db_to_percent(0.0), 100);
            assert_eq!(db_to_percent(f32::NEG_INFINITY), 0);
            let db = -18.1_f32;
            let percent = db_to_percent(db);
            let shown = format!("{percent}%");
            let legacy = meter_line(width, "Mic", "-18.1 dB", percent, "live");

            let mut recording = pinned_app();
            recording.state = CaptureState::Recording;
            recording.accumulated = Duration::from_secs(12 * 60 + 4);
            recording.take_index = 1;
            recording.mic_level_db = Some(db);
            recording.mic_level_percent = percent;
            recording.call_level_db = Some(-24.0);
            recording.call_level_percent = db_to_percent(-24.0);
            let _tx = attach_recorders(&mut recording);
            let grid = paint(&mut recording, width, height);
            assert_eq!(
                bar_column(&grid[4]),
                bar_column(&legacy).map(|column| column + 1),
                "painted mic bar moved off the dB-era column\n{}",
                grid[4]
            );
            assert_padded_line(&grid[4], &meter_line(width, "Mic", &shown, percent, "live"));
            assert!(
                !grid[4].contains("dB") && !grid[4].contains("-18"),
                "{}",
                grid[4]
            );
            assert!(
                !grid[5].contains("dB") && !grid[5].contains('-'),
                "{}",
                grid[5]
            );
            assert!(grid[8].contains(&shown), "{}", grid[8]);
            assert!(
                !grid[8].contains("dB") && !grid[8].contains("-18"),
                "{}",
                grid[8]
            );
            assert_padded_line(
                &grid[8],
                &format!(" Recording · mic live {shown} · call live 60%"),
            );

            assert!(!dashboard_press(&mut recording, KeyCode::Char('z')));
            recording.mic_level_db = Some(-6.0);
            recording.mic_level_percent = db_to_percent(-6.0);
            recording.call_level_db = Some(-3.0);
            recording.call_level_percent = db_to_percent(-3.0);
            let quiet = paint(&mut recording, width, height);
            assert_padded_line(&quiet[4], &meter_line(width, "Mic", "live", 0, "live"));
            assert_padded_line(&quiet[5], &meter_line(width, "Call", "live", 0, "live"));
            assert!(
                !quiet[4].contains('%') && !quiet[4].contains("dB") && !quiet[4].contains('█'),
                "{}",
                quiet[4]
            );
            assert!(
                !quiet[5].contains('%') && !quiet[5].contains("dB") && !quiet[5].contains('█'),
                "{}",
                quiet[5]
            );
            assert_padded_line(&quiet[8], " Recording · mic live · call live · quiet");
            assert!(
                !quiet[8].contains('%') && !quiet[8].contains("dB"),
                "{}",
                quiet[8]
            );
            assert_eq!(header_slot(&quiet[1]), expected_slot("REC", "12:04", false));

            recording.mic_level_db = Some(-30.0);
            recording.mic_level_percent = db_to_percent(-30.0);
            let held = paint(&mut recording, width, height);
            assert_eq!(held[4], quiet[4], "quiet mic row must stay put");
            assert_eq!(held[5], quiet[5], "quiet call row must stay put");
            assert_eq!(held[8], quiet[8], "quiet status must stay put");

            let mut full = pinned_app();
            full.state = CaptureState::Recording;
            full.mic_level_db = Some(0.0);
            full.mic_level_percent = db_to_percent(0.0);
            full.call_level_db = Some(-60.0);
            let _tx = attach_recorders(&mut full);
            let grid = paint(&mut full, width, height);
            assert_padded_line(&grid[4], &meter_line(width, "Mic", "100%", 100, "live"));
            assert_eq!(
                bar_column(&grid[4]),
                bar_column(&meter_line(width, "Mic", "-18.1 dB", 100, "live"))
                    .map(|column| column + 1),
                "full-scale bar moved off the dB-era column\n{}",
                grid[4]
            );
            assert_padded_line(
                &grid[5],
                &meter_line(width, "Call", "silent", 0, "no level"),
            );
            assert!(!grid[4].contains("dB") && !grid[5].contains("dB"));

            let mut floor = pinned_app();
            floor.state = CaptureState::Recording;
            floor.mic_level_db = Some(-59.9);
            floor.mic_level_percent = db_to_percent(-59.9);
            assert_eq!(floor.mic_level_percent, 0);
            let _tx = attach_recorders(&mut floor);
            let grid = paint(&mut floor, width, height);
            assert!(grid[4].contains("1%"), "{}", grid[4]);
            assert!(!grid[4].contains("0%"), "{}", grid[4]);
            assert_padded_line(
                &grid[8],
                " Recording · mic live 1% · call silent · meter cleared",
            );
        }
    }

    #[test]
    fn long_ended_failure_status_is_not_truncated() {
        let failure = "Analysis failed: grok exited with status 1: Error: Not signed in. Run: grok auth login, then start the take again. Notes were not written.";
        let tail = "Notes were not written.";

        for (width, height) in PINNED_SIZES {
            let mut ended = pinned_app();
            ended.state = CaptureState::Ended;
            ended.accumulated = Duration::from_secs(12 * 60 + 34);
            ended.toast = failure.to_string();
            let grid = paint(&mut ended, width, height);
            let rows = status_content(&grid);
            let body: String = rows.iter().map(|row| inner_text(row)).collect();
            assert!(
                rows.len() >= 2,
                "{width}x{height} status stayed one line: {rows:?}"
            );
            assert!(
                body.contains(tail) && body.contains("Run:") && body.contains("Not signed in"),
                "{width}x{height} clipped the failure:\n{body}"
            );
            assert!(grid[7].contains(" Status "), "{}", grid[7]);
            assert!(grid[4].contains("Mic") && grid[5].contains("Call"));
            assert_eq!(
                header_slot(&grid[1]),
                expected_slot("ENDED", "12:34", false)
            );
            assert_padded_line(
                &grid[(height - 2) as usize],
                " Enter  continue     s  append/new     q  quit",
            );
            let buffer = paint_buffer(&mut ended, width, height);
            assert_eq!(cell_of(&buffer, 7, "Status").fg, Color::Red);
            assert_eq!(cell_of(&buffer, 8, "Analysis").fg, Color::Red);

            let mut recording = pinned_app();
            recording.state = CaptureState::Recording;
            recording.accumulated = Duration::from_secs(12 * 60 + 4);
            recording.toast = failure.to_string();
            let _tx = attach_recorders(&mut recording);
            let grid = paint(&mut recording, width, height);
            let rows = status_content(&grid);
            assert_eq!(
                rows.len(),
                1,
                "{width}x{height} recording status box grew: {rows:?}"
            );
            assert!(grid[4].contains("Mic") && grid[5].contains("Call"));
            assert_eq!(header_slot(&grid[1]), expected_slot("REC", "12:04", false));
            assert_padded_line(
                &grid[(height - 2) as usize],
                " Enter  end     Space  mute     n  note     q  quit",
            );

            let mut ready = pinned_app();
            ready.state = CaptureState::Ready;
            ready.session_path = None;
            ready.accumulated = Duration::ZERO;
            ready.toast = failure.to_string();
            let grid = paint(&mut ready, width, height);
            assert_eq!(
                status_content(&grid).len(),
                1,
                "{width}x{height} ready status box grew"
            );
            assert_eq!(
                header_slot(&grid[1]),
                expected_slot("READY", "00:00", false)
            );
            assert_padded_line(
                &grid[(height - 2) as usize],
                " Enter  start     c  consent     q  quit",
            );

            let mut broken = pinned_app();
            broken.state = CaptureState::Ended;
            broken.accumulated = Duration::from_secs(12 * 60 + 34);
            broken.toast = "Analysis failed: Not signed in.\nRun: grok auth login".to_string();
            let grid = paint(&mut broken, width, height);
            let body: String = status_content(&grid)
                .iter()
                .map(|row| inner_text(row))
                .collect();
            assert!(body.contains("Not signed in."), "{body}");
            assert!(body.contains("Run: grok auth login"), "{body}");
            assert!(!body.contains("in.Run"), "{body}");

            let mut long = pinned_app();
            long.state = CaptureState::Ended;
            long.accumulated = Duration::from_secs(12 * 60 + 34);
            let mut words = vec!["Analysis".to_string(), "failed:".to_string()];
            for n in 0..400 {
                words.push(format!("word{n}"));
            }
            words.push("GROKAUTHLOGIN".to_string());
            long.toast = words.join(" ");
            let grid = paint(&mut long, width, height);
            let screen = grid.join("\n");
            assert!(
                screen.contains("GROKAUTHLOGIN"),
                "{width}x{height} hid the failure tail:\n{screen}"
            );
            assert!(
                !screen.contains("word0"),
                "{width}x{height} kept the start of a long failure and clipped the tail"
            );
        }
    }
}
