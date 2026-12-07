use std::collections::BTreeMap;

use fathom_protocol::ProviderCatalog;
use rusqlite::{Connection, OptionalExtension, params};

use crate::error::AppError;

pub fn load_provider_catalogs(
    conn: &Connection,
) -> Result<BTreeMap<String, ProviderCatalog>, AppError> {
    let mut stmt = conn.prepare(
        "SELECT provider_id, catalog_json
         FROM model_catalog_providers
         ORDER BY provider_id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut catalogs = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let provider_id: String = row.get(0)?;
        let raw: String = row.get(1)?;
        let catalog: ProviderCatalog = serde_json::from_str(&raw)?;
        catalogs.insert(provider_id, catalog);
    }
    Ok(catalogs)
}

pub fn upsert_provider_catalog(
    conn: &Connection,
    catalog: &ProviderCatalog,
) -> Result<(), AppError> {
    let raw = serde_json::to_string(catalog)?;
    conn.execute(
        "INSERT INTO model_catalog_providers (provider_id, synced_at_ms, catalog_json)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(provider_id) DO UPDATE SET
           synced_at_ms = excluded.synced_at_ms,
           catalog_json = excluded.catalog_json",
        params![catalog.provider_id, catalog.synced_at_unix_ms, raw],
    )?;
    Ok(())
}

pub fn load_external_cache(
    conn: &Connection,
    source_key: &str,
) -> Result<Option<(i64, String)>, AppError> {
    let row = conn
        .query_row(
            "SELECT fetched_at_ms, payload_json
             FROM external_catalog_cache
             WHERE source_key = ?1",
            params![source_key],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()?;
    Ok(row)
}

pub fn upsert_external_cache(
    conn: &Connection,
    source_key: &str,
    fetched_at_ms: i64,
    payload_json: &str,
) -> Result<(), AppError> {
    conn.execute(
        "INSERT INTO external_catalog_cache (source_key, fetched_at_ms, payload_json)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(source_key) DO UPDATE SET
           fetched_at_ms = excluded.fetched_at_ms,
           payload_json = excluded.payload_json",
        params![source_key, fetched_at_ms, payload_json],
    )?;
    Ok(())
}
