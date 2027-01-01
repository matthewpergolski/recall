//! Turns OpenCode's tools off for headless analysis.
//!
//! OpenCode has no flag for this, so deny rules go in `OPENCODE_CONFIG_CONTENT`.
//! The run keeps the agent OpenCode would have picked, so the transcript goes
//! to the same model as before.
//!
//! Saved rules and these rules are merged key by key, saved keys first, and the
//! last matching rule wins. A saved allow rule therefore loses only to a key
//! that the saved settings do not already use, and `***` is such a key. Agent
//! rules also beat top-level rules, so each agent in the settings gets its own.

use std::io::Read;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Map, Value};

use crate::agent_launch::{command_from_prepared, EnvFault, PreparedCommand};

const CONFIG_ENV: &str = "OPENCODE_CONFIG_CONTENT";
const DENY_KEY: &str = "***";
/// OpenCode folds its older `mode` settings into the agents after everything
/// else, so they need a key that comes after `DENY_KEY`.
const MODE_DENY_KEY: &str = "****";
/// Denied even with nothing saved for them: `OPENCODE_PERMISSION` can allow
/// tools again at the top level.
const BUILTIN_AGENTS: [&str; 4] = ["build", "plan", "general", "explore"];
/// A program that hangs or never stops printing must not hold up analysis.
pub const SETTINGS_TIME_LIMIT: Duration = Duration::from_secs(60);
const SETTINGS_SIZE_LIMIT: u64 = 16 * 1024 * 1024;

/// Adds the rules to the child environment. A value that is already set, by
/// `[analysis.opencode]` or else inherited, keeps its other settings.
pub fn deny_opencode_tools(
    prepared: &mut PreparedCommand,
    lookup: &dyn Fn(&str) -> Result<String, EnvFault>,
) -> Result<(), String> {
    let current = match prepared.env.iter().find(|(name, _)| name == CONFIG_ENV) {
        Some((_, value)) => value.clone(),
        None => match lookup(CONFIG_ENV) {
            Ok(value) => value,
            Err(EnvFault::Unset) => String::new(),
            Err(EnvFault::NotUnicode) => return Err(unusable_config_message()),
        },
    };
    let content = tools_off_config(&current, &saved_settings(prepared, SETTINGS_TIME_LIMIT)?)?;
    prepared.env.retain(|(name, _)| name != CONFIG_ENV);
    prepared.env.push((CONFIG_ENV.to_string(), content));
    Ok(())
}

/// The settings OpenCode would run with, read from the same program, folder,
/// and environment. The output can hold keys, so no error repeats it.
fn saved_settings(prepared: &PreparedCommand, time_limit: Duration) -> Result<Value, String> {
    let query = PreparedCommand {
        program: prepared.program.clone(),
        args: ["debug", "config", "--pure"].map(String::from).to_vec(),
        env: prepared.env.clone(),
    };
    printed_within(command_from_prepared(&query), Stdio::null(), time_limit)
        .and_then(|printed| serde_json::from_slice::<Value>(&printed).ok())
        .filter(Value::is_object)
        .ok_or_else(|| {
            format!(
                "opencode: `{} debug config --pure` did not print settings that Recall can read, so Recall cannot turn the tools off. This needs OpenCode 1.x. The transcript was not sent.",
                prepared.program
            )
        })
}

/// What `command` prints, or `None` when it fails, runs past `time_limit`, or
/// is cut off at the size limit before it ends.
pub fn printed_within(
    mut command: Command,
    errors: Stdio,
    time_limit: Duration,
) -> Option<Vec<u8>> {
    let deadline = Instant::now() + time_limit;
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(errors)
        .spawn()
        .ok()?;
    let pipe = child.stdout.take()?;
    let error_pipe = child.stderr.take();
    let (sender, receiver) = mpsc::channel();
    // Read while it runs: a full pipe would block the child.
    thread::spawn(move || {
        let mut printed = Vec::new();
        let read = match error_pipe {
            Some(errors) => pipe
                .chain(errors)
                .take(SETTINGS_SIZE_LIMIT)
                .read_to_end(&mut printed),
            None => pipe.take(SETTINGS_SIZE_LIMIT).read_to_end(&mut printed),
        };
        let _ = sender.send(read.map(|_| printed));
    });
    let status = loop {
        if let Some(status) = child.try_wait().ok()? {
            break status;
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        thread::sleep(Duration::from_millis(20));
    };
    let left = deadline.saturating_duration_since(Instant::now());
    let printed = receiver.recv_timeout(left).ok()?.ok()?;
    status.success().then_some(printed)
}

fn tools_off_config(current: &str, saved: &Value) -> Result<String, String> {
    let mut config: Map<String, Value> = if current.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(current).map_err(|_| unusable_config_message())?
    };
    config.insert("permission".to_string(), json!({ DENY_KEY: "deny" }));

    let mut agents = names(saved, "agent");
    agents.extend(BUILTIN_AGENTS.map(String::from));
    for name in agents {
        set_permission(&mut config, "agent", &name, DENY_KEY);
    }
    for name in names(saved, "mode") {
        set_permission(&mut config, "mode", &name, MODE_DENY_KEY);
    }
    Ok(Value::Object(config).to_string())
}

fn names(settings: &Value, section: &str) -> Vec<String> {
    settings[section]
        .as_object()
        .map(|entries| entries.keys().cloned().collect())
        .unwrap_or_default()
}

/// Replaces `<section>.<name>.permission` and keeps the entry's other settings.
fn set_permission(config: &mut Map<String, Value>, section: &str, name: &str, key: &str) {
    let entries = object_at(
        config
            .entry(section)
            .or_insert_with(|| Value::Object(Map::new())),
    );
    let entry = object_at(
        entries
            .entry(name)
            .or_insert_with(|| Value::Object(Map::new())),
    );
    entry.insert("permission".to_string(), json!({ key: "deny" }));
}

fn object_at(value: &mut Value) -> &mut Map<String, Value> {
    if !value.is_object() {
        *value = Value::Object(Map::new());
    }
    value.as_object_mut().expect("just made an object")
}

/// The value can hold a key, so the message does not repeat it.
fn unusable_config_message() -> String {
    format!(
        "opencode: {CONFIG_ENV} is not a JSON object, so Recall cannot turn the tools off in it"
    )
}

#[cfg(test)]
mod tests {
    use super::{saved_settings, tools_off_config, CONFIG_ENV};
    use crate::agent_launch::PreparedCommand;
    use serde_json::{json, Value};
    use std::time::{Duration, Instant};

    #[test]
    fn analyze_tools_off_covers_saved_agents_and_keeps_their_settings() {
        let current =
            r#"{"model":"a/b","agent":{"mine":{"model":"c/d","permission":{"bash":"allow"}}}}"#;
        let saved = json!({ "agent": { "mine": {}, "other": {} }, "mode": { "plan": {} } });
        let config: Value =
            serde_json::from_str(&tools_off_config(current, &saved).unwrap()).unwrap();
        let deny = json!({ "***": "deny" });
        assert_eq!(config["model"], "a/b");
        assert_eq!(config["agent"]["mine"]["model"], "c/d");
        for name in ["mine", "other", "build", "plan", "general", "explore"] {
            assert_eq!(config["agent"][name]["permission"], deny, "{name}");
        }
        assert_eq!(config["permission"], deny);
        assert_eq!(
            config["mode"]["plan"]["permission"],
            json!({ "****": "deny" })
        );
        assert!(config.get("default_agent").is_none());
    }

    #[test]
    fn analyze_tools_off_refuses_a_config_it_cannot_read() {
        let error = tools_off_config("// hunter2", &json!({})).unwrap_err();
        assert!(error.contains(CONFIG_ENV), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }

    /// Runs `script` as the OpenCode program that is asked for its settings.
    #[cfg(unix)]
    fn settings_from(script: &str, time_limit: Duration) -> Result<Value, String> {
        use std::os::unix::fs::PermissionsExt;

        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let number = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root = std::env::temp_dir().join(format!(
            "recall-opencode-settings-{}-{number}",
            std::process::id()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let program = root.join("opencode");
        std::fs::write(&program, format!("#!/bin/sh\n{script}\n")).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let prepared = PreparedCommand {
            program: program.to_string_lossy().into_owned(),
            args: Vec::new(),
            env: Vec::new(),
        };
        let settings = saved_settings(&prepared, time_limit);
        let _ = std::fs::remove_dir_all(root);
        settings
    }

    #[cfg(unix)]
    #[test]
    fn analyze_tools_off_does_not_wait_for_settings_that_never_come() {
        let started = Instant::now();
        let error = settings_from("exec sleep 15", Duration::from_millis(300)).unwrap_err();
        assert!(error.contains("transcript was not sent"), "{error}");
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[cfg(unix)]
    #[test]
    fn analyze_tools_off_reads_large_settings_up_to_a_limit() {
        let padded = |bytes: u32| {
            settings_from(
                &format!("head -c {bytes} /dev/zero | tr '\\0' ' '; echo '{{\"model\":\"a/b\"}}'"),
                Duration::from_secs(60),
            )
        };
        assert_eq!(padded(1_000_000).unwrap()["model"], "a/b");
        let error = padded(20_000_000).unwrap_err();
        assert!(error.contains("transcript was not sent"), "{error}");
    }
}
