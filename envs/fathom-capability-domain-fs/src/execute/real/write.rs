use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use super::super::error::FsError;
use super::super::path::{ParsedPath, resolve_target_path};
use super::common::map_io_error;

pub(crate) fn write(
    path: &ParsedPath,
    content: &str,
    overwrite: bool,
    create_parents: bool,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    let (_base_path, target) = resolve_target_path(workspaces, path)?;

    let existed = target.exists();
    if existed {
        let metadata = fs::metadata(&target).map_err(map_io_error)?;
        if !metadata.is_file() {
            return Err(FsError::not_file(format!(
                "`{}` is not a file",
                path.normalized_uri()
            )));
        }
        if !overwrite {
            return Err(FsError::already_exists(format!(
                "`{}` already exists and `overwrite` is false",
                path.normalized_uri()
            )));
        }
    }

    if let Some(parent) = target.parent() {
        if parent.exists() {
            let parent_metadata = fs::metadata(parent).map_err(map_io_error)?;
            if !parent_metadata.is_dir() {
                return Err(FsError::not_directory(format!(
                    "parent path for `{}` is not a directory",
                    path.normalized_uri()
                )));
            }
        } else if create_parents {
            fs::create_dir_all(parent).map_err(map_io_error)?;
        } else {
            return Err(FsError::not_found(format!(
                "parent directory for `{}` does not exist",
                path.normalized_uri()
            )));
        }
    }

    fs::write(&target, content).map_err(map_io_error)?;
    let state = if existed { "overwritten" } else { "created" };
    Ok(format!(
        "wrote {} ({} bytes, {state})",
        path.normalized_uri(),
        content.len()
    ))
}
