use std::fs;
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::session::{logs_dir, state_dir};

pub fn stop_system_path(session_dir: &Path) -> PathBuf {
    state_dir(session_dir).join("stop-system")
}

#[derive(Debug, Clone, Deserialize)]
pub struct SystemEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub path: Option<String>,
    #[serde(rename = "elapsedSeconds")]
    pub elapsed_seconds: Option<f64>,
    #[serde(rename = "levelDb")]
    pub level_db: Option<f32>,
    pub message: Option<String>,
    #[serde(default)]
    pub text: Option<String>,
    #[serde(default)]
    pub volatile: Option<bool>,
    #[serde(default)]
    #[allow(dead_code)]
    pub revision: Option<u64>,
}

pub struct SystemRecorder {
    child: Child,
    stop_file: PathBuf,
    receiver: Receiver<SystemEvent>,
    /// Test harnesses are `sleep` children. Stop them immediately.
    #[cfg(test)]
    fast_stop: bool,
}

impl SystemRecorder {
    pub fn start(session_dir: &Path, output_name: &str, live_transcript: bool) -> io::Result<Self> {
        let state_dir = state_dir(session_dir);
        fs::create_dir_all(&state_dir)?;
        let stop_file = stop_system_path(session_dir);
        if stop_file.exists() {
            fs::remove_file(&stop_file)?;
        }

        let mut child = spawn_helper(session_dir, &stop_file, output_name, live_transcript)?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("failed to capture recall-capture stdout"))?;
        let (sender, receiver) = mpsc::channel();

        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str::<SystemEvent>(&line) {
                    let _ = sender.send(event);
                }
            }
        });

        Ok(Self {
            child,
            stop_file,
            receiver,
            #[cfg(test)]
            fast_stop: false,
        })
    }

    /// A live child and a channel, so tests can push events without the Swift helper.
    #[cfg(test)]
    pub(crate) fn harness() -> (Self, std::sync::mpsc::Sender<SystemEvent>) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let child = Command::new("sleep")
            .arg("120")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("sleep for call harness");
        let (sender, receiver) = mpsc::channel();
        let stop_file =
            std::env::temp_dir().join(format!("recall-call-harness-{}-{id}", std::process::id()));
        (
            Self {
                child,
                stop_file,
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
        let mut child = spawn_helper(session_dir, &self.stop_file, output_name, live_transcript)?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| io::Error::other("failed to capture recall-capture stdout"))?;
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().map_while(Result::ok) {
                if let Ok(event) = serde_json::from_str::<SystemEvent>(&line) {
                    let _ = sender.send(event);
                }
            }
        });
        self.child = child;
        self.receiver = receiver;
        Ok(())
    }

    pub fn drain_events(&mut self) -> Vec<SystemEvent> {
        let mut events = Vec::new();
        while let Ok(event) = self.receiver.try_recv() {
            events.push(event);
        }
        events
    }

    pub fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.child.try_wait()
    }

    pub fn stop(&mut self) -> io::Result<()> {
        #[cfg(test)]
        if self.fast_stop {
            if self.child.try_wait()?.is_none() {
                self.child.kill()?;
                let _ = self.child.wait();
            }
            let _ = fs::remove_file(&self.stop_file);
            return Ok(());
        }

        if self.child.try_wait()?.is_some() {
            let _ = fs::remove_file(&self.stop_file);
            return Ok(());
        }

        fs::write(&self.stop_file, b"stop")?;
        let deadline = Instant::now() + Duration::from_secs(2);

        while Instant::now() < deadline {
            if self.child.try_wait()?.is_some() {
                let _ = fs::remove_file(&self.stop_file);
                return Ok(());
            }
            thread::sleep(Duration::from_millis(50));
        }

        self.child.kill()?;
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.stop_file);
        Ok(())
    }
}

impl Drop for SystemRecorder {
    fn drop(&mut self) {
        let _ = self.stop();
    }
}

fn spawn_helper(
    session_dir: &Path,
    stop_file: &Path,
    output_name: &str,
    live_transcript: bool,
) -> io::Result<Child> {
    let helper_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("capture-helper");

    let mut command = if let Some(binary) = helper_binary(&helper_dir) {
        let mut command = Command::new(binary);
        command.arg("record-audio-tap");
        command
    } else {
        let mut command = Command::new("swift");
        command
            .arg("run")
            .arg("recall-capture")
            .arg("record-audio-tap")
            .current_dir(&helper_dir);
        command
    };

    command
        .arg("--session-dir")
        .arg(session_dir)
        .arg("--stop-file")
        .arg(stop_file)
        .arg("--output-name")
        .arg(output_name)
        .stdout(Stdio::piped())
        .stderr(helper_stderr(session_dir, "call.log"));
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

    #[test]
    fn helper_stderr_log_lives_under_recall_logs() {
        let session = std::env::temp_dir().join(format!(
            "recall-call-log-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0)
        ));
        assert_eq!(
            stop_system_path(&session),
            session.join(".recall/state/stop-system")
        );
        let _ = helper_stderr(&session, "call.log");
        assert!(session.join(".recall/logs/call.log").exists());
        let _ = fs::remove_dir_all(session);
    }
}
