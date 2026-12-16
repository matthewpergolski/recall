use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::session::{logs_dir, state_dir};

#[derive(Debug, Clone, Deserialize)]
pub struct MicEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub path: Option<String>,
    #[serde(rename = "elapsedSeconds")]
    pub elapsed_seconds: Option<f64>,
    #[serde(rename = "levelDb")]
    pub level_db: Option<f32>,
    pub message: Option<String>,
    #[serde(rename = "deviceName")]
    pub device_name: Option<String>,
    #[serde(rename = "deviceID")]
    pub device_id: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub volatile: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    pub revision: Option<u64>,
}

pub struct MicRecorder {
    child: Child,
    stop_file: PathBuf,
    mute_file: PathBuf,
    receiver: Receiver<MicEvent>,
    /// Test harnesses are `sleep` children. Stop them immediately.
    #[cfg(test)]
    fast_stop: bool,
}

pub fn mute_mic_path(session_dir: &Path) -> PathBuf {
    state_dir(session_dir).join("mute-mic")
}

pub fn stop_mic_path(session_dir: &Path) -> PathBuf {
    state_dir(session_dir).join("stop-mic")
}

pub fn set_mute_mic(session_dir: &Path, muted: bool) -> io::Result<()> {
    let path = mute_mic_path(session_dir);
    if muted {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, b"mute")
    } else {
        clear_mute_mic(session_dir);
        Ok(())
    }
}

pub fn clear_mute_mic(session_dir: &Path) {
    let _ = fs::remove_file(mute_mic_path(session_dir));
}

fn prepare_control_files(session_dir: &Path) -> io::Result<(PathBuf, PathBuf)> {
    fs::create_dir_all(state_dir(session_dir))?;
    let stop_file = stop_mic_path(session_dir);
    let mute_file = mute_mic_path(session_dir);
    if stop_file.exists() {
        fs::remove_file(&stop_file)?;
    }
    if mute_file.exists() {
        fs::remove_file(&mute_file)?;
    }
    Ok((stop_file, mute_file))
}

impl MicRecorder {
    pub fn start(session_dir: &Path, output_name: &str, live_transcript: bool) -> io::Result<Self> {
        let (stop_file, mute_file) = prepare_control_files(session_dir)?;

        let mut child = spawn_helper(
            session_dir,
            &stop_file,
            &mute_file,
            output_name,
            live_transcript,
        )?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("failed to capture recall-capture stdout"))?;
        let (sender, receiver) = mpsc::channel();

        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str::<MicEvent>(&line) {
                    let _ = sender.send(event);
                }
            }
        });

        Ok(Self {
            child,
            stop_file,
            mute_file,
            receiver,
            #[cfg(test)]
            fast_stop: false,
        })
    }

    /// A live child and a channel, so tests can push events without the Swift helper.
    #[cfg(test)]
    pub(crate) fn harness() -> (Self, std::sync::mpsc::Sender<MicEvent>) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let child = Command::new("sleep")
            .arg("120")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sleep for mic harness");
        let (sender, receiver) = mpsc::channel();
        let stop_file =
            std::env::temp_dir().join(format!("recall-mic-harness-{}-{id}", std::process::id()));
        let mute_file = std::env::temp_dir().join(format!(
            "recall-mic-harness-mute-{}-{id}",
            std::process::id()
        ));
        (
            Self {
                child,
                stop_file,
                mute_file,
                receiver,
                fast_stop: true,
            },
            sender,
        )
    }

    pub fn respawn(
        &mut self,
        session_dir: &Path,
        output_name: &str,
        live_transcript: bool,
    ) -> io::Result<()> {
        let _ = self.child.try_wait();
        let mut child = spawn_helper(
            session_dir,
            &self.stop_file,
            &self.mute_file,
            output_name,
            live_transcript,
        )?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("failed to capture recall-capture stdout"))?;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str::<MicEvent>(&line) {
                    let _ = sender.send(event);
                }
            }
        });
        self.child = child;
        self.receiver = receiver;
        Ok(())
    }

    pub fn drain_events(&mut self) -> Vec<MicEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.receiver.try_recv() {
            events.push(event);
        }
        events
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn set_muted(&self, muted: bool) -> io::Result<()> {
        if muted {
            fs::write(&self.mute_file, b"mute")
        } else if self.mute_file.exists() {
            fs::remove_file(&self.mute_file)
        } else {
            Ok(())
        }
    }

    pub fn stop(&mut self) -> io::Result<()> {
        let result = self.stop_child();
        self.clear_control_files();
        result
    }

    fn stop_child(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fast_stop {
            if self.child.try_wait()?.is_none() {
                self.child.kill()?;
                let _ = self.child.wait();
            }
            return Ok(());
        }

        if self.child.try_wait()?.is_some() {
            return Ok(());
        }

        fs::write(&self.stop_file, b"stop")?;
        let deadline = Instant::now() + Duration::from_secs(2);

        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }

        self.child.kill()?;
        let _ = self.child.wait();
        Ok(())
    }

    fn clear_control_files(&self) {
        let _ = fs::remove_file(&self.stop_file);
        let _ = fs::remove_file(&self.mute_file);
    }
}

impl Drop for MicRecorder {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn spawn_helper(
    session_dir: &Path,
    stop_file: &Path,
    mute_file: &Path,
    output_name: &str,
    live_transcript: bool,
) -> io::Result<Child> {
    let helper_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("capture-helper");

    let mut command = if let Some(binary) = helper_binary(&helper_dir) {
        let mut command = Command::new(binary);
        command.arg("record-mic");
        command
    } else {
        let mut command = Command::new("swift");
        command
            .arg("run")
            .arg("recall-capture")
            .arg("record-mic")
            .current_dir(&helper_dir);
        command
    };

    command
        .arg("--session-dir")
        .arg(session_dir)
        .arg("--stop-file")
        .arg(stop_file)
        .arg("--mute-file")
        .arg(mute_file)
        .arg("--output-name")
        .arg(output_name)
        .stdout(Stdio::piped())
        .stderr(helper_stderr(session_dir, "mic.log"));
    if live_transcript {
        command.arg("--live-transcript");
    }

    command.spawn()
}

fn helper_stderr(session_dir: &Path, file_name: &str) -> Stdio {
    let dir = logs_dir(session_dir);
    if fs::create_dir_all(&dir).is_err() {
        return Stdio::null();
    }
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(file_name))
        .map(Stdio::from)
        .unwrap_or_else(|_| Stdio::null())
}

fn helper_binary(helper_dir: &Path) -> Option<PathBuf> {
    [
        helper_dir.join(".build/debug/recall-capture"),
        helper_dir.join(".build/arm64-apple-macosx/debug/recall-capture"),
        helper_dir.join(".build/x86_64-apple-macosx/debug/recall-capture"),
    ]
    .into_iter()
    .find(|path| path.exists())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unique_session(label: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "recall-mic-mute-{label}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ))
    }

    #[test]
    fn helper_stderr_log_lives_under_recall_logs() {
        let session = unique_session("logs");
        assert_eq!(
            logs_dir(&session).join("mic.log"),
            session.join(".recall/logs/mic.log")
        );
        let _ = helper_stderr(&session, "mic.log");
        assert!(session.join(".recall/logs/mic.log").exists());
        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn leftover_mute_file_is_deleted_before_a_new_take() {
        let session = unique_session("leftover");
        fs::create_dir_all(state_dir(&session)).unwrap();
        let mute_path = mute_mic_path(&session);
        let stop_path = stop_mic_path(&session);
        fs::write(&mute_path, b"mute").unwrap();
        fs::write(&stop_path, b"stop").unwrap();
        assert!(mute_path.exists());
        assert!(stop_path.exists());

        let (stop_file, mute_file) = prepare_control_files(&session).unwrap();
        assert_eq!(stop_file, stop_path);
        assert_eq!(mute_file, mute_path);
        assert!(!mute_path.exists());
        assert!(!stop_path.exists());

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn set_mute_mic_creates_and_clears_the_control_file() {
        let session = unique_session("toggle");
        let mute_path = mute_mic_path(&session);
        assert!(!mute_path.exists());

        set_mute_mic(&session, true).unwrap();
        assert_eq!(fs::read_to_string(&mute_path).unwrap(), "mute");

        set_mute_mic(&session, false).unwrap();
        assert!(!mute_path.exists());

        clear_mute_mic(&session);
        assert!(!mute_path.exists());

        let _ = fs::remove_dir_all(session);
    }

    #[test]
    fn parses_live_transcript_event() {
        let event: MicEvent = serde_json::from_str(
            r#"{"elapsedSeconds":2.1,"revision":3,"source":"mic","text":"Please schedule the review","type":"live_transcript","volatile":true}"#,
        )
        .unwrap();
        assert_eq!(event.event_type, "live_transcript");
        assert_eq!(event.text.as_deref(), Some("Please schedule the review"));
        assert_eq!(event.volatile, Some(true));
        assert_eq!(event.revision, Some(3));
        assert_eq!(event.elapsed_seconds, Some(2.1));
    }
}
