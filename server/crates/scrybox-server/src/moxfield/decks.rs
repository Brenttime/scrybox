//! Per-deck enable switch and forced pulls.

use serde_json::Value;

use crate::collection_writes::{alloc_lock, Tx};
use crate::mfx_payload::js_truthy;
use crate::AppState;

use super::error::SyncError;
use super::pull::pull_deck_content;
use super::sql::{
    db, delete_mirror, exec, params_of, query_one, report, row_i64, row_str, row_val,
    set_deck_error, Row,
};

/// The requested state of a deck's import switch.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeckSwitch {
    Enable,
    Disable,
}

// Callers (and the integration tests) pass the request's strict
// `enabled === true` boolean straight through.
impl From<bool> for DeckSwitch {
    fn from(enabled: bool) -> Self {
        if enabled {
            DeckSwitch::Enable
        } else {
            DeckSwitch::Disable
        }
    }
}

const DECK_NOT_FOUND: &str = "Moxfield deck not found for this user";
/// Node would `TypeError` reading `author.moxfield_user` off undefined; the FK
/// makes a missing author unreachable in practice.
const NO_AUTHOR: &str = "Cannot read properties of undefined (reading 'id')";

fn load_author_of(st: &AppState, row: &Row) -> Result<Option<Row>, SyncError> {
    let conn = db(st)?;
    query_one(
        &conn,
        "SELECT * FROM moxfield_authors WHERE id = ?",
        &params_of(vec![row_i64(row, "author_id").into()]),
    )
    .map_err(SyncError::plain)
}

/// Re-arm a deck. Imported already: just re-armed. Not imported yet (or
/// re-imported after a disable): pull it now so the user sees the result
/// immediately instead of on the next clock.
async fn enable_deck(st: &AppState, row: &Row, public_id: &str) -> Result<Row, SyncError> {
    {
        let conn = db(st)?;
        exec(
            &conn,
            "UPDATE moxfield_decks SET enabled = 1, last_error = NULL WHERE id = ?",
            &params_of(vec![row_i64(row, "id").into()]),
        )
        .map_err(SyncError::plain)?;
    }
    if js_truthy(row.get("bindarr_deck_id")) {
        return Ok(report([
            ("ok", Value::from(true)),
            ("enabled", Value::from(true)),
            ("imported", Value::from(true)),
        ]));
    }
    let pull_error = match load_author_of(st, row)? {
        Some(author) => pull_deck_content(st, &author, public_id, Some(row.clone()))
            .await
            .err()
            .map(|e| e.message),
        None => Some(NO_AUTHOR.to_string()),
    };
    if let Some(message) = pull_error {
        let conn = db(st)?;
        set_deck_error(&conn, row_i64(row, "id"), &message)?;
    }
    let fresh = {
        let conn = db(st)?;
        query_one(
            &conn,
            "SELECT bindarr_deck_id FROM moxfield_decks WHERE id = ?",
            &params_of(vec![row_i64(row, "id").into()]),
        )
        .map_err(SyncError::plain)?
    };
    let imported = js_truthy(fresh.as_ref().and_then(|f| f.get("bindarr_deck_id")));
    Ok(report([
        ("ok", Value::from(true)),
        ("enabled", Value::from(true)),
        ("imported", Value::from(imported)),
    ]))
}

/// Disable a deck: drop its local mirror (refused while Built) but keep the
/// tracking row.
async fn disable_deck(st: &AppState, row: &Row) -> Result<Row, SyncError> {
    let _guard = alloc_lock().lock().await;
    let conn = db(st)?;
    let mut tx = Tx::begin(&conn).map_err(SyncError::tx)?;
    let current = query_one(
        &conn,
        "SELECT md.bindarr_deck_id, d.checked_out
      FROM moxfield_decks md
      LEFT JOIN decks d ON d.id = md.bindarr_deck_id
      WHERE md.id = ?",
        &params_of(vec![row_i64(row, "id").into()]),
    )
    .map_err(SyncError::plain)?;
    let Some(current) = current else {
        tx.rollback();
        return Err(SyncError::plain(DECK_NOT_FOUND));
    };
    if js_truthy(current.get("checked_out")) {
        tx.rollback();
        return Err(SyncError::conflict(
            "Check this deck in before disabling its Moxfield mirror",
        ));
    }
    let sql = if let Some(bind) = row_val(&current, "bindarr_deck_id") {
        delete_mirror(&conn, bind)?;
        "UPDATE moxfield_decks SET enabled = 0, bindarr_deck_id = NULL, last_synced_updated_at = NULL, last_error = NULL WHERE id = ?"
    } else {
        "UPDATE moxfield_decks SET enabled = 0, last_error = NULL WHERE id = ?"
    };
    exec(&conn, sql, &params_of(vec![row_i64(row, "id").into()])).map_err(SyncError::plain)?;
    tx.commit().map_err(SyncError::tx)?;
    tracing::info!(
        "Moxfield sync: deck \"{}\" import disabled (mirror removed)",
        row_str(row, "name").unwrap_or_default()
    );
    Ok(report([
        ("ok", Value::from(true)),
        ("enabled", Value::from(false)),
    ]))
}

/// Flip one deck's import switch. Disabling removes the local mirror (and its
/// card quantities) but keeps the tracking row — the deck stays listed in the
/// UI and re-enabling re-imports it on the next content check, with no state
/// to reconstruct. Enabling works even for a deck that has never been
/// imported.
pub async fn set_deck_enabled(
    st: &AppState,
    user_id: i64,
    public_id: &str,
    switch: impl Into<DeckSwitch>,
) -> Result<Row, SyncError> {
    let row = {
        let conn = db(st)?;
        query_one(
            &conn,
            "SELECT md.*, a.moxfield_user AS author_user
     FROM moxfield_decks md
     JOIN moxfield_authors a ON a.id = md.author_id
     WHERE md.public_id = ? AND a.user_id = ?",
            &params_of(vec![public_id.into(), user_id.into()]),
        )
        .map_err(SyncError::plain)?
    };
    let Some(row) = row else {
        return Err(SyncError::plain(DECK_NOT_FOUND));
    };
    match switch.into() {
        DeckSwitch::Enable => enable_deck(st, &row, public_id).await,
        DeckSwitch::Disable => disable_deck(st, &row).await,
    }
}

/// Re-pull one specific deck's contents for a user, regardless of its stamp.
/// Finds the tracking row under that user's authors (a public id belongs to
/// one author on Moxfield, so this is unique once found).
pub async fn pull_deck_content_by_public_id(
    st: &AppState,
    user_id: i64,
    public_id: &str,
) -> Result<Row, SyncError> {
    let row = {
        let conn = db(st)?;
        query_one(
            &conn,
            "SELECT md.* FROM moxfield_decks md
     JOIN moxfield_authors a ON a.id = md.author_id
     WHERE md.public_id = ? AND a.user_id = ?",
            &params_of(vec![public_id.into(), user_id.into()]),
        )
        .map_err(SyncError::plain)?
    };
    let Some(row) = row else {
        return Err(SyncError::plain(DECK_NOT_FOUND));
    };
    let Some(author) = load_author_of(st, &row)? else {
        return Err(SyncError::plain(NO_AUTHOR));
    };
    pull_deck_content(st, &author, public_id, Some(row)).await
}
