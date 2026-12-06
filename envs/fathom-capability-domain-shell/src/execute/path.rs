use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fathom_protocol::{format_workspace_uri, parse_workspace_uri};

use super::error::ShellError;

#[derive(Debug, Clone)]
pub(crate) struct ParsedPath {
    pub(crate) alias: String,
    pub(crate) rel_path: PathBuf,
    normalized_uri: String,
}

impl ParsedPath {
    pub(crate) fn normalized_uri(&self) -> &str {
        &self.normalized_uri
    }
}

pub(crate) fn parse_path(raw: &str) -> Result<ParsedPath, ShellError> {
    let uri = parse_workspace_uri(raw).map_err(ShellError::invalid_path)?;
    let mut rel_path = PathBuf::new();
    if uri.subpath == "." {
        rel_path.push(".");
    } else {
        for segment in uri.subpath.split('/') {
            rel_path.push(segment);
        }
    }
    let normalized_uri = format_workspace_uri(&uri.alias, &uri.subpath);
    Ok(ParsedPath {
        alias: uri.alias,
        rel_path,
        normalized_uri,
    })
}

pub(crate) fn resolve_target_dir(
    workspaces: &BTreeMap<String, PathBuf>,
    parsed: &ParsedPath,
) -> Result<(PathBuf, PathBuf), ShellError> {
    let base_path = resolve_workspace_root(workspaces, &parsed.alias)?;
    let target = base_path.join(&parsed.rel_path);
    ensure_path_stays_within_base(&base_path, &target)?;

    let metadata = fs::metadata(&target).map_err(map_io_error)?;
    if !metadata.is_dir() {
        return Err(ShellError::not_directory(format!(
            "path `{}` is not a directory",
            parsed.normalized_uri()
        )));
    }

    let canonical_target = fs::canonicalize(&target).map_err(map_io_error)?;
    if !canonical_target.starts_with(&base_path) {
        return Err(ShellError::permission_denied(
            "path escapes attached workspace root",
        ));
    }

    Ok((base_path, canonical_target))
}

fn resolve_workspace_root(
    workspaces: &BTreeMap<String, PathBuf>,
    alias: &str,
) -> Result<PathBuf, ShellError> {
    let Some(root_path) = workspaces.get(alias) else {
        let attached: Vec<&str> = workspaces.keys().map(String::as_str).collect();
        return Err(ShellError::workspace_not_attached(format!(
            "workspace alias `{alias}` is not attached to this room; attached aliases: {attached:?}"
        )));
    };

    let canonical_base = fs::canonicalize(root_path).map_err(|error| {
        ShellError::invalid_path(format!(
            "workspace `{alias}` root `{}` cannot be resolved: {error}",
            root_path.display()
        ))
    })?;
    let metadata = fs::metadata(&canonical_base).map_err(map_io_error)?;
    if !metadata.is_dir() {
        return Err(ShellError::invalid_path(format!(
            "workspace `{alias}` root `{}` is not a directory",
            canonical_base.display()
        )));
    }

    Ok(canonical_base)
}

fn ensure_path_stays_within_base(base_path: &Path, target: &Path) -> Result<(), ShellError> {
    let mut probe = target.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            return Err(ShellError::permission_denied(
                "unable to resolve path within workspace root",
            ));
        }
    }

    let canonical_base = fs::canonicalize(base_path).map_err(map_io_error)?;
    let canonical_probe = fs::canonicalize(&probe).map_err(map_io_error)?;
    if !canonical_probe.starts_with(&canonical_base) {
        return Err(ShellError::permission_denied(
            "path escapes attached workspace root",
        ));
    }

    Ok(())
}

fn map_io_error(error: std::io::Error) -> ShellError {
    match error.kind() {
        std::io::ErrorKind::NotFound => ShellError::not_found(error.to_string()),
        std::io::ErrorKind::PermissionDenied => ShellError::permission_denied(error.to_string()),
        std::io::ErrorKind::NotADirectory => ShellError::not_directory(error.to_string()),
        _ => ShellError::io_error(error.to_string()),
    }
}
