//! Turns OpenCode's tools off for headless analysis.
//!
//! OpenCode has no flag for this, so the rule goes in `OPENCODE_CONFIG_CONTENT`.
//! A top-level `permission` rule alone loses to allow rules in the user's saved
//! settings. The run therefore also gets an agent of its own as the default:
//! no saved rule is written for that name, and its rules are applied last.

use serde_json::{json, Map, Value};

use crate::agent_launch::EnvFault;

const CONFIG_ENV: &str = "OPENCODE_CONFIG_CONTENT";
const ANALYSIS_AGENT: &str = "recall-analysis";

/// Adds the rule to the child environment. A value that is already set, by
/// `[analysis.opencode]` or else inherited, keeps its other settings.
pub fn deny_opencode_tools(
    env: &mut Vec<(String, String)>,
    lookup: &dyn Fn(&str) -> Result<String, EnvFault>,
) -> Result<(), String> {
    let current = match env.iter().position(|(name, _)| name == CONFIG_ENV) {
        Some(index) => env.remove(index).1,
        None => match lookup(CONFIG_ENV) {
            Ok(value) => value,
            Err(EnvFault::Unset) => String::new(),
            Err(EnvFault::NotUnicode) => return Err(unusable_config_message()),
        },
    };
    env.push((CONFIG_ENV.to_string(), tools_off_config(&current)?));
    Ok(())
}

fn tools_off_config(current: &str) -> Result<String, String> {
    let mut config: Map<String, Value> = if current.trim().is_empty() {
        Map::new()
    } else {
        serde_json::from_str(current).map_err(|_| unusable_config_message())?
    };
    let deny_all = json!({ "*": "deny" });
    config.insert("permission".to_string(), deny_all.clone());
    config.insert("default_agent".to_string(), json!(ANALYSIS_AGENT));
    let agents = config.entry("agent").or_insert_with(|| json!({}));
    if !agents.is_object() {
        *agents = json!({});
    }
    agents[ANALYSIS_AGENT] = json!({ "mode": "primary", "permission": deny_all });
    Ok(Value::Object(config).to_string())
}

/// The value can hold a key, so the message does not repeat it.
fn unusable_config_message() -> String {
    format!(
        "opencode: {CONFIG_ENV} is not a JSON object, so Recall cannot turn the tools off in it"
    )
}

#[cfg(test)]
mod tests {
    use super::{deny_opencode_tools, CONFIG_ENV};
    use crate::agent_launch::EnvFault;
    use serde_json::Value;

    #[test]
    fn analyze_tools_off_keeps_an_inherited_opencode_config() {
        let mut env = Vec::new();
        deny_opencode_tools(&mut env, &|_| {
            Ok(r#"{"model":"a/b","agent":{"mine":{"mode":"primary"}}}"#.to_string())
        })
        .unwrap();
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].0, CONFIG_ENV);
        let config: Value = serde_json::from_str(&env[0].1).unwrap();
        assert_eq!(config["model"], "a/b");
        assert_eq!(config["agent"]["mine"]["mode"], "primary");
        assert_eq!(config["permission"]["*"], "deny");
    }

    #[test]
    fn analyze_tools_off_refuses_a_config_it_cannot_read() {
        let mut env = vec![(CONFIG_ENV.to_string(), "// hunter2".to_string())];
        let error = deny_opencode_tools(&mut env, &|_| Err(EnvFault::Unset)).unwrap_err();
        assert!(error.contains(CONFIG_ENV), "{error}");
        assert!(!error.contains("hunter2"), "{error}");
    }
}
