//! Content sync (the fast job): the per-minute check for one author.

use std::collections::HashMap;

use rusqlite::Connection;
use serde_json::Value;

use crate::mfx_payload::js_truthy;
use crate::AppState;

use super::authors::load_owned_author;
use super::error::{ErrKind, SyncError};
use super::mirror::retire_deck;
use super::pull::pull_deck_content;
use super::sql::{
    count_param, db, exec, js_or, params_of, query_one, query_rows, report, row_i64, row_str,
    row_val_or_null, set_deck_error, Row,
};

/// What the per-deck check did, for the run report.
enum DeckCheck {
    /// Unchecked deck: listing refreshed, contents untouched.
    Skipped,
    /// Contents pulled and mirrored.
    Updated,
    /// Nothing moved (or the pull failed and was recorded on the row).
    Unchanged,
}

/// No ENABLED tracked decks (author just added, decklist sync pending, or
/// every deck unchecked) means nothing to check, and NO network call.
fn has_enabled_decks(st: &AppState, author: &Row) -> Result<bool, SyncError> {
    let conn = db(st)?;
    let have = query_one(
        &conn,
        "SELECT COUNT(*) AS c FROM moxfield_decks WHERE author_id = ? AND enabled = 1",
        &params_of(vec![row_i64(author, "id").into()]),
    )
    .map_err(SyncError::plain)?;
    Ok(have.is_some_and(|h| row_i64(&h, "c").unwrap_or(0) != 0))
}

/// `new Map(summaries.map(s => [s.publicId, s]))` — last duplicate wins;
/// non-string keys can never match a TEXT `row.public_id`.
fn index_by_public_id(summaries: &[Value]) -> HashMap<String, &Value> {
    let mut by_public_id: HashMap<String, &Value> = HashMap::new();
    for s in summaries {
        if let Some(pid) = s.get("publicId").and_then(Value::as_str) {
            by_public_id.insert(pid.to_string(), s);
        }
    }
    by_public_id
}

fn load_tracked(st: &AppState, author: &Row) -> Result<Vec<Row>, SyncError> {
    let conn = db(st)?;
    query_rows(
        &conn,
        "SELECT md.*, d.checked_out AS mirror_checked_out
    FROM moxfield_decks md
    LEFT JOIN decks d ON d.id = md.bindarr_deck_id
    WHERE md.author_id = ?",
        &params_of(vec![row_i64(author, "id").into()]),
    )
    .map_err(SyncError::plain)
}

/// Refresh the stored stamp and the summary fields of one tracking row.
fn refresh_listing(
    conn: &Connection,
    row: &Row,
    summary: &Value,
    stamp: &Value,
) -> Result<(), SyncError> {
    exec(
        conn,
        "UPDATE moxfield_decks SET last_updated_at = ?, name = ?, format = ?,
                mainboard_count = ?, sideboard_count = ?, maybeboard_count = ?
         WHERE id = ?",
        &params_of(vec![
            stamp.clone().into(),
            js_or(summary.get("name"), &row_val_or_null(row, "name"))
                .clone()
                .into(),
            js_or(summary.get("format"), &row_val_or_null(row, "format"))
                .clone()
                .into(),
            count_param(summary.get("mainboardCount")),
            count_param(summary.get("sideboardCount")),
            count_param(summary.get("maybeboardCount")),
            row_i64(row, "id").into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    Ok(())
}

/// Pull a deck whose stamp moved; a failure is logged (unless it is the
/// expected checkout conflict) and recorded on the tracking row.
async fn pull_changed(
    st: &AppState,
    author: &Row,
    row: &Row,
    pid: &str,
) -> Result<DeckCheck, SyncError> {
    let Err(err) = pull_deck_content(st, author, pid, Some(row.clone())).await else {
        return Ok(DeckCheck::Updated);
    };
    if err.kind != ErrKind::Conflict {
        tracing::warn!(
            "Moxfield sync: content pull failed for \"{}\": {}",
            row_str(row, "name").unwrap_or_default(),
            err.message
        );
    }
    let conn = db(st)?;
    set_deck_error(&conn, row_i64(row, "id"), &err.message)?;
    Ok(DeckCheck::Unchanged)
}

/// Check one tracked deck that is still listed on Moxfield.
async fn check_deck(
    st: &AppState,
    author: &Row,
    row: &Row,
    summary: &Value,
) -> Result<DeckCheck, SyncError> {
    let pid = row_str(row, "public_id").unwrap_or_default();
    let stamp = js_or(summary.get("lastUpdatedAtUtc"), &Value::Null).clone();
    // Unchecked deck: keep its listing row fresh (name, counts, remote
    // stamp) but never pull contents or create a mirror. JS === 0 strict.
    if row.get("enabled") == Some(&Value::from(0)) {
        let conn = db(st)?;
        refresh_listing(&conn, row, summary, &stamp)?;
        return Ok(DeckCheck::Skipped);
    }
    // Stamp moved since we last mirrored this deck (or never mirrored it).
    let last_synced = row.get("last_synced_updated_at");
    let needs_pull =
        !js_truthy(last_synced) || stamp != last_synced.cloned().unwrap_or(Value::Null);
    // A Built (checked-out) mirror refuses content changes, so its synced
    // stamp never advances and it used to be re-pulled on every 20s tick.
    // Pull it once per Moxfield change (that pull still mirrors the
    // maybeboard), then skip it silently while the stamp is unchanged.
    let built_and_seen = js_truthy(row.get("mirror_checked_out"))
        && stamp == row.get("last_updated_at").cloned().unwrap_or(Value::Null);
    let outcome = if needs_pull && !built_and_seen {
        pull_changed(st, author, row, &pid).await?
    } else {
        DeckCheck::Unchanged
    };
    // Refresh the stored stamp (and the summary fields) even when no pull
    // happened, so the decklist job's view stays in step.
    let conn = db(st)?;
    refresh_listing(&conn, row, summary, &stamp)?;
    Ok(outcome)
}

/// The per-minute check for one author. One summary call carries every
/// deck's `lastUpdatedAtUtc`; each tracked deck whose stamp moved (or has
/// never been mirrored) gets its full contents pulled and mirrored. Decks
/// that vanished are retired.
pub async fn run_content_sync(
    st: &AppState,
    author_id: Option<i64>,
    user: Option<i64>,
) -> Result<Row, SyncError> {
    let author = load_owned_author(st, author_id, user)?;
    if !has_enabled_decks(st, &author)? {
        return Ok(report([
            ("ok", Value::from(true)),
            ("checked", Value::from(0)),
            ("updated", Value::from(0)),
            ("skipped", Value::from(0)),
        ]));
    }
    let summaries = st
        .mfx
        .get_author_deck_summaries(&row_str(&author, "moxfield_user").unwrap_or_default())
        .await
        .map_err(SyncError::from_mox)?;
    let by_public_id = index_by_public_id(&summaries);
    let tracked = load_tracked(st, &author)?;

    let (mut updated, mut removed, mut skipped) = (0i64, 0i64, 0i64);
    for row in &tracked {
        let pid = row_str(row, "public_id").unwrap_or_default();
        let Some(summary) = by_public_id.get(&pid).copied() else {
            if retire_deck(st, row_i64(&author, "id"), &pid).await? {
                removed += 1;
            }
            continue;
        };
        match check_deck(st, &author, row, summary).await? {
            DeckCheck::Skipped => skipped += 1,
            DeckCheck::Updated => updated += 1,
            DeckCheck::Unchanged => {}
        }
    }

    // Mark that we did a check just now, whether or not anything moved.
    {
        let conn = db(st)?;
        exec(
            &conn,
            "UPDATE moxfield_authors SET last_content_check_at = CURRENT_TIMESTAMP WHERE id = ?",
            &params_of(vec![row_i64(&author, "id").into()]),
        )
        .map_err(SyncError::plain)?;
    }
    Ok(report([
        ("ok", Value::from(true)),
        ("checked", Value::from(tracked.len() as i64)),
        ("updated", Value::from(updated)),
        ("removed", Value::from(removed)),
        ("skipped", Value::from(skipped)),
    ]))
}
