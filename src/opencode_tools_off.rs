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

use std::process::Stdio;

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
    let content = tools_off_config(&current, &saved_settings(prepared)?)?;
    prepared.env.retain(|(name, _)| name != CONFIG_ENV);
    prepared.env.push((CONFIG_ENV.to_string(), content));
    Ok(())
}

/// The settings OpenCode would run with, read from the same program, folder,
/// and environment. The output can hold keys, so no error repeats it.
fn saved_settings(prepared: &PreparedCommand) -> Result<Value, String> {
    let query = PreparedCommand {
        program: prepared.program.clone(),
        args: ["debug", "config", "--pure"].map(String::from).to_vec(),
        env: prepared.env.clone(),
    };
    command_from_prepared(&query)
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| serde_json::from_slice::<Value>(&output.stdout).ok())
        .filter(Value::is_object)
        .ok_or_else(|| {
            format!(
                "opencode: `{} debug config` did not print the settings, so Recall cannot turn the tools off. The transcript was not sent.",
                prepared.program
            )
        })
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
    use super::{tools_off_config, CONFIG_ENV};
    use serde_json::{json, Value};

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
}
