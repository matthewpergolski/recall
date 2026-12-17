mod agent_launch;
mod analysis;
mod audio;
mod capture_sources;
mod citations;
mod config;
mod doctor_install;
mod loudness;
mod mic_recorder;
mod places;
mod session;
mod system_recorder;
mod terminal;
mod timeline;
mod transcription;
mod tui;
mod update;
mod update_progress;
mod update_repair;

#[cfg(test)]
mod prop_batch_extra;

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use agent_launch::{
    command_from_prepared, missing_program_message, program_is_available, resolved_program,
};
use analysis::{
    analyze, chat_launch_profile, known_agents, prepare_chat_command, AnalyzeOptions,
    AnalyzeTarget, DEFAULT_CHAT_PROMPT,
};
use audio::live_capture_block_reason;
use capture_sources::{detect_sources, probe_audio_tap};
use config::{config_path, RecallConfig};
use doctor_install::{
    existing_helpers, format_install_doctor_lines, recall_binaries_on_path, HistoryStatus,
    InstallDoctorInput, SourceDirStatus,
};
use session::{
    default_storage_dir, export_session, faded_text, holds_sessions, is_session_dir,
    latest_session, list_sessions, open_path, primary_document_path, resolve_timezone, resume_hint,
    session_from_arg, start_session, write_chat_context, ConsentMode, StartOptions,
};
use terminal::stdout_is_live;
use transcription::{
    find_parakeet_binary, format_bytes, format_model_download_label, parakeet_binary_doctor_level,
    parakeet_model_is_cached, probe_apple_speech_status, resolve_parakeet_cache_dir_for_options,
    resolve_parakeet_model_id, transcribe_with_progress, AppleSpeechDoctorStatus, DoctorCheckLevel,
    TrackSelection, TranscribeOptions, TranscribeTarget, TranscriptionEngine,
    TranscriptionProgress, APPLE_SPEECH_HINT, DEFAULT_PARAKEET_BIN, PARAKEET_INSTALL_HINT,
};
use tui::{ResumeTarget, TuiOptions};
use update::{update, UpdateOptions};
use update_repair::{classify_history, HistoryClass};

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn main() {
    let raw_args = env::args().skip(1).collect::<Vec<_>>();
    let (tui_defaults, args) = match parse_leading_tui_defaults(raw_args) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            eprintln!();
            print_help();
            std::process::exit(2);
        }
    };
    let mut args = args.into_iter();
    let command = args.next();

    match command.as_deref() {
        Some("start") => run_start(args.collect(), &tui_defaults),
        Some("list") => run_list(args.collect(), &tui_defaults),
        Some("places") => run_places(args.collect()),
        Some("show") => run_show(args.collect(), &tui_defaults),
        Some("open") => run_open(args.collect(), &tui_defaults),
        Some("export") => run_export(args.collect(), &tui_defaults),
        Some("sources") => run_sources(),
        Some("audio-tap-probe") => run_audio_tap_probe(),
        Some("transcribe") => run_transcribe(args.collect(), &tui_defaults),
        Some("analyze") => run_analyze(args.collect(), &tui_defaults),
        Some("chat") => run_chat(args.collect(), &tui_defaults),
        Some("agents") => run_agents(args.collect()),
        Some("update") => run_update(args.collect()),
        Some("resume") => run_resume(args.collect(), tui_defaults),
        Some("doctor") => print_doctor(),
        Some("spec") => print_spec_hint(),
        Some("-h") | Some("--help") | Some("help") => print_help(),
        Some("-V") | Some("--version") | Some("version") => println!("recall {VERSION}"),
        Some(other) => {
            eprintln!("Unknown command: {other}");
            eprintln!();
            print_help();
            std::process::exit(2);
        }
        None => {
            run_tui_with_options(tui_defaults);
        }
    }
}

fn print_help() {
    println!(
        r#"Recall {VERSION}

USAGE:
    recall                                Open the interactive Recall TUI
    recall --consent provided             Open TUI with consent already marked
    recall --title "Project sync"         Open TUI with a session title
    recall --resume                       Resume the latest session in the TUI
    recall --resume <session-id>          Resume a session by folder name or a unique part of it
    recall resume latest                  Same as --resume latest
    recall start --title "Design Sync"    Create a local session folder
    recall list                           List the sessions in this folder
    recall list --all                     List the sessions in every folder Recall has used
    recall places                         Show every sessions folder Recall has used
    recall places forget <path>           Drop a folder from that list (deletes no session)
    recall show latest                    Show the latest session path
    recall open latest                    Open the latest meeting document
    recall open latest --dir              Open the latest session folder
    recall export latest                  Build one portable Markdown export
    recall sources                        List detected app and microphone sources
    recall audio-tap-probe                Probe CoreAudio process-tap availability
    recall transcribe latest              Transcribe the newest session locally
    recall analyze latest --agent grok    Generate summary/actions with an agent
    recall chat latest --agent claude     Open interactive post-call chat for a session
    recall agents list                    List supported headless agent profiles
    recall update                         Safely update and reinstall Recall
    recall doctor                         Check local development prerequisites
    recall spec                           Show where the product spec lives

START OPTIONS:
    --title <title>                       Meeting title
    --consent <mode>                      provided, noted, verbal, written, policy, none
    --storage <path>                      Session storage directory

TRANSCRIBE OPTIONS:
    recall transcribe latest [options]
    recall transcribe <session-id|path> [options]
    --engine <apple|parakeet|whisper>     ASR engine, default: apple on Apple Silicon
    --track <both|call|mic>               Audio track selection, default: both
    --ffmpeg <path>                       ffmpeg binary path
    --model <path>                        Whisper ggml model path
    --whisper <path>                      whisper-cli binary path
    --parakeet <path>                     parakeet-mlx binary path
    --parakeet-model <id>                 Parakeet Hugging Face model id
    --parakeet-cache-dir <path>           Parakeet Hugging Face cache directory
    --storage <path>                      Storage directory for latest lookup
    --chunk-seconds <seconds>             Transcription chunk size, default: 600
    --generation <n>                      Publish only if this take is still current
    --keep-wav                            Keep temporary converted WAV files

ANALYZE OPTIONS:
    recall analyze latest [options]
    recall analyze <session-id|path> [options]
    --agent <grok|cline|codex|claude|opencode|pi>  Headless agent profile to run
    --preset <general|work|personal>      Analysis prompt preset, default: general
    --storage <path>                      Storage directory for latest lookup
    --generation <n>                      Publish only if this take is still current
    --dry-run                             Write analysis prompt without running agent

CHAT OPTIONS:
    recall chat latest [options]
    recall chat <session-id|path> [options]
    --agent <grok|cline|codex|claude|opencode|pi>  Interactive agent (same ids as analyze)
    --storage <path>                      Storage directory for latest lookup

TUI OPTIONS:
    --resume [latest|<session-id>|<path>] Reopen a previous session to append another take
    --storage <path>                      Session storage directory
    --engine <apple|parakeet|whisper>     Auto-transcription engine, default: apple on Apple Silicon
    --ffmpeg <path>                       ffmpeg binary path for auto-transcription
    --model <path>                        Whisper model path for auto-transcription
    --whisper <path>                      whisper-cli path for auto-transcription
    --parakeet <path>                     parakeet-mlx path for auto-transcription
    --parakeet-model <id>                 Parakeet Hugging Face model id
    --parakeet-cache-dir <path>           Parakeet Hugging Face cache directory
    --chunk-seconds <seconds>             Auto-transcription chunk size
    --agent <name>                        Agent to use after transcription
    --auto-analyze                        Run analysis after transcription
    --no-auto-analyze                     Disable analysis after transcription
    --preset <name>                       Analysis prompt preset
    --editor <command>                    Editor/app used by TUI o to open the session folder
    --live-transcript                     Show Apple live transcript while recording
    --no-live-transcript                  Disable the live transcript pane

OPEN OPTIONS:
    recall open latest [options]
    recall open <session-id|path> [options]
    --dir                                 Open the session folder instead of meeting.md
    --editor <command>                    Folder opener: code, cursor, zed, or an app name
    --storage <path>                      Storage directory for latest lookup

EXPORT OPTIONS:
    recall export latest [options]
    recall export <session-id|path> [options]
    --output <path>                       Output path, default: meeting-export.md in session
    --storage <path>                      Storage directory for latest lookup

UPDATE OPTIONS:
    recall update [--repo <path>] [--verbose] [--yes]
    --repo <path>                         Explicit Recall source checkout
    --verbose                             Show each step's command, output, and time
    --yes                                 Answer yes to aside-and-clone without a prompt"#
    );
}

fn run_update(args: Vec<String>) {
    let config = RecallConfig::load();
    let options = match UpdateOptions::parse(args, config.source_dir) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            eprintln!("Usage: recall update [--repo <path>] [--verbose] [--yes]");
            std::process::exit(2);
        }
    };

    if let Err(error) = update(&options) {
        eprintln!("Recall update failed: {error}");
        std::process::exit(1);
    }
}

fn run_tui_with_options(options: TuiOptions) {
    let resuming = options.resume.is_some();
    if let Some(storage_dir) = options
        .storage_dir
        .clone()
        .or_else(|| default_storage_dir().ok())
    {
        remember_place(&storage_dir);
    }
    match tui::run_with_options(options) {
        Ok(exit) => {
            if !exit.detached_logs.is_empty() {
                println!();
                println!("Processing continues in the background.");
                for (session_path, log_path) in &exit.detached_logs {
                    println!("  {}", session_path.display());
                    println!("    log: {}", log_path.display());
                }
            }
            if let Some(notice) = exit.notice {
                println!();
                println!("{notice}");
            }
            if let Some(path) = exit.session_path {
                if let Some(place) = path.parent() {
                    remember_place(place);
                }
                if let Some(hint) = resume_hint(&path) {
                    println!();
                    println!("{}", faded_text(&hint, terminal::stdout_takes_style()));
                }
            }
        }
        Err(error) => {
            if resuming {
                eprintln!("Recall could not resume: {error}");
            } else {
                eprintln!("Recall TUI failed: {error}");
            }
            std::process::exit(1);
        }
    }
}

fn run_resume(args: Vec<String>, mut tui_defaults: TuiOptions) {
    if let Err(message) = parse_resume_args(args, &mut tui_defaults) {
        eprintln!("{message}");
        eprintln!("Usage: recall resume [latest|<session-id>|<path>] [--storage <path>]");
        std::process::exit(2);
    }
    run_tui_with_options(tui_defaults);
}

fn parse_resume_args(args: Vec<String>, options: &mut TuiOptions) -> Result<(), String> {
    let mut target = ResumeTarget::Latest;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "latest" => target = ResumeTarget::Latest,
            "--list" => {
                return Err(
                    "Session picker is not implemented. Use `recall list`, then `recall --resume <session-id>`."
                        .to_string(),
                );
            }
            "--storage" => {
                options.storage_dir = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--storage requires a value".to_string())?,
                ));
            }
            value if value.starts_with("--") => {
                return Err(format!("Unknown resume option: {value}"));
            }
            value => target = ResumeTarget::Named(value.to_string()),
        }
    }
    options.resume = Some(target);
    Ok(())
}

fn run_analyze(args: Vec<String>, tui_defaults: &TuiOptions) {
    let options = match parse_analyze_options(args, tui_defaults) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            eprintln!();
            print_help();
            std::process::exit(2);
        }
    };

    match analyze(&options) {
        Ok(result) => {
            println!("Recall analysis complete");
            println!("  Session: {}", result.session_path.display());
            println!("  Prompt: {}", result.prompt_path.display());
            if result.dry_run {
                println!("  Dry run: agent was not executed");
                return;
            }
            if let Some(path) = result.raw_output_path {
                println!("  Raw output: {}", path.display());
            }
            if let Some(path) = result.result_path {
                println!("  Result JSON: {}", path.display());
            }
            if let Some(title) = result.generated_title {
                println!("  Title: {title}");
            }
            for path in result.written_files {
                println!("  Wrote: {}", path.display());
            }
        }
        Err(error) => {
            eprintln!("Analysis failed: {error}");
            std::process::exit(1);
        }
    }
}

fn run_chat(args: Vec<String>, tui_defaults: &TuiOptions) {
    let options = match parse_chat_options(args, tui_defaults) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            eprintln!();
            print_help();
            std::process::exit(2);
        }
    };

    if chat_launch_profile(&options.agent).is_none() {
        eprintln!(
            "Unknown agent '{}'. Use {}.",
            options.agent,
            known_agents().join(", ")
        );
        std::process::exit(2);
    }

    if let Some(reason) = live_capture_block_reason(&options.session_path) {
        eprintln!("{reason}");
        std::process::exit(2);
    }

    let prepared = match prepare_chat_command(&options.agent, &options.launch, DEFAULT_CHAT_PROMPT)
    {
        Ok(prepared) => prepared,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    if !program_is_available(&prepared.program) {
        eprintln!("{}", missing_program_message(&prepared.program));
        std::process::exit(1);
    }

    if let Err(error) = write_chat_context(&options.session_path) {
        eprintln!("Failed to write chat context: {error}");
        std::process::exit(1);
    }

    if !stdout_is_live() {
        eprintln!(
            "recall chat needs a live terminal (TTY). Run it from an interactive shell, not a pipe."
        );
        std::process::exit(2);
    }

    let mut command = command_from_prepared(&prepared);
    command
        .current_dir(&options.session_path)
        .stdin(Stdio::inherit())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());

    match command.status() {
        Ok(status) => {
            if !status.success() {
                std::process::exit(status.code().unwrap_or(1));
            }
        }
        Err(error) => {
            eprintln!("Failed to start `{}`: {error}", prepared.program);
            std::process::exit(1);
        }
    }
}

struct ChatOptions {
    session_path: PathBuf,
    agent: String,
    launch: agent_launch::AgentLaunchConfig,
}

fn parse_chat_options(args: Vec<String>, tui_defaults: &TuiOptions) -> Result<ChatOptions, String> {
    let mut target: Option<Option<PathBuf>> = None;
    let mut storage_dir = tui_defaults.storage_dir.clone();
    let mut agent = tui_defaults.agent.clone();
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "latest" => {
                if target.is_some() {
                    return Err("Only one chat target is allowed.".to_string());
                }
                target = Some(None);
            }
            "--agent" => {
                agent = Some(
                    iter.next()
                        .ok_or_else(|| "--agent requires a value".to_string())?,
                );
            }
            "--storage" => {
                storage_dir = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--storage requires a value".to_string())?,
                ));
            }
            value if value.starts_with("--") => {
                return Err(format!("Unknown chat option: {value}"));
            }
            path => {
                if target.is_some() {
                    return Err("Only one chat target is allowed.".to_string());
                }
                target = Some(Some(PathBuf::from(path)));
            }
        }
    }

    let config = RecallConfig::load();
    let agent = agent.or(config.analysis.default_agent).ok_or_else(|| {
        format!(
            "Missing --agent. Use --agent {}.",
            known_agents().join(", ")
        )
    })?;
    let launch = config.analysis.launches.get(&agent);

    let session_path =
        match target.unwrap_or(None) {
            Some(path) => session_from_arg(storage_dir.as_deref(), &path)
                .map_err(|error| error.to_string())?,
            None => {
                let storage_dir = storage_dir
                    .unwrap_or(default_storage_dir().map_err(|error| {
                        format!("Failed to resolve storage directory: {error}")
                    })?);
                latest_session(&storage_dir).map_err(|error| error.to_string())?
            }
        };

    if !is_session_dir(&session_path) {
        return Err(format!(
            "{} is not a Recall session folder.",
            session_path.display()
        ));
    }

    Ok(ChatOptions {
        session_path,
        agent,
        launch,
    })
}

fn run_agents(args: Vec<String>) {
    match args.as_slice() {
        [command] if command == "list" => {
            println!("Recall agent profiles");
            for agent in known_agents() {
                println!("  - {agent}");
            }
        }
        [command] if command == "doctor" => {
            let config = RecallConfig::load();
            println!("Recall agent doctor");
            for agent in known_agents() {
                let launch = config.analysis.launches.get(agent);
                let program = resolved_program(agent, &launch);
                let status = if program_is_available(&program) {
                    "found"
                } else {
                    "missing"
                };
                println!("  - {agent}: {status}");
            }
        }
        _ => {
            eprintln!("Usage: recall agents list|doctor");
            std::process::exit(2);
        }
    }
}

fn run_start(args: Vec<String>, tui_defaults: &TuiOptions) {
    let options = match parse_start_options(args, tui_defaults) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            eprintln!();
            print_help();
            std::process::exit(2);
        }
    };

    match start_session(&options) {
        Ok(session) => {
            remember_place(&options.storage_dir);
            println!("Recall session initialized");
            println!("  Title: {}", session.title);
            println!("  Consent: {}", session.consent.as_str());
            println!("  Path: {}", session.path.display());
            println!();
            println!("Next: wire this session to the macOS capture helper.");
        }
        Err(error) => {
            eprintln!("Failed to start session: {error}");
            std::process::exit(1);
        }
    }
}

fn run_audio_tap_probe() {
    match probe_audio_tap() {
        Ok(output) => println!("{output}"),
        Err(error) => {
            eprintln!("Audio tap probe failed: {error}");
            std::process::exit(1);
        }
    }
}

fn run_sources() {
    let sources = detect_sources();

    println!("Recall sources");
    println!("  Status: {}", sources.status);
    println!();
    println!("  Apps:");
    for app in sources.apps {
        println!("    - {app}");
    }
    println!();
    println!("  Microphones:");
    for microphone in sources.microphones {
        println!("    - {microphone}");
    }
}

fn run_transcribe(args: Vec<String>, tui_defaults: &TuiOptions) {
    let options = match parse_transcribe_options(args, tui_defaults) {
        Ok(options) => options,
        Err(message) => {
            eprintln!("{message}");
            eprintln!();
            print_help();
            std::process::exit(2);
        }
    };

    match transcribe_with_progress(&options, |progress| match progress {
        TranscriptionProgress::Started {
            engine,
            model,
            note,
            ..
        } => {
            eprintln!("Engine: {} ({model})", engine.as_str());
            if let Some(note) = note {
                eprintln!("{note}");
            }
        }
        TranscriptionProgress::ModelDownloadStarted {
            model,
            cache_path,
            expected_bytes,
        } => {
            eprintln!(
                "Downloading Parakeet model ({model}, ~{}) — one-time",
                format_bytes(expected_bytes)
            );
            eprintln!("Cache: {}", cache_path.display());
        }
        TranscriptionProgress::ModelDownloadProgress {
            model,
            downloaded_bytes,
            total_bytes,
            bytes_per_sec,
            ..
        } => {
            eprint!(
                "\r{}",
                format_model_download_label(&model, downloaded_bytes, total_bytes, bytes_per_sec,)
            );
        }
        TranscriptionProgress::ModelDownloadFinished { cache_path, .. } => {
            eprintln!();
            eprintln!("Parakeet model ready at {}", cache_path.display());
        }
        TranscriptionProgress::ChunkStarted {
            track,
            index,
            total,
            elapsed_secs,
        } => {
            eprintln!("Transcribing {track} chunk {index}/{total} ({elapsed_secs}s)...");
        }
        _ => {}
    }) {
        Ok(result) => {
            println!("Recall transcription complete");
            println!("  Session: {}", result.session_path.display());
            println!("  Transcript: {}", result.transcript_path.display());
            for track in result.tracks {
                println!(
                    "  Track: {} ({} chars, {} chunks from {})",
                    track.label,
                    track.text_len,
                    track.chunk_count,
                    track.audio_path.display()
                );
            }
        }
        Err(error) => {
            eprintln!("Transcription failed: {error}");
            std::process::exit(1);
        }
    }
}

/// Puts a sessions folder on the list of places, once it holds a session.
fn remember_place(storage_dir: &Path) {
    if holds_sessions(storage_dir) {
        places::remember(storage_dir);
    }
}

fn run_list(args: Vec<String>, tui_defaults: &TuiOptions) {
    let (storage_dir, all) = match parse_list_args(args, tui_defaults.storage_dir.clone()) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let storage_dir = match storage_dir {
        Some(path) => path,
        None => match default_storage_dir() {
            Ok(path) => path,
            Err(error) => {
                eprintln!("Failed to resolve storage directory: {error}");
                std::process::exit(1);
            }
        },
    };
    remember_place(&storage_dir);
    if all {
        return print_sessions_in_all_places(&storage_dir);
    }

    match list_sessions(&storage_dir) {
        Ok(sessions) if sessions.is_empty() => {
            println!("No Recall sessions found in {}", storage_dir.display());
        }
        Ok(sessions) => {
            println!("Recall sessions in {}", storage_dir.display());
            for session in sessions {
                println!("  {}", session.display());
            }
        }
        Err(error) => {
            eprintln!("Failed to list sessions: {error}");
            std::process::exit(1);
        }
    }
}

fn run_show(args: Vec<String>, tui_defaults: &TuiOptions) {
    let mut storage_dir = tui_defaults.storage_dir.clone();
    let mut latest = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "latest" => latest = true,
            "--storage" => {
                storage_dir = Some(PathBuf::from(iter.next().unwrap_or_else(|| {
                    eprintln!("Usage: recall show [--storage <path>] latest");
                    std::process::exit(2);
                })));
            }
            _ => {
                eprintln!("Usage: recall show [--storage <path>] latest");
                std::process::exit(2);
            }
        }
    }

    let storage_dir = match storage_dir {
        Some(path) => path,
        None => match default_storage_dir() {
            Ok(path) => path,
            Err(error) => {
                eprintln!("Failed to resolve storage directory: {error}");
                std::process::exit(1);
            }
        },
    };

    if !latest {
        eprintln!("Usage: recall show [--storage <path>] latest");
        std::process::exit(2);
    }

    match list_sessions(&storage_dir) {
        Ok(sessions) if sessions.is_empty() => {
            println!("No Recall sessions found in {}", storage_dir.display());
        }
        Ok(sessions) => println!("{}", sessions[0].display()),
        Err(error) => {
            eprintln!("Failed to show latest session: {error}");
            std::process::exit(1);
        }
    }
}

fn run_open(args: Vec<String>, tui_defaults: &TuiOptions) {
    let options = match parse_open_args(args, tui_defaults) {
        Ok(value) => value,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };
    let target_path = if options.open_dir {
        options.session_path.clone()
    } else {
        let document_path = primary_document_path(&options.session_path);
        if !document_path.exists() {
            eprintln!(
                "No meeting document found in {}",
                options.session_path.display()
            );
            std::process::exit(1);
        }
        document_path
    };
    let editor = if options.open_dir {
        options.editor.as_deref()
    } else {
        None
    };

    match open_path(&target_path, editor) {
        Ok(()) => println!("Opened {}", target_path.display()),
        Err(error) => {
            eprintln!("Failed to open {}: {error}", target_path.display());
            std::process::exit(1);
        }
    }
}

fn run_export(args: Vec<String>, tui_defaults: &TuiOptions) {
    let (session_path, output_path) = match parse_session_document_args(args, tui_defaults, true) {
        Ok(value) => value,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    match export_session(&session_path, output_path.as_deref()) {
        Ok(path) => println!("Recall export written to {}", path.display()),
        Err(error) => {
            eprintln!("Export failed: {error}");
            std::process::exit(1);
        }
    }
}

struct OpenCommandOptions {
    session_path: PathBuf,
    open_dir: bool,
    editor: Option<String>,
}

fn parse_open_args(
    args: Vec<String>,
    tui_defaults: &TuiOptions,
) -> Result<OpenCommandOptions, String> {
    let mut target = None;
    let mut storage_dir = tui_defaults.storage_dir.clone();
    let mut open_dir = false;
    let mut editor = tui_defaults.editor.clone();
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "latest" => {
                if target.is_some() {
                    return Err("Only one session target is allowed.".to_string());
                }
                target = Some(None);
            }
            "--dir" | "--folder" => open_dir = true,
            "--editor" => {
                editor = Some(
                    iter.next()
                        .ok_or_else(|| "--editor requires a value".to_string())?,
                );
            }
            "--storage" => {
                storage_dir = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--storage requires a value".to_string())?,
                ));
            }
            value if value.starts_with("--") => {
                return Err(format!("Unknown option: {value}"));
            }
            path => {
                if target.is_some() {
                    return Err("Only one session target is allowed.".to_string());
                }
                target = Some(Some(PathBuf::from(path)));
            }
        }
    }

    let session_path =
        match target.unwrap_or(None) {
            Some(path) => session_from_arg(storage_dir.as_deref(), &path)
                .map_err(|error| error.to_string())?,
            None => {
                let storage_dir = storage_dir
                    .unwrap_or(default_storage_dir().map_err(|error| {
                        format!("Failed to resolve storage directory: {error}")
                    })?);
                latest_session(&storage_dir).map_err(|error| error.to_string())?
            }
        };

    Ok(OpenCommandOptions {
        session_path,
        open_dir,
        editor,
    })
}

fn parse_session_document_args(
    args: Vec<String>,
    tui_defaults: &TuiOptions,
    allow_output: bool,
) -> Result<(PathBuf, Option<PathBuf>), String> {
    let mut target = None;
    let mut storage_dir = tui_defaults.storage_dir.clone();
    let mut output_path = None;
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "latest" => {
                if target.is_some() {
                    return Err("Only one session target is allowed.".to_string());
                }
                target = Some(None);
            }
            "--storage" => {
                storage_dir = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--storage requires a value".to_string())?,
                ));
            }
            "--output" if allow_output => {
                output_path = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--output requires a value".to_string())?,
                ));
            }
            value if value.starts_with("--") => {
                return Err(format!("Unknown option: {value}"));
            }
            path => {
                if target.is_some() {
                    return Err("Only one session target is allowed.".to_string());
                }
                target = Some(Some(PathBuf::from(path)));
            }
        }
    }

    match target.unwrap_or(None) {
        Some(path) => session_from_arg(storage_dir.as_deref(), &path)
            .map(|path| (path, output_path))
            .map_err(|error| error.to_string()),
        None => {
            let storage_dir =
                storage_dir
                    .unwrap_or(default_storage_dir().map_err(|error| {
                        format!("Failed to resolve storage directory: {error}")
                    })?);
            latest_session(&storage_dir)
                .map(|path| (path, output_path))
                .map_err(|error| error.to_string())
        }
    }
}

fn parse_leading_tui_defaults(args: Vec<String>) -> Result<(TuiOptions, Vec<String>), String> {
    let config = RecallConfig::load();
    for warning in &config.warnings {
        eprintln!("warning: {warning}");
    }
    let mut options = tui_options_from_config(&config);
    let mut remainder = Vec::new();
    let mut iter = args.into_iter().peekable();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--consent" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--consent requires a value".to_string())?;
                let consent = ConsentMode::parse(&value).ok_or_else(|| {
                    format!(
                        "Unknown consent mode '{value}'. Use provided, noted, verbal, written, policy, or none."
                    )
                })?;
                options.consent_noted = !matches!(consent, ConsentMode::NotYet);
            }
            "--title" => {
                options.title = iter
                    .next()
                    .ok_or_else(|| "--title requires a value".to_string())?;
            }
            "--storage" => {
                options.storage_dir = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--storage requires a value".to_string())?,
                ));
            }
            "--engine" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--engine requires a value".to_string())?;
                options.engine = TranscriptionEngine::parse(&value).ok_or_else(|| {
                    format!("Unknown engine '{value}'. Use apple, parakeet, or whisper.")
                })?;
                options.require_parakeet = options.engine == TranscriptionEngine::Parakeet;
                options.require_apple = options.engine == TranscriptionEngine::Apple;
            }
            "--ffmpeg" => {
                options.ffmpeg_bin = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--ffmpeg requires a value".to_string())?,
                ));
            }
            "--whisper" => {
                options.whisper_bin = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--whisper requires a value".to_string())?,
                ));
            }
            "--parakeet" => {
                options.parakeet_bin = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--parakeet requires a value".to_string())?,
                ));
            }
            "--parakeet-model" => {
                options.parakeet_model = Some(
                    iter.next()
                        .ok_or_else(|| "--parakeet-model requires a value".to_string())?,
                );
            }
            "--parakeet-cache-dir" => {
                options.parakeet_cache_dir =
                    Some(PathBuf::from(iter.next().ok_or_else(|| {
                        "--parakeet-cache-dir requires a value".to_string()
                    })?));
            }
            "--model" => {
                options.model_path = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--model requires a value".to_string())?,
                ));
            }
            "--chunk-seconds" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--chunk-seconds requires a value".to_string())?;
                options.chunk_seconds = value
                    .parse::<u64>()
                    .map_err(|_| "--chunk-seconds must be a positive integer".to_string())?;
                if options.chunk_seconds == 0 {
                    return Err("--chunk-seconds must be greater than zero".to_string());
                }
            }
            "--agent" => {
                options.agent = Some(
                    iter.next()
                        .ok_or_else(|| "--agent requires a value".to_string())?,
                );
            }
            "--auto-analyze" => {
                options.auto_analyze = true;
            }
            "--no-auto-analyze" => {
                options.auto_analyze = false;
            }
            "--live-transcript" => {
                options.live_transcript = true;
            }
            "--no-live-transcript" => {
                options.live_transcript = false;
            }
            "--preset" => {
                options.preset = iter
                    .next()
                    .ok_or_else(|| "--preset requires a value".to_string())?;
            }
            "--editor" => {
                options.editor = Some(
                    iter.next()
                        .ok_or_else(|| "--editor requires a value".to_string())?,
                );
            }
            "--resume" => {
                options.resume = Some(match iter.peek().map(String::as_str) {
                    Some(value) if !value.starts_with('-') => {
                        let value = iter.next().expect("peeked resume target");
                        ResumeTarget::from_arg(Some(&value))
                    }
                    _ => ResumeTarget::Latest,
                });
            }
            other => {
                remainder.push(other.to_string());
                remainder.extend(iter);
                break;
            }
        }
    }

    Ok((options, remainder))
}

fn tui_options_from_config(config: &RecallConfig) -> TuiOptions {
    let mut options = TuiOptions::default();
    if let Some(consent) = config.consent_default {
        options.consent_noted = !matches!(consent, ConsentMode::NotYet);
    }
    options.storage_dir = config.storage_dir.clone();
    options.editor = env::var("RECALL_EDITOR")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or(config.editor.clone());
    options.engine = config.transcription.engine;
    options.ffmpeg_bin = config.transcription.ffmpeg_bin.clone();
    options.whisper_bin = config.transcription.whisper_bin.clone();
    options.model_path = config.transcription.model_path.clone();
    options.parakeet_bin = config.transcription.parakeet_bin.clone();
    options.parakeet_model = config.transcription.parakeet_model.clone();
    options.parakeet_cache_dir = config.transcription.parakeet_cache_dir.clone();
    options.require_apple = config.transcription.engine_specified
        && config.transcription.engine == TranscriptionEngine::Apple;
    if let Some(chunk_seconds) = config.transcription.chunk_seconds {
        options.chunk_seconds = chunk_seconds;
    }
    if let Some(agent) = &config.analysis.default_agent {
        options.agent = Some(agent.clone());
    }
    if let Some(auto_analyze) = config.analysis.auto_analyze {
        options.auto_analyze = auto_analyze;
    }
    if let Some(preset) = &config.analysis.preset {
        options.preset = preset.clone();
    }
    options.timezone = resolve_timezone(config.timezone.as_deref());
    options.keep_audio = config.keep_audio.unwrap_or(true);
    options.live_transcript = config.live_transcription.enabled.unwrap_or(true);
    options
}

fn parse_start_options(
    args: Vec<String>,
    tui_defaults: &TuiOptions,
) -> Result<StartOptions, String> {
    let mut options = StartOptions::default_for_cwd()
        .map_err(|error| format!("Failed to resolve current directory: {error}"))?;
    options.title = tui_defaults.title.clone();
    options.timezone = tui_defaults.timezone.clone();
    if let Some(storage_dir) = &tui_defaults.storage_dir {
        options.storage_dir = storage_dir.clone();
    }
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--title" => {
                options.title = iter
                    .next()
                    .ok_or_else(|| "--title requires a value".to_string())?;
            }
            "--consent" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--consent requires a value".to_string())?;
                options.consent = ConsentMode::parse(&value).ok_or_else(|| {
                    format!("Unknown consent mode '{value}'. Use provided, noted, verbal, written, policy, or none.")
                })?;
            }
            "--storage" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--storage requires a value".to_string())?;
                options.storage_dir = PathBuf::from(value);
            }
            unknown => return Err(format!("Unknown start option: {unknown}")),
        }
    }

    Ok(options)
}

fn parse_transcribe_options(
    args: Vec<String>,
    tui_defaults: &TuiOptions,
) -> Result<TranscribeOptions, String> {
    let mut target: Option<TranscribeTarget> = None;
    let mut track = TrackSelection::Both;
    let mut storage_dir = tui_defaults.storage_dir.clone();
    let mut engine = tui_defaults.engine;
    let mut ffmpeg_bin = tui_defaults.ffmpeg_bin.clone();
    let mut model_path = tui_defaults.model_path.clone();
    let mut whisper_bin = tui_defaults.whisper_bin.clone();
    let mut parakeet_bin = tui_defaults.parakeet_bin.clone();
    let mut parakeet_model = tui_defaults.parakeet_model.clone();
    let mut parakeet_cache_dir = tui_defaults.parakeet_cache_dir.clone();
    let mut require_parakeet = false;
    let mut require_apple = tui_defaults.require_apple && engine == TranscriptionEngine::Apple;
    let mut chunk_seconds = tui_defaults.chunk_seconds;
    let mut keep_wav = false;
    let mut generation = None;
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "latest" => target = Some(TranscribeTarget::Latest),
            "--engine" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--engine requires a value".to_string())?;
                engine = TranscriptionEngine::parse(&value).ok_or_else(|| {
                    format!("Unknown engine '{value}'. Use apple, parakeet, or whisper.")
                })?;
                require_parakeet = engine == TranscriptionEngine::Parakeet;
                require_apple = engine == TranscriptionEngine::Apple;
            }
            "--track" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--track requires a value".to_string())?;
                track = TrackSelection::parse(&value)
                    .ok_or_else(|| "Unknown track. Use both, call, or mic.".to_string())?;
            }
            "--ffmpeg" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--ffmpeg requires a value".to_string())?;
                ffmpeg_bin = Some(PathBuf::from(value));
            }
            "--storage" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--storage requires a value".to_string())?;
                storage_dir = Some(PathBuf::from(value));
            }
            "--model" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--model requires a value".to_string())?;
                model_path = Some(PathBuf::from(value));
            }
            "--whisper" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--whisper requires a value".to_string())?;
                whisper_bin = Some(PathBuf::from(value));
            }
            "--parakeet" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--parakeet requires a value".to_string())?;
                parakeet_bin = Some(PathBuf::from(value));
            }
            "--parakeet-model" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--parakeet-model requires a value".to_string())?;
                parakeet_model = Some(value);
            }
            "--parakeet-cache-dir" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--parakeet-cache-dir requires a value".to_string())?;
                parakeet_cache_dir = Some(PathBuf::from(value));
            }
            "--chunk-seconds" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--chunk-seconds requires a value".to_string())?;
                chunk_seconds = value
                    .parse::<u64>()
                    .map_err(|_| "--chunk-seconds must be a positive integer".to_string())?;
                if chunk_seconds == 0 {
                    return Err("--chunk-seconds must be greater than zero".to_string());
                }
            }
            "--keep-wav" => keep_wav = true,
            "--generation" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--generation requires a value".to_string())?;
                let parsed = value
                    .parse::<u32>()
                    .map_err(|_| "--generation must be a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("--generation must be greater than zero".to_string());
                }
                generation = Some(parsed);
            }
            value if value.starts_with("--") => {
                return Err(format!("Unknown transcribe option: {value}"));
            }
            path => {
                if target.is_some() {
                    return Err("Only one transcribe target is allowed.".to_string());
                }
                target = Some(TranscribeTarget::Session(PathBuf::from(path)));
            }
        }
    }

    Ok(TranscribeOptions {
        target: target.unwrap_or(TranscribeTarget::Latest),
        track,
        storage_dir,
        engine,
        ffmpeg_bin,
        model_path,
        whisper_bin,
        parakeet_bin,
        parakeet_model,
        parakeet_cache_dir,
        chunk_seconds,
        keep_wav,
        require_parakeet,
        require_apple,
        generation,
        keep_audio: tui_defaults.keep_audio,
    })
}

fn parse_analyze_options(
    args: Vec<String>,
    tui_defaults: &TuiOptions,
) -> Result<AnalyzeOptions, String> {
    let mut target: Option<AnalyzeTarget> = None;
    let mut storage_dir = tui_defaults.storage_dir.clone();
    let mut agent = tui_defaults.agent.clone();
    let mut preset = tui_defaults.preset.clone();
    let mut dry_run = false;
    let mut generation = None;
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "latest" => target = Some(AnalyzeTarget::Latest),
            "--agent" => {
                agent = Some(
                    iter.next()
                        .ok_or_else(|| "--agent requires a value".to_string())?,
                );
            }
            "--preset" => {
                preset = iter
                    .next()
                    .ok_or_else(|| "--preset requires a value".to_string())?;
            }
            "--storage" => {
                storage_dir = Some(PathBuf::from(
                    iter.next()
                        .ok_or_else(|| "--storage requires a value".to_string())?,
                ));
            }
            "--dry-run" => dry_run = true,
            "--generation" => {
                let value = iter
                    .next()
                    .ok_or_else(|| "--generation requires a value".to_string())?;
                let parsed = value
                    .parse::<u32>()
                    .map_err(|_| "--generation must be a positive integer".to_string())?;
                if parsed == 0 {
                    return Err("--generation must be greater than zero".to_string());
                }
                generation = Some(parsed);
            }
            value if value.starts_with("--") => {
                return Err(format!("Unknown analyze option: {value}"));
            }
            path => {
                if target.is_some() {
                    return Err("Only one analyze target is allowed.".to_string());
                }
                target = Some(AnalyzeTarget::Session(PathBuf::from(path)));
            }
        }
    }

    let config = RecallConfig::load();
    let agent = agent.or(config.analysis.default_agent).ok_or_else(|| {
        format!(
            "Missing --agent. Use --agent {}.",
            known_agents().join(", ")
        )
    })?;
    let launch = config.analysis.launches.get(&agent);
    if preset.is_empty() {
        preset = config
            .analysis
            .preset
            .unwrap_or_else(|| "general".to_string());
    }

    Ok(AnalyzeOptions {
        target: target.unwrap_or(AnalyzeTarget::Latest),
        storage_dir,
        agent,
        preset,
        dry_run,
        generation,
        launch,
    })
}

fn parse_list_args(
    args: Vec<String>,
    configured_storage_dir: Option<PathBuf>,
) -> Result<(Option<PathBuf>, bool), String> {
    const USAGE: &str = "Usage: recall list [--all] [--storage <path>]";
    let mut storage_dir = configured_storage_dir;
    let mut all = false;
    let mut iter = args.into_iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "--all" => all = true,
            "--storage" => {
                storage_dir = Some(PathBuf::from(iter.next().ok_or(USAGE)?));
            }
            _ => return Err(USAGE.to_string()),
        }
    }
    Ok((storage_dir, all))
}

/// The current place first, then every other place on the list.
fn all_places(current: &Path) -> Vec<PathBuf> {
    let mut all = vec![current
        .canonicalize()
        .unwrap_or_else(|_| current.to_path_buf())];
    for place in places::known_places() {
        if !all.contains(&place) {
            all.push(place);
        }
    }
    all
}

fn print_sessions_in_all_places(current: &Path) {
    let mut shown = 0;
    let mut missing = 0;
    for (index, place) in all_places(current).into_iter().enumerate() {
        if !place.is_dir() {
            // The first is the current folder, which may have no sessions yet.
            if index > 0 {
                missing += 1;
            }
            continue;
        }
        let sessions = match list_sessions(&place) {
            Ok(sessions) => sessions,
            Err(error) => {
                eprintln!("Could not read {}: {error}", place.display());
                continue;
            }
        };
        if sessions.is_empty() {
            continue;
        }
        if shown > 0 {
            println!();
        }
        shown += 1;
        println!("Recall sessions in {}", place.display());
        for session in sessions {
            println!("  {}", session.display());
        }
    }
    if shown == 0 {
        println!("No Recall sessions found in any place Recall has used.");
    }
    if missing > 0 {
        println!();
        println!("{missing} place(s) on the list are missing. Run `recall places`.");
    }
}

fn run_places(args: Vec<String>) {
    const USAGE: &str = "Usage: recall places [forget <path>]";
    match args.as_slice() {
        [] => print_places(),
        [command, path] if command == "forget" => match places::forget(Path::new(path)) {
            Ok(true) => println!("Forgot {path}. No session was deleted."),
            Ok(false) => {
                eprintln!("Not on the list: {path}");
                std::process::exit(1);
            }
            Err(error) => {
                eprintln!("Could not update the list of session places: {error}");
                std::process::exit(1);
            }
        },
        _ => {
            eprintln!("{USAGE}");
            std::process::exit(2);
        }
    }
}

fn print_places() {
    let known = places::known_places();
    if known.is_empty() {
        println!("No session places recorded yet.");
        println!("Run `recall list` in a folder that holds sessions, or record a session.");
        return;
    }
    println!("Recall session places");
    for place in known {
        let count = if place.is_dir() {
            list_sessions(&place).ok().map(|sessions| sessions.len())
        } else {
            None
        };
        let label = match count {
            Some(1) => "1 session".to_string(),
            Some(count) => format!("{count} sessions"),
            None => "missing".to_string(),
        };
        println!("  {label:>12}  {}", place.display());
    }
    if let Some(list) = places::places_path() {
        println!();
        println!("List: {}", list.display());
    }
}

fn print_spec_hint() {
    println!("Read docs/SPEC.md for the v0 product scope and docs/SETUP.md for setup.");
    println!(
        "Default transcription engine on Apple Silicon macOS 26+ is Apple SpeechAnalyzer (on-device). Parakeet (`parakeet-mlx`) remains available with --engine parakeet. Whisper (`whisper-cli`) remains available with --engine whisper. Missing Apple SpeechAnalyzer falls back to Parakeet unless you pass --engine apple."
    );
}

fn print_doctor() {
    let config = RecallConfig::load();
    let storage_dir = config
        .storage_dir
        .clone()
        .or_else(|| default_storage_dir().ok());
    let model_path = env::var_os("RECALL_WHISPER_MODEL")
        .map(PathBuf::from)
        .or(config.transcription.model_path.clone())
        .unwrap_or_else(|| PathBuf::from("models/ggml-base.en.bin"));
    let whisper_bin = env::var_os("RECALL_WHISPER_BIN")
        .map(PathBuf::from)
        .or(config.transcription.whisper_bin.clone());
    let ffmpeg_bin = env::var_os("RECALL_FFMPEG_BIN")
        .map(PathBuf::from)
        .or(config.transcription.ffmpeg_bin.clone());
    let parakeet_bin = env::var_os("RECALL_PARAKEET_BIN")
        .map(PathBuf::from)
        .or(config.transcription.parakeet_bin.clone());
    let parakeet_model = env::var("RECALL_PARAKEET_MODEL")
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            resolve_parakeet_model_id(None, config.transcription.parakeet_model.as_deref())
        });
    let parakeet_cache_dir = resolve_parakeet_cache_dir_for_options(
        None,
        config.transcription.parakeet_cache_dir.as_deref(),
    );

    println!("Recall doctor");
    println!();
    println!("Core tools:");
    print_binary_check("rustc", "Rust compiler");
    print_binary_check("cargo", "Cargo package manager");
    print_binary_check("swift", "Swift toolchain");
    println!();
    for line in format_install_doctor_lines(&gather_install_doctor_input(&config)) {
        println!("{line}");
    }
    println!();
    println!("Capture:");
    print_binary_check("swift", "Swift helper runner");
    println!("  - CoreAudio process tap probe: run `recall audio-tap-probe`");
    println!();
    println!("Transcription:");
    if let Some(path) = ffmpeg_bin {
        print_path_check(&path, "ffmpeg");
    } else {
        print_binary_check("ffmpeg", "audio conversion/chunking");
    }
    if let Some(path) = whisper_bin {
        print_path_check(&path, "whisper-cli");
    } else {
        print_binary_check("whisper-cli", "whisper.cpp CLI");
    }
    print_path_check(&model_path, "Whisper model");
    print_apple_doctor(config.transcription.engine);
    print_parakeet_doctor(
        parakeet_bin.as_deref(),
        &parakeet_model,
        parakeet_cache_dir.as_deref(),
        config.transcription.engine,
        config.transcription.invalid_engine.as_deref(),
    );
    println!();
    println!("Storage:");
    if let Some(path) = &storage_dir {
        println!("  - sessions: {}", path.display());
    } else {
        println!("  - sessions: unresolved");
    }
    if let Some(path) = config_path() {
        println!("  - config: {}", path.display());
    }
    let known_places = places::known_places();
    println!(
        "  - session places: {} on the list (`recall places`)",
        known_places.len()
    );
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let mut checked: Vec<PathBuf> = Vec::new();
        for place in storage_dir.into_iter().chain(known_places) {
            if checked.contains(&place) {
                continue;
            }
            if let Some(synced) = places::icloud_synced_folder(&place, &home) {
                println!(
                    "  warn sessions folder is inside a folder iCloud syncs: {} (under {})",
                    place.display(),
                    synced.display()
                );
            }
            checked.push(place);
        }
    }
    println!();
    println!("Agents:");
    for agent in known_agents() {
        print_binary_check(agent, agent);
    }
}

fn gather_install_doctor_input(config: &RecallConfig) -> InstallDoctorInput {
    let embedded = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let configured = config.source_dir.clone();
    let (source_dir, checkout) = match &configured {
        None => (
            SourceDirStatus::Missing,
            doctor_fallback_checkout(&embedded),
        ),
        Some(path) => match doctor_validate_checkout(path) {
            Ok(()) => (
                SourceDirStatus::Valid { path: path.clone() },
                Some(path.clone()),
            ),
            Err(reason) => {
                let replacement = doctor_fallback_checkout(&embedded);
                (
                    SourceDirStatus::Invalid {
                        path: path.clone(),
                        reason,
                        replacement: replacement.clone(),
                    },
                    replacement,
                )
            }
        },
    };

    let history = match &checkout {
        Some(path) => doctor_history_status(path),
        None => HistoryStatus::Unknown,
    };
    let helper_paths = checkout
        .as_ref()
        .map(|path| existing_helpers(path))
        .unwrap_or_default();
    let checkout_head = checkout.as_ref().and_then(|path| {
        Command::new("git")
            .args(["-C", &path.display().to_string(), "rev-parse", "HEAD"])
            .output()
            .ok()
            .filter(|output| output.status.success())
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string())
    });

    let path_env = env::var("PATH").ok();
    InstallDoctorInput {
        source_dir,
        history,
        recall_paths: recall_binaries_on_path(path_env.as_deref()),
        helper_paths,
        swift_present: binary_exists("swift"),
        crate_version: VERSION.to_string(),
        build_commit: env!("RECALL_BUILD_COMMIT").to_string(),
        checkout_head,
    }
}

fn looks_like_checkout_tree(path: &Path) -> bool {
    path.is_dir()
        && path.join("Cargo.toml").is_file()
        && path.join("capture-helper/Package.swift").is_file()
}

fn doctor_git_stdout(checkout: &Path, args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("-C")
        .arg(checkout)
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

fn doctor_validate_checkout(path: &Path) -> Result<(), String> {
    if !looks_like_checkout_tree(path) {
        return Err("not a Recall checkout".into());
    }
    let root = doctor_git_stdout(path, &["rev-parse", "--show-toplevel"])
        .ok_or_else(|| "not a git checkout".to_string())?;
    let root_path = PathBuf::from(&root);
    let same = match (path.canonicalize(), root_path.canonicalize()) {
        (Ok(a), Ok(b)) => a == b,
        _ => path == root_path,
    };
    if !same {
        return Err("path is not the root of the Git checkout".into());
    }
    let remote =
        doctor_git_stdout(path, &["config", "--get", "remote.origin.url"]).unwrap_or_default();
    if update::normalized_remote(&remote).is_none() {
        return Err(format!(
            "origin is not the official Recall repository: {remote}"
        ));
    }
    Ok(())
}

fn doctor_fallback_checkout(embedded: &Path) -> Option<PathBuf> {
    if doctor_validate_checkout(embedded).is_ok() {
        return Some(embedded.to_path_buf());
    }
    if let Ok(cwd) = env::current_dir() {
        for ancestor in cwd.ancestors() {
            if doctor_validate_checkout(ancestor).is_ok() {
                return Some(ancestor.to_path_buf());
            }
        }
    }
    if let Some(home) = env::var_os("HOME").map(PathBuf::from) {
        let preferred = home.join("Projects/recall");
        if doctor_validate_checkout(&preferred).is_ok() {
            return Some(preferred);
        }
    }
    None
}

fn doctor_history_status(checkout: &Path) -> HistoryStatus {
    let dirty_raw = doctor_git_stdout(
        checkout,
        &["status", "--porcelain", "--untracked-files=normal"],
    )
    .unwrap_or_default();
    if !dirty_raw.is_empty() {
        let paths = dirty_raw
            .lines()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .map(str::to_string)
            .collect();
        return HistoryStatus::Dirty { paths };
    }
    let branch = doctor_git_stdout(checkout, &["branch", "--show-current"]).unwrap_or_default();
    if branch != "main" {
        return HistoryStatus::WrongBranch { branch };
    }
    let upstream = doctor_git_stdout(
        checkout,
        &[
            "rev-parse",
            "--abbrev-ref",
            "--symbolic-full-name",
            "@{upstream}",
        ],
    )
    .unwrap_or_else(|| "none".into());
    if upstream != "origin/main" {
        return HistoryStatus::WrongUpstream { upstream };
    }
    match classify_history(checkout) {
        Ok(HistoryClass::Current) => HistoryStatus::Ok,
        Ok(HistoryClass::FastForward) => HistoryStatus::Behind,
        Ok(HistoryClass::Unrelated { .. }) => HistoryStatus::Unrelated,
        Ok(HistoryClass::Diverged { .. }) => HistoryStatus::Diverged,
        Ok(HistoryClass::LocalOnly { .. }) => {
            let subjects = doctor_git_stdout(
                checkout,
                &[
                    "log",
                    "--reverse",
                    "--no-show-signature",
                    "--format=%s",
                    "HEAD",
                    "--not",
                    "refs/remotes/origin/main",
                ],
            )
            .map(|log| {
                log.lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();
            HistoryStatus::LocalOnly { subjects }
        }
        Err(_) => HistoryStatus::Unknown,
    }
}

fn binary_exists(name: &str) -> bool {
    binary_path(name).is_some()
}

fn binary_path(name: &str) -> Option<PathBuf> {
    let path = env::var_os("PATH")?;
    env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|path| path.exists())
}

fn print_binary_check(name: &str, label: &str) {
    match binary_path(name) {
        Some(path) => println!("  ok   {label}: {}", path.display()),
        None => println!("  miss {label}: `{name}` not found on PATH"),
    }
}

fn print_path_check(path: &Path, label: &str) {
    if path.exists() {
        println!("  ok   {label}: {}", path.display());
    } else {
        println!("  miss {label}: {} not found", path.display());
    }
}

fn print_apple_doctor(engine: TranscriptionEngine) {
    let AppleSpeechDoctorStatus {
        available,
        locale,
        installed_locales,
        install_request_pending,
        message,
        helper_path,
    } = probe_apple_speech_status();
    let print_install_request = || {
        if let Some(pending) = install_request_pending {
            let answer = if pending { "yes" } else { "no" };
            println!("        macOS install request pending: {answer}");
        }
    };
    let role = if engine == TranscriptionEngine::Apple {
        "selected engine"
    } else {
        "available fallback"
    };
    if available {
        let locale = locale.unwrap_or_else(|| "unknown".to_string());
        match helper_path {
            Some(path) => println!(
                "  ok   Apple SpeechAnalyzer ({role}): locale {locale} via {}",
                path.display()
            ),
            None => println!("  ok   Apple SpeechAnalyzer ({role}): locale {locale}"),
        }
        if !installed_locales.is_empty() {
            println!(
                "        installed locales: {}",
                installed_locales.join(", ")
            );
        }
        print_install_request();
        return;
    }

    let detail = message
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| APPLE_SPEECH_HINT.to_string());
    if engine == TranscriptionEngine::Apple {
        println!("  warn Apple SpeechAnalyzer ({role}): unavailable; default path falls back to Parakeet");
    } else {
        println!("  warn Apple SpeechAnalyzer ({role}): unavailable");
    }
    println!("        {detail}");
    if !installed_locales.is_empty() {
        println!(
            "        installed locales: {}",
            installed_locales.join(", ")
        );
    }
    print_install_request();
}

fn print_parakeet_doctor(
    explicit_bin: Option<&Path>,
    model: &str,
    cache_dir: Option<&Path>,
    engine: TranscriptionEngine,
    invalid_engine: Option<&str>,
) {
    let resolved = find_parakeet_binary(explicit_bin);
    let role = match engine {
        TranscriptionEngine::Parakeet => "selected engine",
        TranscriptionEngine::Apple | TranscriptionEngine::Whisper => "available fallback",
    };
    match parakeet_binary_doctor_level(explicit_bin, engine) {
        DoctorCheckLevel::Ok => match resolved {
            Some(path) => println!("  ok   parakeet-mlx ({role}): {}", path.display()),
            None => println!("  ok   parakeet-mlx ({role}): `{DEFAULT_PARAKEET_BIN}`"),
        },
        DoctorCheckLevel::Warn => {
            println!("  warn parakeet-mlx ({role}): `{DEFAULT_PARAKEET_BIN}` not found");
            println!("        {PARAKEET_INSTALL_HINT}");
        }
        DoctorCheckLevel::Miss => {
            println!("  miss parakeet-mlx ({role}): `{DEFAULT_PARAKEET_BIN}` not found");
            println!("        {PARAKEET_INSTALL_HINT}");
        }
    }

    if parakeet_model_is_cached(model, cache_dir) {
        println!("  ok   Parakeet model cache: `{model}`");
    } else {
        println!(
            "  warn Parakeet model cache: `{model}` not cached yet. First Parakeet run may download it."
        );
    }
    println!(
        "  note Default engine on Apple Silicon macOS 26+ is Apple SpeechAnalyzer (on-device). Parakeet remains available with --engine parakeet. Whisper remains available with --engine whisper."
    );
    if matches!(engine, TranscriptionEngine::Parakeet) {
        println!("  note Config currently selects engine = \"parakeet\" (NVIDIA CC-BY-4.0 when that model runs).");
    }
    if matches!(engine, TranscriptionEngine::Whisper) {
        println!("  note Config currently selects engine = \"whisper\".");
    }
    if let Some(invalid) = invalid_engine {
        println!(
            "  warn Unknown [transcription].engine = \"{invalid}\"; using {}.",
            engine.as_str()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_takes_all_and_storage_in_any_order() {
        let storage = Some(PathBuf::from("/from/config"));
        assert_eq!(
            parse_list_args(vec![], storage.clone()),
            Ok((storage.clone(), false))
        );
        assert_eq!(
            parse_list_args(vec!["--all".into()], None),
            Ok((None, true))
        );
        let asked = Ok((Some(PathBuf::from("/asked")), true));
        assert_eq!(
            parse_list_args(
                vec!["--storage".into(), "/asked".into(), "--all".into()],
                storage.clone()
            ),
            asked
        );
        assert_eq!(
            parse_list_args(
                vec!["--all".into(), "--storage".into(), "/asked".into()],
                storage
            ),
            asked
        );
        assert!(parse_list_args(vec!["--storage".into()], None).is_err());
        assert!(parse_list_args(vec!["latest".into()], None).is_err());
    }

    #[test]
    fn transcribe_defaults_to_platform_engine() {
        let options =
            parse_transcribe_options(vec!["latest".into()], &TuiOptions::default()).unwrap();
        assert_eq!(options.engine, TranscriptionEngine::default());
        assert!(!options.require_parakeet);
        assert!(!options.require_apple);
        assert!(options.parakeet_bin.is_none());
        assert!(options.whisper_bin.is_none());
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(options.engine, TranscriptionEngine::Apple);
        }
    }

    #[test]
    fn transcribe_parses_apple_engine_and_requires_it() {
        let options = parse_transcribe_options(
            vec!["latest".into(), "--engine".into(), "apple".into()],
            &TuiOptions::default(),
        )
        .unwrap();

        assert_eq!(options.engine, TranscriptionEngine::Apple);
        assert!(options.require_apple);
        assert!(!options.require_parakeet);
    }

    #[test]
    fn transcribe_parses_parakeet_engine_and_binary() {
        let options = parse_transcribe_options(
            vec![
                "latest".into(),
                "--engine".into(),
                "parakeet".into(),
                "--parakeet".into(),
                "/tmp/parakeet-mlx".into(),
                "--whisper".into(),
                "/tmp/whisper-cli".into(),
            ],
            &TuiOptions::default(),
        )
        .unwrap();

        assert_eq!(options.engine, TranscriptionEngine::Parakeet);
        assert!(options.require_parakeet);
        assert_eq!(
            options.parakeet_bin.as_deref(),
            Some(Path::new("/tmp/parakeet-mlx"))
        );
        assert_eq!(
            options.whisper_bin.as_deref(),
            Some(Path::new("/tmp/whisper-cli"))
        );
    }

    #[test]
    fn transcribe_engine_whisper_remains_valid_when_parakeet_is_configured() {
        let mut defaults = TuiOptions::default();
        defaults.engine = TranscriptionEngine::Parakeet;
        defaults.parakeet_bin = Some(PathBuf::from("/tmp/parakeet-mlx"));

        let options = parse_transcribe_options(
            vec!["latest".into(), "--engine".into(), "whisper".into()],
            &defaults,
        )
        .unwrap();

        assert_eq!(options.engine, TranscriptionEngine::Whisper);
        assert!(!options.require_parakeet);
        assert!(!options.require_apple);
        assert_eq!(
            options.parakeet_bin.as_deref(),
            Some(Path::new("/tmp/parakeet-mlx"))
        );
    }

    #[test]
    fn transcribe_rejects_unknown_engine() {
        let error = parse_transcribe_options(
            vec!["--engine".into(), "nemo".into()],
            &TuiOptions::default(),
        )
        .unwrap_err();
        assert!(error.contains("whisper"));
        assert!(error.contains("parakeet"));
        assert!(error.contains("apple"));
    }

    #[test]
    fn transcribe_parses_generation() {
        let options = parse_transcribe_options(
            vec!["latest".into(), "--generation".into(), "2".into()],
            &TuiOptions::default(),
        )
        .unwrap();
        assert_eq!(options.generation, Some(2));
    }

    #[test]
    fn analyze_parses_generation() {
        let mut defaults = TuiOptions::default();
        defaults.agent = Some("grok".into());
        let options = parse_analyze_options(
            vec![
                "latest".into(),
                "--agent".into(),
                "grok".into(),
                "--generation".into(),
                "2".into(),
            ],
            &defaults,
        )
        .unwrap();
        assert_eq!(options.generation, Some(2));
    }

    #[test]
    fn tui_options_from_config_default_engine_is_platform_default() {
        let options = tui_options_from_config(&RecallConfig::default());
        assert_eq!(options.engine, TranscriptionEngine::default());
        assert!(!options.require_parakeet);
        assert!(!options.require_apple);
        assert!(options.parakeet_bin.is_none());
        assert!(options.whisper_bin.is_none());
    }

    #[test]
    fn tui_options_from_config_explicit_apple_requires_apple() {
        let mut config = RecallConfig::default();
        config.transcription.engine = TranscriptionEngine::Apple;
        config.transcription.engine_specified = true;
        let options = tui_options_from_config(&config);
        assert_eq!(options.engine, TranscriptionEngine::Apple);
        assert!(options.require_apple);
        assert!(!options.require_parakeet);
    }

    #[test]
    fn leading_engine_parakeet_requires_the_parakeet_binary() {
        let (options, remainder) =
            parse_leading_tui_defaults(vec!["--engine".into(), "parakeet".into(), "list".into()])
                .unwrap();
        assert_eq!(options.engine, TranscriptionEngine::Parakeet);
        assert!(options.require_parakeet);
        assert!(!options.require_apple);
        assert_eq!(remainder, vec!["list".to_string()]);
    }

    #[test]
    fn leading_engine_apple_requires_apple_speech() {
        let (options, remainder) =
            parse_leading_tui_defaults(vec!["--engine".into(), "apple".into(), "list".into()])
                .unwrap();
        assert_eq!(options.engine, TranscriptionEngine::Apple);
        assert!(options.require_apple);
        assert!(!options.require_parakeet);
        assert_eq!(remainder, vec!["list".to_string()]);
    }

    #[test]
    fn live_transcript_defaults_on_and_can_be_disabled() {
        let options = TuiOptions::default();
        assert!(options.live_transcript);

        let (options, remainder) =
            parse_leading_tui_defaults(vec!["--no-live-transcript".into(), "list".into()]).unwrap();
        assert!(!options.live_transcript);
        assert_eq!(remainder, vec!["list".to_string()]);

        let (options, _) = parse_leading_tui_defaults(vec!["--live-transcript".into()]).unwrap();
        assert!(options.live_transcript);
    }

    #[test]
    fn tui_options_from_config_can_disable_live_transcript() {
        let mut config = RecallConfig::default();
        config.live_transcription.enabled = Some(false);
        let options = tui_options_from_config(&config);
        assert!(!options.live_transcript);
    }

    #[test]
    fn leading_resume_without_target_means_latest() {
        let (options, remainder) = parse_leading_tui_defaults(vec!["--resume".into()]).unwrap();
        assert_eq!(options.resume, Some(ResumeTarget::Latest));
        assert!(remainder.is_empty());
    }

    #[test]
    fn leading_resume_consumes_a_session_id_and_leaves_subcommands() {
        let (options, remainder) = parse_leading_tui_defaults(vec![
            "--resume".into(),
            "2026-05-26_1921-et-design-sync".into(),
        ])
        .unwrap();
        assert_eq!(
            options.resume,
            Some(ResumeTarget::Named("2026-05-26_1921-et-design-sync".into()))
        );
        assert!(remainder.is_empty());
    }

    #[test]
    fn leading_resume_does_not_swallow_the_next_flag() {
        let (options, remainder) = parse_leading_tui_defaults(vec![
            "--resume".into(),
            "--consent".into(),
            "provided".into(),
        ])
        .unwrap();
        assert_eq!(options.resume, Some(ResumeTarget::Latest));
        assert!(options.consent_noted);
        assert!(remainder.is_empty());
    }

    #[test]
    fn resume_subcommand_parses_a_named_session() {
        let mut options = TuiOptions::default();
        parse_resume_args(vec!["2026-05-26_1921-et-design-sync".into()], &mut options).unwrap();
        assert_eq!(
            options.resume,
            Some(ResumeTarget::Named("2026-05-26_1921-et-design-sync".into()))
        );
    }
}
