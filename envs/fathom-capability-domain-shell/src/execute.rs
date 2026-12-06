mod error;
mod path;
mod real;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::path::PathBuf;

use fathom_capability_domain::CapabilityActionResult;
use serde::Deserialize;

use self::error::ShellError;
use self::path::{ParsedPath, parse_path, resolve_target_dir};
use self::real::{CommandExecution, RealRunOptions, run_command};
use crate::constants::{
    DEFAULT_MAX_STDERR_BYTES, DEFAULT_MAX_STDOUT_BYTES, MAX_COMMAND_BYTES, MAX_ENV_VARS,
    is_valid_env_key,
};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    command: String,
    path: String,
    timeout_ms: Option<u64>,
    env: Option<BTreeMap<String, String>>,
}

pub async fn execute_action(
    action_name: &str,
    args_json: &str,
    workspaces: &BTreeMap<String, PathBuf>,
    default_timeout_ms: u64,
) -> Option<CapabilityActionResult> {
    match action_name {
        "run" => Some(execute_run(args_json, workspaces, default_timeout_ms).await),
        _ => None,
    }
}

async fn execute_run(
    args_json: &str,
    workspaces: &BTreeMap<String, PathBuf>,
    default_timeout_ms: u64,
) -> CapabilityActionResult {
    let args = match parse_args::<RunArgs>(args_json, "shell__run") {
        Ok(args) => args,
        Err(error) => return map_error(&error, None, 0),
    };

    let command = args.command.trim();
    if command.is_empty() {
        let error = ShellError::invalid_args("shell__run.command must be a non-empty string");
        return map_error(&error, None, 0);
    }
    if command.len() > MAX_COMMAND_BYTES {
        let error = ShellError::invalid_args(format!(
            "shell__run.command must be <= {MAX_COMMAND_BYTES} bytes"
        ));
        return map_error(&error, None, 0);
    }

    let parsed = match parse_path(&args.path) {
        Ok(parsed) => parsed,
        Err(error) => return map_error(&error, None, 0),
    };

    let timeout_ms = match args.timeout_ms {
        Some(0) => None,
        Some(ms) => Some(ms),
        None => Some(default_timeout_ms),
    };
    if let Some(0) = timeout_ms {
        let error = ShellError::invalid_args("default shell execution timeout must be > 0");
        return map_error(&error, None, 0);
    }

    let env_overrides = match parse_env_overrides(args.env) {
        Ok(value) => value,
        Err(error) => return map_error(&error, None, 0),
    };

    execute_run_on_path(parsed, command, timeout_ms, env_overrides, workspaces).await
}

async fn execute_run_on_path(
    parsed: ParsedPath,
    command: &str,
    timeout_ms: Option<u64>,
    env_overrides: BTreeMap<String, String>,
    workspaces: &BTreeMap<String, PathBuf>,
) -> CapabilityActionResult {
    let (_base, target_dir) = match resolve_target_dir(workspaces, &parsed) {
        Ok(paths) => paths,
        Err(error) => return map_error(&error, None, 0),
    };

    let options = RealRunOptions {
        timeout_ms,
        env_overrides,
        max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
        max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
    };

    let execution = match run_command(command, &target_dir, &options).await {
        Ok(execution) => execution,
        Err(error) => return map_error(&error, None, 0),
    };

    let formatted = format_execution_output(parsed.normalized_uri(), &execution);
    if execution.timed_out {
        let limit_desc = timeout_ms
            .map(|ms| format!("{ms}ms"))
            .unwrap_or_else(|| "limit".to_string());
        let error = ShellError::timeout(format!("command timed out after {limit_desc}"));
        return map_error(&error, Some(formatted), execution.duration_ms);
    }

    if execution.exit_code != Some(0) {
        let error = ShellError::execution_failed(format!(
            "command exited with status {}",
            format_exit_code(execution.exit_code)
        ));
        return map_error(&error, Some(formatted), execution.duration_ms);
    }

    CapabilityActionResult::success(formatted, execution.duration_ms)
}

fn format_execution_output(cwd_uri: &str, execution: &CommandExecution) -> String {
    let status_label = if execution.timed_out {
        "timeout".to_string()
    } else {
        format_exit_code(execution.exit_code)
    };
    let mut out = format!(
        "cwd: {cwd_uri} | exit_code: {status_label} | duration_ms: {}",
        execution.duration_ms
    );

    if !execution.stdout.text.is_empty() || execution.stdout.truncated_bytes > 0 {
        out.push_str("\n[stdout]\n");
        out.push_str(execution.stdout.text.trim_end_matches('\n'));
        if execution.stdout.truncated_bytes > 0 {
            out.push_str(&format!(
                "\n... [stdout truncated at capture limit; {} bytes omitted]",
                execution.stdout.truncated_bytes
            ));
        }
    }

    if !execution.stderr.text.is_empty() || execution.stderr.truncated_bytes > 0 {
        out.push_str("\n[stderr]\n");
        out.push_str(execution.stderr.text.trim_end_matches('\n'));
        if execution.stderr.truncated_bytes > 0 {
            out.push_str(&format!(
                "\n... [stderr truncated at capture limit; {} bytes omitted]",
                execution.stderr.truncated_bytes
            ));
        }
    }

    if execution.stdout.text.is_empty()
        && execution.stderr.text.is_empty()
        && execution.stdout.truncated_bytes == 0
        && execution.stderr.truncated_bytes == 0
    {
        out.push_str("\n(no output)");
    }

    out
}

fn map_error(
    error: &ShellError,
    output: Option<String>,
    duration_ms: u64,
) -> CapabilityActionResult {
    if matches!(
        error.code(),
        "invalid_args" | "invalid_path" | "workspace_not_attached"
    ) {
        CapabilityActionResult::input_error(error.code(), error.message(), output, duration_ms)
    } else {
        CapabilityActionResult::runtime_error(error.code(), error.message(), output, duration_ms)
    }
}

fn parse_env_overrides(
    env: Option<BTreeMap<String, String>>,
) -> Result<BTreeMap<String, String>, ShellError> {
    let env = env.unwrap_or_default();
    if env.len() > MAX_ENV_VARS {
        return Err(ShellError::invalid_args(format!(
            "shell__run.env supports up to {MAX_ENV_VARS} entries"
        )));
    }

    for key in env.keys() {
        if !is_valid_env_key(key) {
            return Err(ShellError::invalid_args(format!(
                "shell__run.env key `{key}` is invalid (must match [A-Za-z_][A-Za-z0-9_]*)"
            )));
        }
    }

    Ok(env)
}

fn parse_args<T: for<'de> Deserialize<'de>>(
    args_json: &str,
    action_id: &str,
) -> Result<T, ShellError> {
    serde_json::from_str(args_json).map_err(|error| {
        ShellError::invalid_args(format!("{action_id} arguments are invalid: {error}"))
    })
}

fn format_exit_code(code: Option<i32>) -> String {
    code.map(|value| value.to_string())
        .unwrap_or_else(|| "signal".to_string())
}
