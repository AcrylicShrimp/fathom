use serde::{Deserialize, Serialize};

use crate::{ProjectId, WorkspaceId};

pub const WORKSPACE_URI_SCHEME: &str = "workspace://";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Project {
    pub id: ProjectId,
    pub name: String,
    pub source_uri: String,
    pub setup_metadata_json: String,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Workspace {
    pub id: WorkspaceId,
    pub project_id: Option<ProjectId>,
    pub name: String,
    pub root_path: String,
    pub created_at_unix_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachedWorkspace {
    pub workspace_id: WorkspaceId,
    pub alias: String,
    pub attached_seq: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProjectRequest {
    pub id: Option<ProjectId>,
    pub name: String,
    #[serde(default)]
    pub source_uri: String,
    #[serde(default = "default_empty_json_object")]
    pub setup_metadata_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateWorkspaceRequest {
    pub id: Option<WorkspaceId>,
    pub project_id: Option<ProjectId>,
    pub name: String,
    pub root_path: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListProjectsResponse {
    pub projects: Vec<Project>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListWorkspacesResponse {
    pub workspaces: Vec<Workspace>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceUri {
    pub alias: String,
    pub subpath: String,
}

pub fn normalize_workspace_alias(raw: &str) -> Result<String, String> {
    let normalized = raw.trim().to_ascii_lowercase();
    if normalized.is_empty() {
        return Err("workspace alias must not be empty".to_string());
    }
    if normalized == "." || normalized == ".." {
        return Err("workspace alias cannot be `.` or `..`".to_string());
    }
    if !normalized
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'_')
    {
        return Err(format!(
            "workspace alias `{raw}` must contain only ASCII alphanumeric characters, `-`, or `_`"
        ));
    }
    Ok(normalized)
}

pub fn parse_workspace_uri(raw: &str) -> Result<WorkspaceUri, String> {
    let trimmed = raw.trim();
    if trimmed.contains('\0') {
        return Err("workspace URI must not contain NUL bytes".to_string());
    }
    if trimmed.contains('\\') {
        return Err("workspace URI must use `/` separators, not `\\`".to_string());
    }
    let Some(rest) = trimmed.strip_prefix(WORKSPACE_URI_SCHEME) else {
        return Err(format!(
            "workspace URI `{raw}` must begin with `{WORKSPACE_URI_SCHEME}`"
        ));
    };
    if rest.starts_with('/') {
        return Err(format!(
            "workspace URI `{raw}` must include a workspace alias before `/`"
        ));
    }
    let (raw_alias, raw_subpath) = match rest.split_once('/') {
        Some((alias, subpath)) => (alias, subpath),
        None => (rest, "."),
    };
    let alias = normalize_workspace_alias(raw_alias)?;
    let subpath = normalize_relative_subpath(raw_subpath)?;
    Ok(WorkspaceUri { alias, subpath })
}

pub fn format_workspace_uri(alias: &str, subpath: &str) -> String {
    let trimmed = subpath.trim_start_matches("./").trim_matches('/');
    if trimmed.is_empty() || trimmed == "." {
        format!("{WORKSPACE_URI_SCHEME}{alias}")
    } else {
        format!("{WORKSPACE_URI_SCHEME}{alias}/{trimmed}")
    }
}

fn normalize_relative_subpath(raw: &str) -> Result<String, String> {
    if raw.is_empty() || raw == "." {
        return Ok(".".to_string());
    }
    if raw.starts_with('/') {
        return Err("workspace URI subpath must be relative".to_string());
    }
    if raw.contains("://") {
        return Err("workspace URI subpath must not contain a URI scheme".to_string());
    }

    let mut segments = Vec::new();
    for segment in raw.split('/') {
        match segment {
            "" | "." => continue,
            ".." => {
                return Err(
                    "workspace URI subpath must not contain `..` traversal segments".to_string(),
                );
            }
            other => segments.push(other),
        }
    }

    if segments.is_empty() {
        Ok(".".to_string())
    } else {
        Ok(segments.join("/"))
    }
}

fn default_empty_json_object() -> String {
    "{}".to_string()
}
