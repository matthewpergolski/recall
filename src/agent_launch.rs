//! Per-built-in launch lines from `[analysis.<id>]`.
//!
//! `command` replaces argv0. `arg` lines are extra argv tokens. `env.NAME`
//! values are expanded when the process is about to start. Recall does not
//! clear the child environment and does not run a shell.

use std::env;
use std::path::Path;
use std::process::Command;

use crate::config::parse_string;

/// Built-in agent ids, in the order `recall agents list` prints them.
pub const BUILTIN_AGENTS: [&str; 6] = ["grok", "cline", "codex", "claude", "opencode", "pi"];

/// The only leading subcommands in the built-in profiles.
const LEADING_SUBCOMMANDS: [&str; 2] = ["exec", "run"];

pub fn is_builtin_agent(id: &str) -> bool {
    BUILTIN_AGENTS.contains(&id)
}

/// Flags, wrapper, and environment for one built-in agent.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgentLaunchConfig {
    /// Replacement for argv0. `None` keeps the built-in program name.
    pub command: Option<String>,
    /// Extra argv tokens, in file order. Not expanded.
    pub args: Vec<String>,
    /// Child environment bindings. A repeated name keeps the last value.
    pub env: Vec<(String, String)>,
    /// Set when an `arg` or `env` value is an array or inline table.
    /// The text names the rule and does not include the value.
    pub error: Option<String>,
}

/// Launch settings for the six built-ins. Unknown ids are not stored.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentLaunchTable {
    slots: [AgentLaunchConfig; 6],
}

impl Default for AgentLaunchTable {
    fn default() -> Self {
        Self {
            slots: std::array::from_fn(|_| AgentLaunchConfig::default()),
        }
    }
}

impl AgentLaunchTable {
    pub fn get(&self, id: &str) -> AgentLaunchConfig {
        slot_index(id)
            .map(|index| self.slots[index].clone())
            .unwrap_or_default()
    }

    pub fn slot_mut(&mut self, id: &str) -> Option<&mut AgentLaunchConfig> {
        slot_index(id).map(|index| &mut self.slots[index])
    }
}

fn slot_index(id: &str) -> Option<usize> {
    BUILTIN_AGENTS.iter().position(|agent| *agent == id)
}

/// Why a `$NAME` lookup cannot supply a value. The value itself is never stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnvFault {
    Unset,
    NotUnicode,
}

/// Program, arguments, and env to apply on top of the inherited environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreparedCommand {
    pub program: String,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

impl PreparedCommand {
    #[cfg(test)]
    pub fn argv(&self) -> Vec<String> {
        let mut argv = Vec::with_capacity(1 + self.args.len());
        argv.push(self.program.clone());
        argv.extend(self.args.iter().cloned());
        argv
    }
}

/// Record one `key = value` line from `[analysis.<id>]`.
pub fn apply_agent_launch_line(
    config: &mut AgentLaunchConfig,
    agent: &str,
    key: &str,
    value: &str,
) {
    if key == "command" {
        if is_bracket_value(value) {
            refuse_bracket(config, agent);
            return;
        }
        if let Some(token) = launch_token(value) {
            config.command = Some(token);
        }
        return;
    }
    if key == "arg" {
        if is_bracket_value(value) {
            refuse_bracket(config, agent);
            return;
        }
        if let Some(token) = launch_token(value) {
            config.args.push(token);
        }
        return;
    }
    if key == "env" {
        if is_bracket_value(value) {
            refuse_bracket(config, agent);
        }
        return;
    }
    let Some(name) = key.strip_prefix("env.") else {
        return;
    };
    if !is_env_name(name) {
        return;
    }
    if is_bracket_value(value) {
        refuse_bracket(config, agent);
        return;
    }
    // An empty quoted value is a real binding, so a later line can clear an
    // earlier one. Arg and command still skip empty tokens.
    let Some(binding) = env_binding_value(value) else {
        return;
    };
    if let Some(existing) = config.env.iter_mut().find(|(key, _)| key == name) {
        existing.1 = binding;
    } else {
        config.env.push((name.to_string(), binding));
    }
}

fn refuse_bracket(config: &mut AgentLaunchConfig, agent: &str) {
    if config.error.is_none() {
        config.error = Some(format!(
            "{agent}: value cannot be an array or inline table. Use one `command` string, one `arg` line per token, and one `env.<NAME>` line per variable."
        ));
    }
}

fn is_bracket_value(value: &str) -> bool {
    matches!(value.trim().as_bytes().first(), Some(b'[' | b'{'))
}

fn is_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return false,
    }
    chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// One env value. Quotes are removed and the text is kept, including an
/// empty string and spaces at either end. A missing value is skipped.
fn env_binding_value(value: &str) -> Option<String> {
    parse_string(value)
}

/// One argv token. Empty and whitespace-only values are skipped.
/// Ends are trimmed; spaces inside a quoted token stay.
fn launch_token(value: &str) -> Option<String> {
    let parsed = parse_string(value)?;
    let trimmed = parsed.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

/// `command` when it is set and non-empty, otherwise the built-in program name.
pub fn resolved_program(builtin: &str, launch: &AgentLaunchConfig) -> String {
    launch
        .command
        .as_deref()
        .filter(|command| !command.is_empty())
        .unwrap_or(builtin)
        .to_string()
}

pub fn process_env_lookup(name: &str) -> Result<String, EnvFault> {
    match env::var(name) {
        Ok(value) => Ok(value),
        Err(env::VarError::NotPresent) => Err(EnvFault::Unset),
        Err(env::VarError::NotUnicode(_)) => Err(EnvFault::NotUnicode),
    }
}

/// A command that contains `/` is a filesystem path. Anything else is a `PATH` name.
pub fn program_is_available(command: &str) -> bool {
    if command.is_empty() {
        return false;
    }
    if command.contains('/') {
        return Path::new(command).exists();
    }
    let Some(path) = env::var_os("PATH") else {
        return false;
    };
    env::split_paths(&path)
        .map(|dir| dir.join(command))
        .any(|candidate| candidate.exists())
}

pub fn missing_program_message(program: &str) -> String {
    if program.contains('/') {
        format!("Missing `{program}`.")
    } else {
        format!("Missing `{program}` on PATH. Install it, or run recall agents doctor.")
    }
}

pub fn command_from_prepared(prepared: &PreparedCommand) -> Command {
    let mut command = Command::new(&prepared.program);
    command.args(&prepared.args);
    for (key, value) in &prepared.env {
        command.env(key, value);
    }
    command
}

/// Build the child command. Returns before any process is started.
///
/// Profile tokens `{prompt}` and `{transcript}` are substituted only in
/// Recall's own arguments. User tokens are copied through as written.
/// They are inserted after a leading `exec` or `run` in the profile, and
/// at the front of the argument list otherwise. The leading-subcommand
/// check uses the profile token, not the substituted prompt text.
pub fn assemble_launch(
    agent: &str,
    builtin_program: &str,
    profile_args: &[&str],
    launch: &AgentLaunchConfig,
    substitutions: &[(&str, &str)],
    lookup: &dyn Fn(&str) -> Result<String, EnvFault>,
) -> Result<PreparedCommand, String> {
    if let Some(error) = &launch.error {
        return Err(error.clone());
    }

    let insert_at = match profile_args.first().copied() {
        Some(token) if LEADING_SUBCOMMANDS.contains(&token) => 1,
        _ => 0,
    };
    let substituted: Vec<String> = profile_args
        .iter()
        .map(|arg| substitute_profile_arg(arg, substitutions))
        .collect();
    let mut args = Vec::with_capacity(substituted.len() + launch.args.len());
    args.extend(substituted[..insert_at].iter().cloned());
    args.extend(launch.args.iter().cloned());
    args.extend(substituted[insert_at..].iter().cloned());

    let mut env = Vec::with_capacity(launch.env.len());
    for (name, value) in &launch.env {
        let expanded = expand_env_value(value, lookup).map_err(|error| match error {
            ExpandError::Unset { name } => {
                format!("{agent}: environment variable {name} is not set")
            }
            ExpandError::NotUnicode { name } => {
                format!("{agent}: environment variable {name} is not valid Unicode")
            }
            ExpandError::Unclosed { name: Some(name) } => {
                format!("{agent}: unclosed environment variable {name}")
            }
            ExpandError::Unclosed { name: None } => {
                format!("{agent}: unclosed environment reference")
            }
        })?;
        env.push((name.clone(), expanded));
    }

    Ok(PreparedCommand {
        program: resolved_program(builtin_program, launch),
        args,
        env,
    })
}

fn substitute_profile_arg(arg: &str, substitutions: &[(&str, &str)]) -> String {
    for (key, value) in substitutions {
        if arg == *key {
            return (*value).to_string();
        }
    }
    arg.to_string()
}

enum ExpandError {
    Unset { name: String },
    NotUnicode { name: String },
    Unclosed { name: Option<String> },
}

/// Expand `$$`, `$NAME`, and `${NAME}` from `lookup`.
/// Any other `$` stays, including `${NAME:-default}` and `$(...)`.
/// An unclosed `${` fails. A referenced name that is unset fails.
/// A name set to an empty string expands to an empty string.
fn expand_env_value(
    input: &str,
    lookup: &dyn Fn(&str) -> Result<String, EnvFault>,
) -> Result<String, ExpandError> {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(pos) = rest.find('$') {
        out.push_str(&rest[..pos]);
        rest = &rest[pos..];
        if let Some(next) = rest.strip_prefix("$$") {
            out.push('$');
            rest = next;
            continue;
        }
        if let Some(name) = braced_name(rest) {
            out.push_str(&lookup_expanded(name, lookup)?);
            rest = &rest[3 + name.len()..];
            continue;
        }
        if rest.starts_with("${") && !rest.contains('}') {
            let name = partial_braced_name(rest);
            return Err(ExpandError::Unclosed { name });
        }
        if let Some(name) = dollar_name(rest) {
            out.push_str(&lookup_expanded(name, lookup)?);
            rest = &rest[1 + name.len()..];
            continue;
        }
        out.push('$');
        rest = &rest[1..];
    }
    out.push_str(rest);
    Ok(out)
}

fn lookup_expanded(
    name: &str,
    lookup: &dyn Fn(&str) -> Result<String, EnvFault>,
) -> Result<String, ExpandError> {
    match lookup(name) {
        Ok(value) => Ok(value),
        Err(EnvFault::Unset) => Err(ExpandError::Unset {
            name: name.to_string(),
        }),
        Err(EnvFault::NotUnicode) => Err(ExpandError::NotUnicode {
            name: name.to_string(),
        }),
    }
}

/// `${NAME}` when `NAME` matches the env-name pattern and the next character is `}`.
fn braced_name(rest: &str) -> Option<&str> {
    let inner = rest.strip_prefix("${")?;
    let len = env_name_len(inner);
    if len == 0 {
        return None;
    }
    inner[len..].starts_with('}').then_some(&inner[..len])
}

fn partial_braced_name(rest: &str) -> Option<String> {
    let inner = rest.strip_prefix("${")?;
    let len = env_name_len(inner);
    (len > 0).then(|| inner[..len].to_string())
}

fn dollar_name(rest: &str) -> Option<&str> {
    let inner = rest.strip_prefix('$')?;
    let len = env_name_len(inner);
    (len > 0).then_some(&inner[..len])
}

fn env_name_len(text: &str) -> usize {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) if first.is_ascii_alphabetic() || first == '_' => {}
        _ => return 0,
    }
    let mut len = 1;
    for ch in chars {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            len += ch.len_utf8();
        } else {
            break;
        }
    }
    len
}

#[cfg(test)]
mod tests {
    use super::{
        apply_agent_launch_line, assemble_launch, program_is_available, AgentLaunchConfig, EnvFault,
    };
    use std::collections::HashMap;
    use std::fs;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, Ordering};

    fn lookup_map<'a>(
        values: &'a HashMap<&'a str, Option<&'a str>>,
    ) -> impl Fn(&str) -> Result<String, EnvFault> + 'a {
        move |name: &str| match values.get(name) {
            Some(Some(value)) => Ok((*value).to_string()),
            Some(None) | None => Err(EnvFault::Unset),
        }
    }

    #[test]
    fn expands_dollar_forms_and_leaves_other_text() {
        let mut values = HashMap::new();
        values.insert("AWS_REGION", Some("us-east-1"));
        values.insert("EMPTY", Some(""));
        let lookup = lookup_map(&values);
        let launch = AgentLaunchConfig {
            env: vec![
                ("A".into(), "$$".into()),
                ("B".into(), "$AWS_REGION".into()),
                ("C".into(), "x${AWS_REGION}!".into()),
                ("D".into(), "$EMPTY".into()),
                ("E".into(), "${AWS_REGION:-us-west-2}".into()),
                ("F".into(), "id$1".into()),
                ("G".into(), "$(whoami)".into()),
                ("H".into(), "pre-$$-post".into()),
            ],
            ..AgentLaunchConfig::default()
        };
        let prepared = assemble_launch("claude", "claude", &[], &launch, &[], &lookup).unwrap();
        let env: HashMap<_, _> = prepared.env.into_iter().collect();
        assert_eq!(env["A"], "$");
        assert_eq!(env["B"], "us-east-1");
        assert_eq!(env["C"], "xus-east-1!");
        assert_eq!(env["D"], "");
        assert_eq!(env["E"], "${AWS_REGION:-us-west-2}");
        assert_eq!(env["F"], "id$1");
        assert_eq!(env["G"], "$(whoami)");
        assert_eq!(env["H"], "pre-$-post");
    }

    #[test]
    fn unset_name_fails_and_does_not_include_another_value() {
        let mut values = HashMap::new();
        values.insert("PLANTED_SECRET_VALUE", Some("hunter2-do-not-leak"));
        let lookup = lookup_map(&values);
        let launch = AgentLaunchConfig {
            command: Some("/no/such/recall-launch-binary".into()),
            env: vec![
                ("OTHER".into(), "$PLANTED_SECRET_VALUE".into()),
                ("AWS_REGION".into(), "${AWS_REGION}".into()),
            ],
            ..AgentLaunchConfig::default()
        };
        let error =
            assemble_launch("claude", "claude", &["--bare"], &launch, &[], &lookup).unwrap_err();
        assert!(error.contains("claude"), "{error}");
        assert!(error.contains("AWS_REGION"), "{error}");
        assert!(!error.contains("hunter2-do-not-leak"), "{error}");
        assert!(!error.contains("/no/such/recall-launch-binary"), "{error}");
    }

    #[test]
    fn unclosed_brace_fails_and_names_the_variable() {
        let empty = HashMap::new();
        let lookup = lookup_map(&empty);
        let launch = AgentLaunchConfig {
            env: vec![("TOKEN".into(), "pre-${AWS_REGION".into())],
            ..AgentLaunchConfig::default()
        };
        let error = assemble_launch("grok", "grok", &[], &launch, &[], &lookup).unwrap_err();
        assert!(error.contains("grok"), "{error}");
        assert!(error.contains("AWS_REGION"), "{error}");
        assert!(!error.contains("pre-"), "{error}");
    }

    #[test]
    fn bare_unclosed_brace_fails_without_a_value() {
        let empty = HashMap::new();
        let lookup = lookup_map(&empty);
        let launch = AgentLaunchConfig {
            env: vec![("TOKEN".into(), "${".into())],
            ..AgentLaunchConfig::default()
        };
        let error = assemble_launch("pi", "pi", &[], &launch, &[], &lookup).unwrap_err();
        assert!(error.contains("pi"), "{error}");
        assert!(error.contains("unclosed"), "{error}");
        assert!(!error.contains("${"), "{error}");
    }

    #[test]
    fn user_tokens_are_not_substituted_or_expanded() {
        let mut values = HashMap::new();
        values.insert("AWS_REGION", Some("us-east-1"));
        let lookup = lookup_map(&values);
        let launch = AgentLaunchConfig {
            args: vec!["{prompt}".into(), "$AWS_REGION".into()],
            ..AgentLaunchConfig::default()
        };
        let prepared = assemble_launch(
            "codex",
            "codex",
            &["exec", "{prompt}"],
            &launch,
            &[("{prompt}", "the real prompt")],
            &lookup,
        )
        .unwrap();
        assert_eq!(
            prepared.argv(),
            vec![
                "codex".to_string(),
                "exec".to_string(),
                "{prompt}".to_string(),
                "$AWS_REGION".to_string(),
                "the real prompt".to_string(),
            ]
        );
    }

    #[test]
    fn transcript_token_is_substituted_in_profile_args_only() {
        let empty = HashMap::new();
        let lookup = lookup_map(&empty);
        let launch = AgentLaunchConfig {
            args: vec!["{transcript}".into()],
            ..AgentLaunchConfig::default()
        };
        let prepared = assemble_launch(
            "opencode",
            "opencode",
            &["run", "{transcript}", "{prompt}"],
            &launch,
            &[("{prompt}", "PROMPT"), ("{transcript}", "TRANSCRIPT.md")],
            &lookup,
        )
        .unwrap();
        assert_eq!(
            prepared.argv(),
            vec![
                "opencode".to_string(),
                "run".to_string(),
                "{transcript}".to_string(),
                "TRANSCRIPT.md".to_string(),
                "PROMPT".to_string(),
            ]
        );
    }

    #[test]
    fn prompt_text_that_matches_a_subcommand_does_not_move_the_splice() {
        let empty = HashMap::new();
        let lookup = lookup_map(&empty);
        let launch = AgentLaunchConfig {
            args: vec!["--model".into()],
            ..AgentLaunchConfig::default()
        };
        let prepared = assemble_launch(
            "codex",
            "codex",
            &["{prompt}"],
            &launch,
            &[("{prompt}", "exec")],
            &lookup,
        )
        .unwrap();
        assert_eq!(
            prepared.argv(),
            vec![
                "codex".to_string(),
                "--model".to_string(),
                "exec".to_string(),
            ]
        );
    }

    #[test]
    fn bracket_error_fails_before_env_expansion() {
        let mut config = AgentLaunchConfig::default();
        apply_agent_launch_line(&mut config, "claude", "arg", r#"["--model", "x"]"#);
        apply_agent_launch_line(
            &mut config,
            "claude",
            "env",
            r#"{ AWS_REGION = "hunter2-do-not-leak" }"#,
        );
        assert!(config.args.is_empty());
        assert!(config.env.is_empty());
        let lookup = |_name: &str| -> Result<String, EnvFault> {
            panic!("env lookup must not run when the config is refused");
        };
        let error =
            assemble_launch("claude", "claude", &["--bare"], &config, &[], &lookup).unwrap_err();
        assert!(error.contains("one `arg` line per token"), "{error}");
        assert!(
            error.contains("one `env.<NAME>` line per variable"),
            "{error}"
        );
        assert!(!error.contains("hunter2-do-not-leak"), "{error}");
        assert!(!error.contains("--model"), "{error}");
    }

    #[test]
    fn path_command_uses_the_filesystem_and_a_name_uses_path() {
        assert!(program_is_available("sh"));
        assert!(!program_is_available("recall-launch-no-such-binary"));

        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let path: PathBuf =
            std::env::temp_dir().join(format!("recall-launch-bin-{}-{id}", std::process::id()));
        fs::write(&path, b"#!/bin/sh\n").unwrap();
        assert!(program_is_available(&path.display().to_string()));
        let missing = path.with_extension("missing");
        assert!(!program_is_available(&missing.display().to_string()));
        let _ = fs::remove_file(&path);
    }

    static NEXT_ID: AtomicU64 = AtomicU64::new(0);
}
