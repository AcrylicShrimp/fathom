mod common;
mod error;
mod glob;
mod list;
mod path;
mod read;
mod replace;
mod search;
mod write;

use std::collections::BTreeMap;
use std::path::PathBuf;

use fathom_capability_domain::CapabilityActionResult;
use fathom_protocol::format_workspace_uri;
use serde::Deserialize;

use self::error::FsError;
use self::glob::GlobOptions;
use self::list::ListOptions;
use self::path::parse_path;
use self::read::ReadOptions;
use self::search::SearchOptions;

const LIST_DEFAULT_MAX_ENTRIES: usize = 200;
const LIST_MAX_ENTRIES_CAP: usize = 5_000;
const READ_DEFAULT_OFFSET_LINE: usize = 1;
const READ_DEFAULT_LIMIT_LINES: usize = 200;
const READ_MAX_LIMIT_LINES: usize = 2_000;
const GLOB_DEFAULT_MAX_RESULTS: usize = 500;
const GLOB_MAX_RESULTS_CAP: usize = 5_000;
const SEARCH_DEFAULT_MAX_RESULTS: usize = 200;
const SEARCH_MAX_RESULTS_CAP: usize = 10_000;

#[derive(Debug, Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
enum ReplaceMode {
    #[default]
    First,
    All,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListWorkspacesArgs {}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ListArgs {
    path: String,
    recursive: Option<bool>,
    max_entries: Option<u64>,
    include_hidden: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadArgs {
    path: String,
    offset_line: Option<u64>,
    limit_lines: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct WriteArgs {
    path: String,
    content: String,
    overwrite: Option<bool>,
    create_parents: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReplaceArgs {
    path: String,
    old: String,
    new: String,
    #[serde(default)]
    mode: ReplaceMode,
    expected_replacements: Option<u64>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct GlobArgs {
    pattern: String,
    path: String,
    max_results: Option<u64>,
    include_hidden: Option<bool>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SearchArgs {
    pattern: String,
    path: String,
    include: Option<Vec<String>>,
    max_results: Option<u64>,
    case_sensitive: Option<bool>,
}

pub fn execute_action(
    action_name: &str,
    args_json: &str,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Option<CapabilityActionResult> {
    match action_name {
        "list_workspaces" => Some(execute_list_workspaces(args_json, workspaces)),
        "list" => Some(execute_list(args_json, workspaces)),
        "read" => Some(execute_read(args_json, workspaces)),
        "write" => Some(execute_write(args_json, workspaces)),
        "replace" => Some(execute_replace(args_json, workspaces)),
        "glob" => Some(execute_glob(args_json, workspaces)),
        "search" => Some(execute_search(args_json, workspaces)),
        _ => None,
    }
}

fn execute_list_workspaces(
    args_json: &str,
    workspaces: &BTreeMap<String, PathBuf>,
) -> CapabilityActionResult {
    if let Err(error) = parse_args::<ListWorkspacesArgs>(args_json, "filesystem__list_workspaces") {
        return map_error(error);
    }

    if workspaces.is_empty() {
        return CapabilityActionResult::success("workspaces (0): (none attached)", 0);
    }

    let mut out = format!("workspaces ({}):", workspaces.len());
    for alias in workspaces.keys() {
        out.push_str(&format!(
            "\n- {alias}: {}",
            format_workspace_uri(alias, ".")
        ));
    }
    CapabilityActionResult::success(out, 0)
}

fn execute_list(args_json: &str, workspaces: &BTreeMap<String, PathBuf>) -> CapabilityActionResult {
    let args = match parse_args::<ListArgs>(args_json, "filesystem__list") {
        Ok(args) => args,
        Err(error) => return map_error(error),
    };
    let parsed = match parse_path(&args.path) {
        Ok(parsed) => parsed,
        Err(error) => return map_error(error),
    };
    let options = match parse_list_options(args) {
        Ok(options) => options,
        Err(error) => return map_error(error),
    };

    finalize_outcome(list::list(&parsed, options, workspaces))
}

fn execute_read(args_json: &str, workspaces: &BTreeMap<String, PathBuf>) -> CapabilityActionResult {
    let args = match parse_args::<ReadArgs>(args_json, "filesystem__read") {
        Ok(args) => args,
        Err(error) => return map_error(error),
    };
    let parsed = match parse_path(&args.path) {
        Ok(parsed) => parsed,
        Err(error) => return map_error(error),
    };
    let options = match parse_read_options(args) {
        Ok(options) => options,
        Err(error) => return map_error(error),
    };

    finalize_outcome(read::read(&parsed, options, workspaces))
}

fn execute_write(
    args_json: &str,
    workspaces: &BTreeMap<String, PathBuf>,
) -> CapabilityActionResult {
    let args = match parse_args::<WriteArgs>(args_json, "filesystem__write") {
        Ok(args) => args,
        Err(error) => return map_error(error),
    };
    let parsed = match parse_path(&args.path) {
        Ok(parsed) => parsed,
        Err(error) => return map_error(error),
    };

    finalize_outcome(write::write(
        &parsed,
        &args.content,
        args.overwrite.unwrap_or(true),
        args.create_parents.unwrap_or(true),
        workspaces,
    ))
}

fn execute_replace(
    args_json: &str,
    workspaces: &BTreeMap<String, PathBuf>,
) -> CapabilityActionResult {
    let args = match parse_args::<ReplaceArgs>(args_json, "filesystem__replace") {
        Ok(args) => args,
        Err(error) => return map_error(error),
    };
    let parsed = match parse_path(&args.path) {
        Ok(parsed) => parsed,
        Err(error) => return map_error(error),
    };
    let expected_replacements = match parse_optional_usize(
        args.expected_replacements,
        "filesystem__replace",
        "expected_replacements",
        0,
        usize::MAX,
    ) {
        Ok(value) => value,
        Err(error) => return map_error(error),
    };

    finalize_outcome(replace::replace(
        &parsed,
        &args.old,
        &args.new,
        args.mode,
        expected_replacements,
        workspaces,
    ))
}

fn execute_glob(args_json: &str, workspaces: &BTreeMap<String, PathBuf>) -> CapabilityActionResult {
    let args = match parse_args::<GlobArgs>(args_json, "filesystem__glob") {
        Ok(args) => args,
        Err(error) => return map_error(error),
    };
    let parsed = match parse_path(&args.path) {
        Ok(parsed) => parsed,
        Err(error) => return map_error(error),
    };
    let options = match parse_glob_options(args.max_results, args.include_hidden) {
        Ok(options) => options,
        Err(error) => return map_error(error),
    };

    finalize_outcome(glob::glob(&parsed, &args.pattern, options, workspaces))
}

fn execute_search(
    args_json: &str,
    workspaces: &BTreeMap<String, PathBuf>,
) -> CapabilityActionResult {
    let args = match parse_args::<SearchArgs>(args_json, "filesystem__search") {
        Ok(args) => args,
        Err(error) => return map_error(error),
    };
    let parsed = match parse_path(&args.path) {
        Ok(parsed) => parsed,
        Err(error) => return map_error(error),
    };
    let options = match parse_search_options(args.include, args.max_results, args.case_sensitive) {
        Ok(options) => options,
        Err(error) => return map_error(error),
    };

    finalize_outcome(search::search(&parsed, &args.pattern, options, workspaces))
}

fn finalize_outcome(outcome: Result<String, FsError>) -> CapabilityActionResult {
    match outcome {
        Ok(output) => CapabilityActionResult::success(output, 0),
        Err(error) => map_error(error),
    }
}

fn map_error(error: FsError) -> CapabilityActionResult {
    if matches!(
        error.code(),
        "invalid_args" | "invalid_path" | "workspace_not_attached"
    ) {
        CapabilityActionResult::input_error(error.code(), error.message(), None, 0)
    } else {
        CapabilityActionResult::runtime_error(error.code(), error.message(), None, 0)
    }
}

fn parse_list_options(args: ListArgs) -> Result<ListOptions, FsError> {
    let max_entries = parse_optional_usize(
        args.max_entries,
        "filesystem__list",
        "max_entries",
        1,
        LIST_MAX_ENTRIES_CAP,
    )?
    .unwrap_or(LIST_DEFAULT_MAX_ENTRIES);

    Ok(ListOptions {
        recursive: args.recursive.unwrap_or(false),
        max_entries,
        include_hidden: args.include_hidden.unwrap_or(false),
    })
}

fn parse_read_options(args: ReadArgs) -> Result<ReadOptions, FsError> {
    let offset_line = parse_optional_usize(
        args.offset_line,
        "filesystem__read",
        "offset_line",
        1,
        usize::MAX,
    )?
    .unwrap_or(READ_DEFAULT_OFFSET_LINE);

    let limit_lines = parse_optional_usize(
        args.limit_lines,
        "filesystem__read",
        "limit_lines",
        1,
        READ_MAX_LIMIT_LINES,
    )?
    .unwrap_or(READ_DEFAULT_LIMIT_LINES);

    Ok(ReadOptions {
        offset_line,
        limit_lines,
    })
}

fn parse_glob_options(
    max_results: Option<u64>,
    include_hidden: Option<bool>,
) -> Result<GlobOptions, FsError> {
    let max_results = parse_optional_usize(
        max_results,
        "filesystem__glob",
        "max_results",
        1,
        GLOB_MAX_RESULTS_CAP,
    )?
    .unwrap_or(GLOB_DEFAULT_MAX_RESULTS);

    Ok(GlobOptions {
        max_results,
        include_hidden: include_hidden.unwrap_or(false),
    })
}

fn parse_search_options(
    include: Option<Vec<String>>,
    max_results: Option<u64>,
    case_sensitive: Option<bool>,
) -> Result<SearchOptions, FsError> {
    let max_results = parse_optional_usize(
        max_results,
        "filesystem__search",
        "max_results",
        1,
        SEARCH_MAX_RESULTS_CAP,
    )?
    .unwrap_or(SEARCH_DEFAULT_MAX_RESULTS);

    Ok(SearchOptions {
        include: include.unwrap_or_default(),
        max_results,
        case_sensitive: case_sensitive.unwrap_or(false),
    })
}

fn parse_optional_usize(
    value: Option<u64>,
    action_id: &str,
    field: &str,
    min: usize,
    max: usize,
) -> Result<Option<usize>, FsError> {
    let Some(raw) = value else {
        return Ok(None);
    };
    let converted = usize::try_from(raw).map_err(|_| {
        FsError::invalid_args(format!(
            "`{action_id}.{field}` value is too large for this platform"
        ))
    })?;
    if converted < min {
        return Err(FsError::invalid_args(format!(
            "`{action_id}.{field}` must be >= {min}"
        )));
    }
    if converted > max {
        return Err(FsError::invalid_args(format!(
            "`{action_id}.{field}` must be <= {max}"
        )));
    }
    Ok(Some(converted))
}

fn parse_args<T>(args_json: &str, action_id: &str) -> Result<T, FsError>
where
    T: for<'de> Deserialize<'de>,
{
    serde_json::from_str(args_json).map_err(|error| {
        FsError::invalid_args(format!("failed to parse args for `{action_id}`: {error}"))
    })
}

#[cfg(test)]
mod tests;
