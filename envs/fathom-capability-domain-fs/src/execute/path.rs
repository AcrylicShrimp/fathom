use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use fathom_protocol::{format_workspace_uri, parse_workspace_uri};

use super::error::FsError;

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

pub(crate) fn parse_path(raw: &str) -> Result<ParsedPath, FsError> {
    let uri = parse_workspace_uri(raw).map_err(FsError::invalid_path)?;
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

pub(crate) fn resolve_target_path(
    workspaces: &BTreeMap<String, PathBuf>,
    parsed: &ParsedPath,
) -> Result<(PathBuf, PathBuf), FsError> {
    let base_path = resolve_workspace_root(workspaces, &parsed.alias)?;
    let target = base_path.join(&parsed.rel_path);
    ensure_path_stays_within_base(&base_path, &target)?;
    Ok((base_path, target))
}

pub(crate) fn resolve_workspace_root(
    workspaces: &BTreeMap<String, PathBuf>,
    alias: &str,
) -> Result<PathBuf, FsError> {
    let Some(root_path) = workspaces.get(alias) else {
        let attached: Vec<&str> = workspaces.keys().map(String::as_str).collect();
        return Err(FsError::workspace_not_attached(format!(
            "workspace alias `{alias}` is not attached to this room; attached aliases: {attached:?}"
        )));
    };

    let canonical_base = fs::canonicalize(root_path).map_err(|error| {
        FsError::invalid_path(format!(
            "workspace `{alias}` root `{}` cannot be resolved: {error}",
            root_path.display()
        ))
    })?;
    let metadata = fs::metadata(&canonical_base).map_err(map_io_error)?;
    if !metadata.is_dir() {
        return Err(FsError::invalid_path(format!(
            "workspace `{alias}` root `{}` is not a directory",
            canonical_base.display()
        )));
    }

    Ok(canonical_base)
}

fn ensure_path_stays_within_base(base_path: &Path, target: &Path) -> Result<(), FsError> {
    let mut probe = target.to_path_buf();
    while !probe.exists() {
        if !probe.pop() {
            return Err(FsError::permission_denied(
                "unable to resolve path within workspace root",
            ));
        }
    }

    let canonical_base = fs::canonicalize(base_path).map_err(map_io_error)?;
    let canonical_probe = fs::canonicalize(&probe).map_err(map_io_error)?;
    if !canonical_probe.starts_with(&canonical_base) {
        return Err(FsError::permission_denied(
            "path escapes attached workspace root",
        ));
    }

    Ok(())
}

fn map_io_error(error: std::io::Error) -> FsError {
    match error.kind() {
        std::io::ErrorKind::NotFound => FsError::not_found(error.to_string()),
        std::io::ErrorKind::PermissionDenied => FsError::permission_denied(error.to_string()),
        std::io::ErrorKind::AlreadyExists => FsError::already_exists(error.to_string()),
        std::io::ErrorKind::IsADirectory => FsError::not_file(error.to_string()),
        std::io::ErrorKind::NotADirectory => FsError::not_directory(error.to_string()),
        _ => FsError::io_error(error.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::{parse_path, resolve_target_path};

    #[test]
    fn parses_workspace_uri() {
        let parsed =
            parse_path("workspace://backend/notes/today.md").expect("workspace URI should parse");
        assert_eq!(parsed.alias, "backend");
        assert_eq!(parsed.rel_path.to_string_lossy(), "notes/today.md");
        assert_eq!(
            parsed.normalized_uri(),
            "workspace://backend/notes/today.md"
        );
    }

    #[test]
    fn rejects_other_uri_scheme() {
        assert!(parse_path("fs://backend/notes.txt").is_err());
    }

    #[test]
    fn rejects_bare_relative_or_absolute_path() {
        assert!(parse_path("notes.txt").is_err());
        assert!(parse_path("/etc/passwd").is_err());
    }

    #[test]
    fn rejects_escape_path() {
        assert!(parse_path("workspace://backend/../../etc/passwd").is_err());
    }

    #[test]
    fn rejects_unattached_alias() {
        let workspaces = BTreeMap::new();
        let parsed = parse_path("workspace://backend/Cargo.toml").expect("valid uri");
        let err = resolve_target_path(&workspaces, &parsed).expect_err("must reject unattached");
        assert_eq!(err.code(), "workspace_not_attached");
    }
}
