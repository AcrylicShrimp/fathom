use rusqlite::Connection;

use crate::error::AppError;

pub fn apply_schema(conn: &Connection) -> Result<(), AppError> {
    conn.execute_batch(
        r#"
        PRAGMA journal_mode = WAL;
        PRAGMA foreign_keys = ON;

        CREATE TABLE IF NOT EXISTS config_generations (
            gen_id           INTEGER PRIMARY KEY AUTOINCREMENT,
            parent_gen_id    INTEGER NOT NULL,
            author_actor_id  TEXT NOT NULL,
            reason           TEXT NOT NULL,
            status           TEXT NOT NULL CHECK (status IN ('pending_verify', 'known_good', 'rolled_back')),
            boot_attempts    INTEGER NOT NULL DEFAULT 0,
            payload_json     TEXT NOT NULL,
            created_at_ms    INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS actor_tokens (
            token_id         TEXT PRIMARY KEY,
            actor_id         TEXT NOT NULL,
            token_hash       TEXT NOT NULL UNIQUE,
            label            TEXT NOT NULL,
            created_at_ms    INTEGER NOT NULL,
            revoked_at_ms    INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_actor_tokens_actor
            ON actor_tokens (actor_id, created_at_ms);

        CREATE TABLE IF NOT EXISTS projects (
            id                  TEXT PRIMARY KEY,
            name                TEXT NOT NULL,
            source_uri          TEXT NOT NULL,
            setup_metadata_json TEXT NOT NULL,
            created_at_ms       INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS workspaces (
            id               TEXT PRIMARY KEY,
            project_id       TEXT REFERENCES projects(id) ON DELETE SET NULL,
            name             TEXT NOT NULL,
            root_path        TEXT NOT NULL,
            created_at_ms    INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS rooms (
            id                   TEXT PRIMARY KEY,
            title                TEXT NOT NULL,
            created_at_ms        INTEGER NOT NULL,
            max_concurrent_turns INTEGER CHECK (max_concurrent_turns IS NULL OR max_concurrent_turns >= 1),
            last_seq             INTEGER NOT NULL DEFAULT 0
        );

        CREATE TABLE IF NOT EXISTS room_participants (
            room_id          TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            actor_id         TEXT NOT NULL,
            joined_seq       INTEGER NOT NULL,
            PRIMARY KEY (room_id, actor_id)
        );

        CREATE INDEX IF NOT EXISTS idx_room_participants_joined
            ON room_participants (room_id, joined_seq, actor_id);

        CREATE TABLE IF NOT EXISTS room_workspaces (
            room_id          TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            alias_lower      TEXT NOT NULL,
            workspace_id     TEXT NOT NULL REFERENCES workspaces(id) ON DELETE RESTRICT,
            attached_seq     INTEGER NOT NULL,
            PRIMARY KEY (room_id, alias_lower)
        );

        CREATE TABLE IF NOT EXISTS room_events (
            room_id          TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            seq              INTEGER NOT NULL,
            event_id         TEXT NOT NULL,
            actor_id         TEXT NOT NULL,
            created_at_ms    INTEGER NOT NULL,
            kind_json        TEXT NOT NULL,
            PRIMARY KEY (room_id, seq)
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS room_events_fts USING fts5(
            room_id UNINDEXED,
            seq UNINDEXED,
            actor_id UNINDEXED,
            created_at_ms UNINDEXED,
            content
        );

        CREATE TABLE IF NOT EXISTS schedules (
            id               TEXT PRIMARY KEY,
            room_id          TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            target_actor_id  TEXT NOT NULL,
            created_by       TEXT NOT NULL,
            spec_kind        TEXT NOT NULL CHECK (spec_kind IN ('at', 'after', 'interval', 'cron')),
            spec_expr        TEXT NOT NULL,
            timezone         TEXT NOT NULL,
            instruction      TEXT NOT NULL,
            enabled          INTEGER NOT NULL DEFAULT 1,
            next_run_ms      INTEGER,
            last_run_ms      INTEGER,
            created_at_ms    INTEGER NOT NULL,
            updated_at_ms    INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS schedule_runs (
            run_id           TEXT PRIMARY KEY,
            schedule_id      TEXT NOT NULL REFERENCES schedules(id) ON DELETE CASCADE,
            fired_at_ms      INTEGER NOT NULL,
            outcome          TEXT NOT NULL CHECK (outcome IN ('responded', 'passed', 'failed', 'skipped')),
            detail           TEXT NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_schedules_due
            ON schedules (enabled, next_run_ms);

        CREATE INDEX IF NOT EXISTS idx_schedule_runs_schedule
            ON schedule_runs (schedule_id, fired_at_ms DESC, run_id DESC);

        CREATE TABLE IF NOT EXISTS memory_stores (
            id                   TEXT PRIMARY KEY,
            name                 TEXT NOT NULL,
            purpose              TEXT NOT NULL,
            readers_json         TEXT NOT NULL,
            room_condition_json  TEXT NOT NULL,
            max_entries          INTEGER NOT NULL,
            max_bytes            INTEGER NOT NULL,
            revision             INTEGER NOT NULL DEFAULT 1,
            created_at_ms        INTEGER NOT NULL
        );

        CREATE TABLE IF NOT EXISTS memory_inbox (
            id               TEXT PRIMARY KEY,
            memory_id        TEXT NOT NULL REFERENCES memory_stores(id) ON DELETE CASCADE,
            author_actor_id  TEXT NOT NULL,
            source_room_id   TEXT,
            content          TEXT NOT NULL,
            metadata_json    TEXT NOT NULL,
            created_at_ms    INTEGER NOT NULL,
            archived_at_ms   INTEGER
        );

        CREATE INDEX IF NOT EXISTS idx_memory_inbox_active
            ON memory_inbox (memory_id, archived_at_ms, created_at_ms);

        CREATE TABLE IF NOT EXISTS memory_curated (
            memory_id        TEXT NOT NULL REFERENCES memory_stores(id) ON DELETE CASCADE,
            entry_key        TEXT NOT NULL,
            content          TEXT NOT NULL,
            updated_by       TEXT NOT NULL,
            updated_at_ms    INTEGER NOT NULL,
            PRIMARY KEY (memory_id, entry_key)
        );

        CREATE VIRTUAL TABLE IF NOT EXISTS memory_archive_fts USING fts5(
            archive_id UNINDEXED,
            memory_id UNINDEXED,
            entry_key,
            content,
            archived_at_ms UNINDEXED
        );

        CREATE TABLE IF NOT EXISTS executions (
            id                     TEXT PRIMARY KEY,
            room_id                TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            agent_id               TEXT NOT NULL,
            initiated_by_actor_id  TEXT NOT NULL,
            action_id              TEXT NOT NULL,
            input_json             TEXT NOT NULL,
            status                 TEXT NOT NULL CHECK (status IN ('pending', 'running', 'succeeded', 'failed', 'canceled')),
            result_message         TEXT NOT NULL,
            result_payload         TEXT,
            created_at_ms          INTEGER NOT NULL,
            updated_at_ms          INTEGER NOT NULL
        );

        CREATE INDEX IF NOT EXISTS idx_executions_room
            ON executions (room_id, created_at_ms);

        CREATE TABLE IF NOT EXISTS prompt_checkpoints (
            room_id                TEXT NOT NULL REFERENCES rooms(id) ON DELETE CASCADE,
            actor_id               TEXT NOT NULL,
            compacted_through_seq  INTEGER NOT NULL,
            summary_text           TEXT NOT NULL,
            dropped_entries        INTEGER NOT NULL,
            trigger_kind           TEXT NOT NULL,
            fallback_drop          INTEGER NOT NULL DEFAULT 0,
            updated_at_ms          INTEGER NOT NULL,
            PRIMARY KEY (room_id, actor_id)
        );

        CREATE TABLE IF NOT EXISTS model_catalog_providers (
            provider_id            TEXT PRIMARY KEY,
            synced_at_ms           INTEGER NOT NULL,
            catalog_json           TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS external_catalog_cache (
            source_key             TEXT PRIMARY KEY,
            fetched_at_ms          INTEGER NOT NULL,
            payload_json           TEXT NOT NULL
        );
        "#,
    )?;
    Ok(())
}
