use fathom_protocol::{Project, ProjectId, Workspace, WorkspaceId};
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::AppError;
use crate::util::{new_id, now_unix_ms};

pub fn create_project(
    conn: &Connection,
    id: Option<ProjectId>,
    name: &str,
    source_uri: &str,
    setup_metadata_json: &str,
) -> Result<Project, AppError> {
    if name.trim().is_empty() {
        return Err(AppError::BadRequest(
            "project name must not be empty".to_string(),
        ));
    }
    let id = match id {
        Some(id) if !id.as_str().trim().is_empty() => id,
        Some(_) => {
            return Err(AppError::BadRequest(
                "project id must not be empty".to_string(),
            ));
        }
        None => ProjectId::new(new_id("proj")),
    };
    let created_at_unix_ms = now_unix_ms();

    let result = conn.execute(
        "INSERT INTO projects (id, name, source_uri, setup_metadata_json, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            id.as_str(),
            name.trim(),
            source_uri,
            setup_metadata_json,
            created_at_unix_ms
        ],
    );
    match result {
        Ok(_) => Ok(Project {
            id,
            name: name.trim().to_string(),
            source_uri: source_uri.to_string(),
            setup_metadata_json: setup_metadata_json.to_string(),
            created_at_unix_ms,
        }),
        Err(err) if is_constraint_err(&err) => {
            Err(AppError::conflict(format!("project `{id}` already exists")))
        }
        Err(err) => Err(err.into()),
    }
}

pub fn list_projects(conn: &Connection) -> Result<Vec<Project>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT id, name, source_uri, setup_metadata_json, created_at_ms
         FROM projects ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], row_to_project)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn delete_project(conn: &Connection, id: &ProjectId) -> Result<(), AppError> {
    let affected = conn.execute("DELETE FROM projects WHERE id = ?1", params![id.as_str()])?;
    if affected == 0 {
        return Err(AppError::NotFound(format!("project `{id}` not found")));
    }
    Ok(())
}

pub fn create_workspace(
    conn: &Connection,
    id: Option<WorkspaceId>,
    project_id: Option<ProjectId>,
    name: &str,
    root_path: &str,
) -> Result<Workspace, AppError> {
    if name.trim().is_empty() {
        return Err(AppError::BadRequest(
            "workspace name must not be empty".to_string(),
        ));
    }
    if root_path.trim().is_empty() {
        return Err(AppError::BadRequest(
            "workspace root_path must not be empty".to_string(),
        ));
    }
    if let Some(project_id) = &project_id {
        let exists: Option<String> = conn
            .query_row(
                "SELECT id FROM projects WHERE id = ?1",
                params![project_id.as_str()],
                |row| row.get(0),
            )
            .optional()?;
        if exists.is_none() {
            return Err(AppError::NotFound(format!(
                "project `{project_id}` not found"
            )));
        }
    }

    let id = match id {
        Some(id) if !id.as_str().trim().is_empty() => id,
        Some(_) => {
            return Err(AppError::BadRequest(
                "workspace id must not be empty".to_string(),
            ));
        }
        None => WorkspaceId::new(new_id("ws")),
    };
    let created_at_unix_ms = now_unix_ms();

    let result = conn.execute(
        "INSERT INTO workspaces (id, project_id, name, root_path, created_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            id.as_str(),
            project_id.as_ref().map(ProjectId::as_str),
            name.trim(),
            root_path.trim(),
            created_at_unix_ms
        ],
    );
    match result {
        Ok(_) => Ok(Workspace {
            id,
            project_id,
            name: name.trim().to_string(),
            root_path: root_path.trim().to_string(),
            created_at_unix_ms,
        }),
        Err(err) if is_constraint_err(&err) => Err(AppError::conflict(format!(
            "workspace `{id}` already exists"
        ))),
        Err(err) => Err(err.into()),
    }
}

pub fn list_workspaces(conn: &Connection) -> Result<Vec<Workspace>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT id, project_id, name, root_path, created_at_ms
         FROM workspaces ORDER BY id ASC",
    )?;
    let rows = stmt.query_map([], row_to_workspace)?;
    let mut out = Vec::new();
    for row in rows {
        out.push(row?);
    }
    Ok(out)
}

pub fn get_workspace(conn: &Connection, id: &WorkspaceId) -> Result<Workspace, AppError> {
    conn.query_row(
        "SELECT id, project_id, name, root_path, created_at_ms FROM workspaces WHERE id = ?1",
        params![id.as_str()],
        row_to_workspace,
    )
    .optional()?
    .ok_or_else(|| AppError::NotFound(format!("workspace `{id}` not found")))
}

pub fn delete_workspace(conn: &Connection, id: &WorkspaceId) -> Result<(), AppError> {
    let result = conn.execute("DELETE FROM workspaces WHERE id = ?1", params![id.as_str()]);
    match result {
        Ok(0) => Err(AppError::NotFound(format!("workspace `{id}` not found"))),
        Ok(_) => Ok(()),
        Err(err) if is_constraint_err(&err) => Err(AppError::conflict(format!(
            "workspace `{id}` is still attached to one or more rooms"
        ))),
        Err(err) => Err(err.into()),
    }
}

fn row_to_project(row: &rusqlite::Row<'_>) -> rusqlite::Result<Project> {
    Ok(Project {
        id: ProjectId::new(row.get::<_, String>(0)?),
        name: row.get(1)?,
        source_uri: row.get(2)?,
        setup_metadata_json: row.get(3)?,
        created_at_unix_ms: row.get(4)?,
    })
}

fn row_to_workspace(row: &rusqlite::Row<'_>) -> rusqlite::Result<Workspace> {
    Ok(Workspace {
        id: WorkspaceId::new(row.get::<_, String>(0)?),
        project_id: row.get::<_, Option<String>>(1)?.map(ProjectId::new),
        name: row.get(2)?,
        root_path: row.get(3)?,
        created_at_unix_ms: row.get(4)?,
    })
}

fn is_constraint_err(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(inner, _)
            if inner.code == rusqlite::ErrorCode::ConstraintViolation
    )
}
