pub mod bootstrap;
pub mod catalog;
pub mod checkpoints;
pub mod config;
pub mod executions;
pub mod memory;
pub mod rooms;
pub mod schedules;
pub mod schema;
pub mod tokens;
pub mod workspaces;

use std::path::Path;
use std::sync::{Arc, Mutex};

use rusqlite::Connection;

use crate::error::AppError;

#[derive(Clone)]
pub struct Store {
    conn: Arc<Mutex<Connection>>,
}

impl Store {
    pub fn open(db_path: &Path) -> Result<Self, AppError> {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).map_err(|error| {
                AppError::Internal(format!(
                    "failed to create database directory `{}`: {error}",
                    parent.display()
                ))
            })?;
        }

        let conn = Connection::open(db_path)?;
        schema::apply_schema(&conn)?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn with_conn<F, T>(&self, f: F) -> Result<T, AppError>
    where
        F: FnOnce(&mut Connection) -> Result<T, AppError>,
    {
        let mut guard = self
            .conn
            .lock()
            .map_err(|_| AppError::Internal("sqlite mutex poisoned".to_string()))?;
        f(&mut guard)
    }
}

pub(super) fn sanitize_fts_query(raw: &str) -> Option<String> {
    let terms = raw
        .split_whitespace()
        .map(str::trim)
        .filter(|term| !term.is_empty())
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>();
    if terms.is_empty() {
        None
    } else {
        Some(terms.join(" "))
    }
}
