mod common;
mod glob;
mod list;
mod read;
mod replace;
mod search;
mod write;

use std::collections::BTreeMap;
use std::path::PathBuf;

use super::ReplaceMode;
use super::error::FsError;
use super::path::ParsedPath;

#[derive(Debug, Clone, Copy)]
pub(crate) struct ListOptions {
    pub(crate) recursive: bool,
    pub(crate) max_entries: usize,
    pub(crate) include_hidden: bool,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct ReadOptions {
    pub(crate) offset_line: usize,
    pub(crate) limit_lines: usize,
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct GlobOptions {
    pub(crate) max_results: usize,
    pub(crate) include_hidden: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SearchOptions {
    pub(crate) include: Vec<String>,
    pub(crate) max_results: usize,
    pub(crate) case_sensitive: bool,
}

pub(crate) fn list(
    path: &ParsedPath,
    options: ListOptions,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    list::list(path, options, workspaces)
}

pub(crate) fn read(
    path: &ParsedPath,
    options: ReadOptions,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    read::read(path, options, workspaces)
}

pub(crate) fn write(
    path: &ParsedPath,
    content: &str,
    overwrite: bool,
    create_parents: bool,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    write::write(path, content, overwrite, create_parents, workspaces)
}

pub(crate) fn replace(
    path: &ParsedPath,
    old: &str,
    new: &str,
    mode: ReplaceMode,
    expected_replacements: Option<usize>,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    replace::replace(path, old, new, mode, expected_replacements, workspaces)
}

pub(crate) fn glob(
    path: &ParsedPath,
    pattern: &str,
    options: GlobOptions,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    glob::glob(path, pattern, options, workspaces)
}

pub(crate) fn search(
    path: &ParsedPath,
    pattern: &str,
    options: SearchOptions,
    workspaces: &BTreeMap<String, PathBuf>,
) -> Result<String, FsError> {
    search::search(path, pattern, options, workspaces)
}
