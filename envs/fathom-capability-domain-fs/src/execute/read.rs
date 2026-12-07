use std::cmp::min;
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;

use super::common::{map_io_error, read_utf8_file};
use super::error::FsError;
use super::path::{ParsedPath, resolve_target_path};

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadOptions {
    pub(crate) offset_line: usize,
    pub(crate) limit_lines: usize,
}

pub(crate) fn read(
    path: &ParsedPath,
    options: ReadOptions,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    let (_base_path, target) = resolve_target_path(workspaces, path)?;
    let metadata = fs::metadata(&target).map_err(map_io_error)?;
    if !metadata.is_file() {
        return Err(FsError::not_file(format!(
            "`{}` is not a file",
            path.normalized_uri()
        )));
    }

    let text = read_utf8_file(&target, path.normalized_uri())?;
    let lines: Vec<&str> = text.lines().collect();
    let total_lines = lines.len();
    let start_index = options.offset_line.saturating_sub(1);

    let (slice, returned_lines) = if start_index >= total_lines {
        (&[][..], 0usize)
    } else {
        let end_index = min(total_lines, start_index.saturating_add(options.limit_lines));
        (&lines[start_index..end_index], end_index - start_index)
    };
    let truncated = start_index.saturating_add(returned_lines) < total_lines;
    let range_label = if returned_lines == 0 {
        "0-0".to_string()
    } else {
        format!(
            "{}-{}",
            options.offset_line,
            options.offset_line + returned_lines - 1
        )
    };

    let mut out = format!(
        "path: {} | lines: {range_label}/{total_lines} | bytes: {} | truncated: {truncated}\n---",
        path.normalized_uri(),
        text.len()
    );
    if slice.is_empty() {
        if total_lines == 0 {
            out.push_str("\n(empty file)");
        } else {
            out.push_str(&format!(
                "\n(offset_line {} is beyond EOF; total_lines={total_lines})",
                options.offset_line
            ));
        }
        return Ok(out);
    }

    for (idx, line) in slice.iter().enumerate() {
        out.push_str(&format!("\n{}: {line}", options.offset_line + idx));
    }
    Ok(out)
}
