use std::collections::BTreeMap;
use std::path::PathBuf;

use fathom_capability_domain::{ActionError, CapabilityActionResult};
use serde_json::json;

use super::execute_action;

fn expect_output(outcome: &CapabilityActionResult) -> &str {
    match &outcome.outcome {
        Ok(success) => &success.output,
        Err(err) => panic!("expected success outcome, got error: {err:?}"),
    }
}

fn expect_error_code(outcome: &CapabilityActionResult) -> &str {
    match &outcome.outcome {
        Err(ActionError::InputError(err) | ActionError::RuntimeError(err)) => &err.code,
        Ok(success) => panic!("expected error outcome, got success: {}", success.output),
    }
}

fn workspaces_map(alias: &str, root: PathBuf) -> BTreeMap<String, PathBuf> {
    BTreeMap::from([(alias.to_string(), root)])
}

#[test]
fn fs_env_write_defaults_overwrite_true_and_replace_defaults_first() {
    let root = unique_temp_dir("fathom-fs-defaults");
    std::fs::create_dir_all(&root).expect("create temp root");
    let workspaces = workspaces_map("backend", root.clone());

    // Initial write without overwrite succeeds.
    let write1 = execute_action(
        "write",
        r#"{"path":"workspace://backend/notes.txt","content":"a a a"}"#,
        &workspaces,
    )
    .expect("fs_write should dispatch");
    assert!(expect_output(&write1).contains("created"));

    // Second write without overwrite overwrites cleanly by default.
    let write2 = execute_action(
        "write",
        r#"{"path":"workspace://backend/notes.txt","content":"b b b"}"#,
        &workspaces,
    )
    .expect("fs_write overwrite should succeed");
    assert!(expect_output(&write2).contains("overwritten"));

    // Explicit overwrite: false rejects existing file cleanly.
    let write_protected = execute_action(
        "write",
        r#"{"path":"workspace://backend/notes.txt","content":"c","overwrite":false}"#,
        &workspaces,
    )
    .expect("fs_write protected should dispatch");
    assert_eq!(expect_error_code(&write_protected), "already_exists");

    // Replace without explicit `mode` defaults to `"first"`.
    let replace_default = execute_action(
        "replace",
        r#"{"path":"workspace://backend/notes.txt","old":"b","new":"z"}"#,
        &workspaces,
    )
    .expect("fs_replace default should dispatch");
    assert!(expect_output(&replace_default).contains("replaced 1 occurrence(s)"));

    let read_after_first = execute_action(
        "read",
        r#"{"path":"workspace://backend/notes.txt"}"#,
        &workspaces,
    )
    .expect("fs_read should dispatch");
    assert!(expect_output(&read_after_first).contains("1: z b b"));

    let replace_all = execute_action(
        "replace",
        r#"{"path":"workspace://backend/notes.txt","old":"b","new":"x","mode":"all"}"#,
        &workspaces,
    )
    .expect("fs_replace all should dispatch");
    assert!(expect_output(&replace_all).contains("replaced 2 occurrence(s)"));

    let read_after_all = execute_action(
        "read",
        r#"{"path":"workspace://backend/notes.txt"}"#,
        &workspaces,
    )
    .expect("fs_read should dispatch");
    assert!(expect_output(&read_after_all).contains("1: z x x"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fs_env_rejects_escape_absolute_bare_and_unattached_paths() {
    let root = unique_temp_dir("fathom-fs-reject");
    std::fs::create_dir_all(&root).expect("create temp root");
    let workspaces = workspaces_map("backend", root.clone());

    for bad_path in [
        "workspace://backend/../../etc/passwd",
        "/etc/passwd",
        "notes.txt",
        "workspace://unknown/Cargo.toml",
    ] {
        let args = json!({ "path": bad_path }).to_string();
        let outcome = execute_action("read", &args, &workspaces).expect("read should dispatch");
        assert!(
            matches!(outcome.outcome, Err(ActionError::InputError(_))),
            "path `{bad_path}` must fail with InputError"
        );
    }

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fs_env_list_workspaces_returns_canonical_uris_without_host_paths() {
    let root_a = unique_temp_dir("fathom-fs-ws-a");
    let root_b = unique_temp_dir("fathom-fs-ws-b");
    std::fs::create_dir_all(&root_a).expect("create a");
    std::fs::create_dir_all(&root_b).expect("create b");
    let workspaces = BTreeMap::from([
        ("infra".to_string(), root_b.clone()),
        ("backend".to_string(), root_a.clone()),
    ]);

    let outcome = execute_action("list_workspaces", "{}", &workspaces)
        .expect("list_workspaces should dispatch");
    let output = expect_output(&outcome);
    assert!(output.contains("- backend: workspace://backend"));
    assert!(output.contains("- infra: workspace://infra"));
    assert!(!output.contains(&root_a.display().to_string()));
    assert!(!output.contains(&root_b.display().to_string()));

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

#[test]
fn fs_env_read_supports_line_windowing_with_plain_line_numbers() {
    let root = unique_temp_dir("fathom-fs-read-window");
    std::fs::create_dir_all(&root).expect("create temp root");
    std::fs::write(root.join("note.txt"), "a\nb\nc\nd\n").expect("write file");
    let workspaces = workspaces_map("backend", root.clone());

    let outcome = execute_action(
        "read",
        r#"{"path":"workspace://backend/note.txt","offset_line":2,"limit_lines":2}"#,
        &workspaces,
    )
    .expect("filesystem__read should dispatch");
    let output = expect_output(&outcome);
    assert!(output.contains(
        "path: workspace://backend/note.txt | lines: 2-3/4 | bytes: 8 | truncated: true"
    ));
    assert!(output.contains("2: b\n3: c"));

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fs_env_read_rejects_non_utf8_file() {
    let root = unique_temp_dir("fathom-fs-read-non-utf8");
    std::fs::create_dir_all(&root).expect("create temp root");
    std::fs::write(root.join("bin.dat"), [0xffu8, 0xfdu8]).expect("write non utf8");
    let workspaces = workspaces_map("backend", root.clone());

    let outcome = execute_action(
        "read",
        r#"{"path":"workspace://backend/bin.dat"}"#,
        &workspaces,
    )
    .expect("filesystem__read should dispatch");
    assert_eq!(expect_error_code(&outcome), "invalid_encoding");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fs_env_glob_and_search_return_workspace_uris_across_multiple_workspaces() {
    let root_a = unique_temp_dir("fathom-fs-multi-a");
    let root_b = unique_temp_dir("fathom-fs-multi-b");
    std::fs::create_dir_all(root_a.join("src")).expect("create src dir");
    std::fs::create_dir_all(&root_b).expect("create root b");
    std::fs::write(root_a.join("src").join("main.rs"), "fn Main() {}\n").expect("write main");
    std::fs::write(root_a.join("src").join("lib.rs"), "pub fn lib() {}\n").expect("write lib");
    std::fs::write(root_a.join("src").join("note.txt"), "note\n").expect("write note");
    std::fs::write(root_b.join("main.tf"), "resource \"null\" {}\n").expect("write tf");

    let workspaces = BTreeMap::from([
        ("backend".to_string(), root_a.clone()),
        ("infra".to_string(), root_b.clone()),
    ]);

    let glob_out = execute_action(
        "glob",
        r#"{"path":"workspace://backend/src","pattern":"**/*.rs"}"#,
        &workspaces,
    )
    .expect("filesystem__glob should dispatch");
    let glob_text = expect_output(&glob_out);
    assert!(glob_text.contains("workspace://backend/src/main.rs"));
    assert!(glob_text.contains("workspace://backend/src/lib.rs"));
    assert!(!glob_text.contains("workspace://backend/src/note.txt"));

    let search_out = execute_action(
        "search",
        r#"{"path":"workspace://backend/src","pattern":"fn\\s+main\\(","include":["**/*.rs"]}"#,
        &workspaces,
    )
    .expect("filesystem__search should dispatch");
    let search_text = expect_output(&search_out);
    assert!(search_text.contains("workspace://backend/src/main.rs:1:1: fn Main() {}"));

    let read_infra = execute_action(
        "read",
        r#"{"path":"workspace://infra/main.tf"}"#,
        &workspaces,
    )
    .expect("filesystem__read should dispatch");
    assert!(expect_output(&read_infra).contains("resource \"null\" {}"));

    let _ = std::fs::remove_dir_all(&root_a);
    let _ = std::fs::remove_dir_all(&root_b);
}

#[test]
fn fs_env_replace_enforces_expected_replacements() {
    let root = unique_temp_dir("fathom-fs-replace-expected");
    std::fs::create_dir_all(&root).expect("create temp root");
    std::fs::write(root.join("target.txt"), "one one").expect("write file");
    let workspaces = workspaces_map("backend", root.clone());

    let outcome = execute_action(
        "replace",
        r#"{"path":"workspace://backend/target.txt","old":"one","new":"two","mode":"all","expected_replacements":3}"#,
        &workspaces,
    )
    .expect("filesystem__replace should dispatch");
    assert_eq!(expect_error_code(&outcome), "invalid_args");

    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn fs_env_write_respects_create_parents_flag() {
    let root = unique_temp_dir("fathom-fs-write-create-parents");
    std::fs::create_dir_all(&root).expect("create temp root");
    let workspaces = workspaces_map("backend", root.clone());

    let outcome = execute_action(
        "write",
        r#"{"path":"workspace://backend/nested/file.txt","content":"x","create_parents":false}"#,
        &workspaces,
    )
    .expect("filesystem__write should dispatch");
    assert_eq!(expect_error_code(&outcome), "not_found");

    let _ = std::fs::remove_dir_all(&root);
}

fn unique_temp_dir(prefix: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock should be after epoch")
        .as_nanos();
    std::env::temp_dir().join(format!("{prefix}-{nanos}"))
}
