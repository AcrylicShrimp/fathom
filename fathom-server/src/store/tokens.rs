use fathom_protocol::{ActorId, ActorTokenMetadata, IssueTokenResponse, TokenId};
use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior, params};

use crate::error::AppError;
use crate::util::{generate_plaintext_token, hash_token, new_id, now_unix_ms};

pub fn issue_token(
    conn: &mut Connection,
    actor_id: &ActorId,
    label: &str,
) -> Result<IssueTokenResponse, AppError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let issued = issue_token_tx(&tx, actor_id, label)?;
    tx.commit()?;
    Ok(issued)
}

pub(super) fn issue_token_tx(
    tx: &Transaction<'_>,
    actor_id: &ActorId,
    label: &str,
) -> Result<IssueTokenResponse, AppError> {
    let token_id = TokenId::new(new_id("tok"));
    let plaintext = generate_plaintext_token();
    let token_hash = hash_token(&plaintext);
    let created_at_unix_ms = now_unix_ms();

    tx.execute(
        "INSERT INTO actor_tokens (token_id, actor_id, token_hash, label, created_at_ms, revoked_at_ms)
         VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
        params![
            token_id.as_str(),
            actor_id.as_str(),
            token_hash,
            label,
            created_at_unix_ms
        ],
    )?;

    Ok(IssueTokenResponse {
        metadata: ActorTokenMetadata {
            token_id,
            actor_id: actor_id.clone(),
            label: label.to_string(),
            created_at_unix_ms,
            revoked_at_unix_ms: None,
        },
        token: plaintext,
    })
}

pub fn authenticate_token(conn: &Connection, plaintext: &str) -> Result<Option<ActorId>, AppError> {
    let token_hash = hash_token(plaintext);
    let actor_id = conn
        .query_row(
            "SELECT actor_id FROM actor_tokens WHERE token_hash = ?1 AND revoked_at_ms IS NULL",
            params![token_hash],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(ActorId::new);
    Ok(actor_id)
}

pub fn list_tokens(
    conn: &Connection,
    actor_id: Option<&ActorId>,
) -> Result<Vec<ActorTokenMetadata>, AppError> {
    let mut out = Vec::new();
    match actor_id {
        Some(actor_id) => {
            let mut stmt = conn.prepare(
                "SELECT token_id, actor_id, label, created_at_ms, revoked_at_ms
                 FROM actor_tokens WHERE actor_id = ?1 ORDER BY created_at_ms ASC, token_id ASC",
            )?;
            let rows = stmt.query_map(params![actor_id.as_str()], row_to_token)?;
            for row in rows {
                out.push(row?);
            }
        }
        None => {
            let mut stmt = conn.prepare(
                "SELECT token_id, actor_id, label, created_at_ms, revoked_at_ms
                 FROM actor_tokens ORDER BY created_at_ms ASC, token_id ASC",
            )?;
            let rows = stmt.query_map([], row_to_token)?;
            for row in rows {
                out.push(row?);
            }
        }
    }
    Ok(out)
}

pub fn revoke_token(conn: &Connection, token_id: &TokenId) -> Result<bool, AppError> {
    let updated = conn.execute(
        "UPDATE actor_tokens SET revoked_at_ms = ?1 WHERE token_id = ?2 AND revoked_at_ms IS NULL",
        params![now_unix_ms(), token_id.as_str()],
    )?;
    Ok(updated > 0)
}

fn row_to_token(row: &rusqlite::Row<'_>) -> rusqlite::Result<ActorTokenMetadata> {
    Ok(ActorTokenMetadata {
        token_id: TokenId::new(row.get::<_, String>(0)?),
        actor_id: ActorId::new(row.get::<_, String>(1)?),
        label: row.get(2)?,
        created_at_unix_ms: row.get(3)?,
        revoked_at_unix_ms: row.get(4)?,
    })
}
