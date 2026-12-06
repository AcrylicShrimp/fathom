use std::collections::BTreeMap;
use std::path::PathBuf;

use fathom_capability_domain::{ActionError, CapabilityActionResult};
use serde_json::json;

use super::execute_action;

fn expect_success_output(outcome: &CapabilityActionResult) -> &str {
    match &outcome.outcome {
        Ok(success) => &success.output,
        Err(err) => panic!("expected success, got error: {err:?}"),
    }
}

fn workspaces_map(alias: &str, root: PathBuf) -> BTreeMap<String, PathBuf> {
    BTreeMap::from([(alias.to_string(), root)])
}

#[cfg(unix)]
#[tokio::test]
async fn shell_run_echo_succeeds_and_returns_workspace_uri() {
    let root = unique_temp_dir("fathom-shell-echo");
    std::fs::create_dir_all(root.join("sub")).expect("create temp root");

    let args = json!({
        "command": "printf 'hello'",
        "path": "workspace://backend/sub",
    });
    let outcome = execute_action(
        "run",
        args.to_string().as_str(),
        &workspaces_map("backend", root.clone()),
        20_000,
    )
    .await
    .expect("shell__run should dispatch");
    let output = expect_success_output(&outcome);
    assert!(output.contains("cwd: workspace://backend/sub | exit_code: 0"));
    assert!(output.contains("[stdout]\nhello"));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn shell_run_non_zero_exit_fails_with_output() {
    let root = unique_temp_dir("fathom-shell-nonzero");
    std::fs::create_dir_all(&root).expect("create temp root");

    let args = json!({
        "command": "echo 'nope' 1>&2; exit 7",
        "path": "workspace://backend",
    });
    let outcome = execute_action(
        "run",
        args.to_string().as_str(),
        &workspaces_map("backend", root.clone()),
        20_000,
    )
    .await
    .expect("shell__run should dispatch");
    match outcome.outcome {
        Err(ActionError::RuntimeError(err)) => {
            assert_eq!(err.code, "execution_failed");
            let out = err.output.expect("failure should preserve output");
            assert!(out.contains("exit_code: 7"));
            assert!(out.contains("[stderr]\nnope"));
        }
        other => panic!("expected RuntimeError, got {other:?}"),
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn shell_run_timeout_fails_and_zero_disables_timeout() {
    let root = unique_temp_dir("fathom-shell-timeout");
    std::fs::create_dir_all(&root).expect("create temp root");

    let args = json!({
        "command": "sleep 1",
        "path": "workspace://backend",
        "timeout_ms": 15,
    });
    let outcome = execute_action(
        "run",
        args.to_string().as_str(),
        &workspaces_map("backend", root.clone()),
        20_000,
    )
    .await
    .expect("shell__run should dispatch");
    match outcome.outcome {
        Err(ActionError::RuntimeError(err)) => {
            assert_eq!(err.code, "timeout");
            assert!(
                err.output
                    .unwrap_or_default()
                    .contains("exit_code: timeout")
            );
        }
        other => panic!("expected RuntimeError timeout, got {other:?}"),
    }

    // timeout_ms: 0 runs past default 5ms timeout cleanly!
    let unlimited_args = json!({
        "command": "sleep 0.05; echo done",
        "path": "workspace://backend",
        "timeout_ms": 0,
    });
    let unlimited_outcome = execute_action(
        "run",
        unlimited_args.to_string().as_str(),
        &workspaces_map("backend", root.clone()),
        5,
    )
    .await
    .expect("shell__run unlimited should dispatch");
    assert!(expect_success_output(&unlimited_outcome).contains("done"));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn shell_run_rejects_escape_absolute_bare_and_unattached_paths() {
    let root = unique_temp_dir("fathom-shell-reject");
    std::fs::create_dir_all(&root).expect("create temp root");
    let workspaces = workspaces_map("backend", root.clone());

    for bad_path in [
        "workspace://backend/../../",
        "/tmp",
        ".",
        "workspace://unknown",
    ] {
        let args = json!({
            "command": "pwd",
            "path": bad_path,
        });
        let outcome = execute_action("run", args.to_string().as_str(), &workspaces, 20_000)
            .await
            .expect("shell__run should dispatch");
        assert!(
            matches!(outcome.outcome, Err(ActionError::InputError(_))),
            "path `{bad_path}` must fail with InputError"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn shell_run_applies_env_overrides() {
    let root = unique_temp_dir("fathom-shell-env");
    std::fs::create_dir_all(&root).expect("create temp root");

    let args = json!({
        "command": "printf '%s' \"$FATHOM_TEST_VAR\"",
        "path": "workspace://backend",
        "env": {
            "FATHOM_TEST_VAR": "value-from-env"
        }
    });
    let outcome = execute_action(
        "run",
        args.to_string().as_str(),
        &workspaces_map("backend", root.clone()),
        20_000,
    )
    .await
    .expect("shell__run should dispatch");
    assert!(expect_success_output(&outcome).contains("value-from-env"));

    let _ = std::fs::remove_dir_all(&root);
}

#[cfg(unix)]
#[tokio::test]
async fn shell_run_truncates_huge_stdout() {
    let root = unique_temp_dir("fathom-shell-truncate");
    std::fs::create_dir_all(&root).expect("create temp root");

    let args = json!({
        "command": "dd if=/dev/zero bs=1024 count=270 2>/dev/null | tr '\\0' 'a'",
        "path": "workspace://backend",
    });
    let outcome = execute_action(
        "run",
        args.to_string().as_str(),
        &workspaces_map("backend", root.clone()),
        20_000,
    )
    .await
    .expect("shell__run should dispatch");
    let output = expect_success_output(&outcome);
    assert!(output.contains("stdout truncated at capture limit"));

    let _ = std::fs::remove_dir_all(&root);
}

fn unique_temp_dir(prefix: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{nanos}"))
}
