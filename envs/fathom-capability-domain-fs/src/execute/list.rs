use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fathom_protocol::format_workspace_uri;

use super::common::{is_hidden_name, map_io_error, path_for_output};
use super::error::FsError;
use super::path::{ParsedPath, resolve_target_path};

#[derive(Debug, Clone, Copy)]
pub(crate) struct ListOptions {
    pub(crate) recursive: bool,
    pub(crate) max_entries: usize,
    pub(crate) include_hidden: bool,
}

struct ListedEntry {
    uri: String,
    kind: &'static str,
    size: Option<u64>,
}

pub(crate) fn list(
    path: &ParsedPath,
    options: ListOptions,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    let (base_path, target) = resolve_target_path(workspaces, path)?;
    let metadata = fs::metadata(&target).map_err(map_io_error)?;
    if !metadata.is_dir() {
        return Err(FsError::not_directory(format!(
            "`{}` is not a directory",
            path.normalized_uri()
        )));
    }

    let mut entries = Vec::new();
    collect_dir_entries(
        &path.alias,
        &base_path,
        &target,
        options.recursive,
        options.include_hidden,
        &mut entries,
    )?;

    entries.sort_by(|a, b| a.uri.cmp(&b.uri));
    let truncated = entries.len() > options.max_entries;
    if truncated {
        entries.truncate(options.max_entries);
    }

    let mut out = format!(
        "path: {} | entries: {} | truncated: {truncated}",
        path.normalized_uri(),
        entries.len()
    );
    if entries.is_empty() {
        out.push_str("\n(empty)");
        return Ok(out);
    }
    for entry in entries {
        match entry.size {
            Some(size) => out.push_str(&format!("\n{:5} {} ({size} bytes)", entry.kind, entry.uri)),
            None => out.push_str(&format!("\n{:5} {}", entry.kind, entry.uri)),
        }
    }
    Ok(out)
}

fn collect_dir_entries(
    alias: &str,
    base_path: &Path,
    directory: &Path,
    recursive: bool,
    include_hidden: bool,
    entries: &mut Vec<ListedEntry>,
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

        let entry_path = child.path();
        let entry_type = child.file_type().map_err(map_io_error)?;
        let kind = if entry_type.is_dir() {
            "dir"
        } else if entry_type.is_file() {
            "file"
        } else {
            "other"
        };

        let rel_path = entry_path
            .strip_prefix(base_path)
            .map_err(|_| FsError::permission_denied("path escaped workspace root"))?;
        let rel_string = path_for_output(rel_path);
        let uri = format_workspace_uri(alias, &rel_string);
        let size = if entry_type.is_file() {
            Some(child.metadata().map_err(map_io_error)?.len())
        } else {
            None
        };
        entries.push(ListedEntry { uri, kind, size });

        if recursive && entry_type.is_dir() {
            collect_dir_entries(
                alias,
                base_path,
                &entry_path,
                recursive,
                include_hidden,
                entries,
            )?;
        }
    }

    Ok(())
}
