use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fathom_protocol::format_workspace_uri;
use glob::Pattern;

use super::common::{is_hidden_name, map_io_error, path_for_output};
use super::error::FsError;
use super::path::{ParsedPath, resolve_target_path};

#[derive(Debug, Clone, Copy)]
pub(crate) struct GlobOptions {
    pub(crate) max_results: usize,
    pub(crate) include_hidden: bool,
}

pub(crate) fn glob(
    path: &ParsedPath,
    pattern: &str,
    options: GlobOptions,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    let pattern = pattern.trim();
    if pattern.is_empty() {
        return Err(FsError::invalid_args(
            "filesystem__glob.pattern must be a non-empty string",
        ));
    }
    let compiled = Pattern::new(pattern).map_err(|error| {
        FsError::invalid_args(format!("invalid glob pattern `{pattern}`: {error}"))
    })?;

    let (base_path, target) = resolve_target_path(workspaces, path)?;
    let metadata = fs::metadata(&target).map_err(map_io_error)?;
    let target_is_dir = metadata.is_dir();
    if !target_is_dir && !metadata.is_file() {
        return Err(FsError::not_file(format!(
            "`{}` is not a file",
            path.normalized_uri()
        )));
    }

    let mut candidates = Vec::new();
    if target_is_dir {
        collect_files_recursive(&target, options.include_hidden, &mut candidates)?;
    } else {
        candidates.push(target.clone());
    }

    let mut matches = Vec::new();
    for candidate in candidates {
        let rel_base = candidate
            .strip_prefix(&base_path)
            .map_err(|_| FsError::permission_denied("path escaped workspace root"))?;
        let rel_base_string = path_for_output(rel_base);
        let rel_scope_string = if target_is_dir {
            let rel_scope = candidate
                .strip_prefix(&target)
                .map_err(|_| FsError::permission_denied("path escaped workspace root"))?;
            path_for_output(rel_scope)
        } else {
            candidate
                .file_name()
                .map(|name| name.to_string_lossy().to_string())
                .unwrap_or_else(|| rel_base_string.clone())
        };

        if compiled.matches(&rel_scope_string) || compiled.matches(&rel_base_string) {
            matches.push(format_workspace_uri(&path.alias, &rel_base_string));
        }
    }

    matches.sort();
    matches.dedup();
    let truncated = matches.len() > options.max_results;
    if truncated {
        matches.truncate(options.max_results);
    }

    let mut out = format!(
        "path: {} | pattern: {pattern} | matches: {} | truncated: {truncated}",
        path.normalized_uri(),
        matches.len()
    );
    if matches.is_empty() {
        out.push_str("\n(no matches)");
        return Ok(out);
    }
    for item in matches {
        out.push('\n');
        out.push_str(&item);
    }
    Ok(out)
}

fn collect_files_recursive(
    directory: &Path,
    include_hidden: bool,
    out: &mut Vec<PathBuf>,
) -> Result<(), FsError> {
    let mut children = fs::read_dir(directory)
        .map_err(map_io_error)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(map_io_error)?;
    children.sort_by_key(|entry| entry.path());

    for child in children {
        if !include_hidden && is_hidden_name(&child.file_name()) {
            continue;
        }
        let entry_type = child.file_type().map_err(map_io_error)?;
        let entry_path = child.path();
        if entry_type.is_dir() {
            collect_files_recursive(&entry_path, include_hidden, out)?;
        } else if entry_type.is_file() {
            out.push(entry_path);
        }
    }

    Ok(())
}
