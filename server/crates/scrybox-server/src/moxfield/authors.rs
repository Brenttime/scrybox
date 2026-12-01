//! Author management: lookup, add, remove and the status listing.

use rusqlite::Connection;
use serde_json::Value;

use crate::collection_writes::{alloc_lock, Tx};
use crate::mfx_payload::{js_number, js_to_string, js_truthy, target_size_for_format};
use crate::AppState;

use super::decklist::sync_decklist;
use super::error::SyncError;
use super::sql::{
    db, delete_mirror, exec, opt_string, params_of, query_one, query_rows, report, row_i64,
    row_val, Row, P,
};

/// JS `Number(a) === Number(b)` for a numeric row value against an id.
#[expect(
    clippy::float_cmp,
    reason = "JS Number equality is exact by definition; this is that comparison"
)]
fn js_number_equals(v: &Value, id: i64) -> bool {
    js_number(v).is_some_and(|n| n == id as f64)
}

/// The author row, refused as not-found when `user` is given and does not
/// own it. `Number(author.user_id) !== Number(user.id)` — numeric compare; a
/// non-numeric `author.user_id` is NaN and never matches.
pub(super) fn load_owned_author(
    st: &AppState,
    author_id: Option<i64>,
    user: Option<i64>,
) -> Result<Row, SyncError> {
    let author = {
        let conn = db(st)?;
        query_one(
            &conn,
            "SELECT * FROM moxfield_authors WHERE id = ?",
            &params_of(vec![author_id.into()]),
        )
        .map_err(SyncError::plain)?
    };
    let Some(author) = author else {
        return Err(SyncError::plain("Moxfield author not found"));
    };
    if let Some(uid) = user {
        if !js_number_equals(author.get("user_id").unwrap_or(&Value::Null), uid) {
            return Err(SyncError::plain("Moxfield author not found"));
        }
    }
    Ok(author)
}

/// `String(username || '').trim()`
fn clean_username(username: &Value) -> String {
    let raw = if js_truthy(Some(username)) {
        js_to_string(username)
    } else {
        String::new()
    };
    raw.trim().to_string()
}

/// Track a new Moxfield author for this user, then run the first decklist
/// sync so the decks appear immediately.
pub async fn add_author(st: &AppState, user_id: i64, username: &Value) -> Result<Row, SyncError> {
    let clean = clean_username(username);
    if clean.is_empty() {
        return Err(SyncError::plain("Moxfield username is required"));
    }
    // Validate up-front so the UI gets a real 404 instead of a
    // silently-broken row.
    let user_info = st.mfx.get_user(&clean).await.map_err(SyncError::from_mox)?;
    let existing =
        {
            let conn = db(st)?;
            query_one(
            &conn,
            "SELECT id FROM moxfield_authors WHERE user_id = ? AND LOWER(moxfield_user) = LOWER(?)",
            &params_of(vec![user_id.into(), Value::String(user_info.user_name.clone()).into()]),
        )
        .map_err(SyncError::plain)?
        };
    if let Some(existing) = existing {
        let existing_id = row_i64(&existing, "id");
        let decklist = sync_decklist(st, existing_id, Some(user_id)).await?;
        let mut m = report([
            ("author", Value::from(existing_id)),
            ("already_tracked", Value::from(true)),
        ]);
        // The spread overwrites author (in place) with the canonical name.
        m.extend(decklist);
        return Ok(m);
    }
    let new_id = {
        let conn = db(st)?;
        exec(
            &conn,
            "INSERT INTO moxfield_authors (user_id, moxfield_user, display_name, profile_image_url) VALUES (?, ?, ?, ?)",
            &params_of(vec![
                user_id.into(),
                Value::String(user_info.user_name.clone()).into(),
                Value::String(user_info.display_name.clone()).into(),
                opt_string(user_info.profile_image_url.as_ref()).into(),
            ]),
        )
        .map_err(SyncError::plain)?;
        conn.last_insert_rowid()
    };
    let decklist = sync_decklist(st, Some(new_id), Some(user_id)).await?;
    let mut m = report([("author", Value::from(new_id))]);
    m.extend(decklist);
    Ok(m)
}

/// Stop tracking an author: remove every mirrored deck this account produced.
pub async fn remove_author(
    st: &AppState,
    user_id: i64,
    author_id: Option<i64>,
) -> Result<Row, SyncError> {
    let _guard = alloc_lock().lock().await;
    let conn = db(st)?;
    let mut tx = Tx::begin(&conn).map_err(SyncError::tx)?;
    let author = query_one(
        &conn,
        "SELECT * FROM moxfield_authors WHERE id = ? AND user_id = ?",
        // parseInt NaN → NULL binding → no row → not-found, like Node.
        &params_of(vec![P::OptInt(author_id), user_id.into()]),
    )
    .map_err(SyncError::plain)?;
    let Some(author) = author else {
        tx.rollback();
        return Err(SyncError::plain("Moxfield author not found"));
    };
    let tracked = query_rows(
        &conn,
        "SELECT md.bindarr_deck_id, d.checked_out
      FROM moxfield_decks md
      LEFT JOIN decks d ON d.id = md.bindarr_deck_id
      WHERE md.author_id = ?
    ",
        &params_of(vec![row_i64(&author, "id").into()]),
    )
    .map_err(SyncError::plain)?;
    if tracked.iter().any(|r| js_truthy(r.get("checked_out"))) {
        tx.rollback();
        return Err(SyncError::conflict(
            "Check in every mirrored deck before removing this Moxfield author",
        ));
    }
    for row in &tracked {
        if let Some(bind) = row_val(row, "bindarr_deck_id") {
            delete_mirror(&conn, bind)?;
        }
    }
    // Node relies on ON DELETE CASCADE, but the Rust pool never turns
    // foreign_keys on — delete the tracked rows explicitly, same tx.
    exec(
        &conn,
        "DELETE FROM moxfield_decks WHERE author_id = ?",
        &params_of(vec![row_i64(&author, "id").into()]),
    )
    .map_err(SyncError::plain)?;
    exec(
        &conn,
        "DELETE FROM moxfield_authors WHERE id = ?",
        &params_of(vec![row_i64(&author, "id").into()]),
    )
    .map_err(SyncError::plain)?;
    tx.commit().map_err(SyncError::tx)?;
    let removed = tracked
        .iter()
        .filter(|r| js_truthy(r.get("bindarr_deck_id")))
        .count() as i64;
    Ok(report([
        ("ok", Value::from(true)),
        ("removed_decks", Value::from(removed)),
    ]))
}

/// Add the enabled-deck freshness aggregate and the tracked-deck count.
/// The aggregate describes what is actually being synced; unchecked decks
/// are shown in the deck list but don't count against the "up to date" bar.
fn add_author_aggregates(conn: &Connection, a: &mut Row) -> Result<(), String> {
    let agg = query_one(
        conn,
        "SELECT COUNT(*) AS total,
              SUM(CASE WHEN last_synced_updated_at IS NOT NULL AND last_synced_updated_at = last_updated_at THEN 1 ELSE 0 END) AS current,
              SUM(CASE WHEN last_error IS NOT NULL THEN 1 ELSE 0 END) AS with_errors,
              MAX(last_content_sync_at) AS last_content_sync
       FROM moxfield_decks WHERE author_id = ? AND enabled = 1",
        &params_of(vec![row_i64(a, "id").into()]),
    )?;
    let total = agg.as_ref().and_then(|x| row_i64(x, "total")).unwrap_or(0);
    // JS `agg && agg.current ? agg.current : 0` — 0/NULL collapse to 0.
    let current = agg
        .as_ref()
        .and_then(|x| row_i64(x, "current"))
        .unwrap_or(0);
    let with_errors = agg
        .as_ref()
        .and_then(|x| row_i64(x, "with_errors"))
        .unwrap_or(0);
    let last_content_sync = agg
        .as_ref()
        .and_then(|x| x.get("last_content_sync"))
        .cloned()
        .unwrap_or(Value::Null);
    a.insert("total_decks".into(), Value::from(total));
    a.insert("current_decks".into(), Value::from(current));
    a.insert("error_decks".into(), Value::from(with_errors));
    a.insert("last_content_sync".into(), last_content_sync);
    let tracked = query_one(
        conn,
        "SELECT COUNT(*) AS c FROM moxfield_decks WHERE author_id = ?",
        &params_of(vec![row_i64(a, "id").into()]),
    )?;
    a.insert(
        "tracked_decks".into(),
        Value::from(tracked.and_then(|t| row_i64(&t, "c")).unwrap_or(0)),
    );
    Ok(())
}

/// `{...d, enabled: d.enabled !== 0, current: ..., card_count, card_target}`
/// — `enabled` keeps its SELECT position; `current`, `card_count` and
/// `card_target` append after it. "Allocated cards" = the cards in this deck's main slot,
/// as Moxfield reports it (includes the commander for EDH). The target is
/// the format's main-slot size.
fn status_deck(mut d: Row) -> Value {
    let synced = d
        .get("last_synced_updated_at")
        .cloned()
        .unwrap_or(Value::Null);
    let last_updated = d.get("last_updated_at").cloned().unwrap_or(Value::Null);
    let is_current = js_truthy(Some(&synced)) && synced == last_updated;
    let card_count = d.get("mainboard_count").cloned().unwrap_or(Value::Null);
    let card_target = target_size_for_format(d.get("format"));
    d.insert(
        "enabled".into(),
        Value::from(d.get("enabled") != Some(&Value::from(0))),
    );
    d.insert("current".into(), Value::from(is_current));
    d.insert("card_count".into(), card_count);
    d.insert("card_target".into(), Value::from(card_target));
    Value::Object(d)
}

/// Status for the UI: every author this user tracks, with per-deck freshness.
pub fn get_status(conn: &Connection, user_id: i64) -> Result<Vec<Row>, String> {
    let mut authors = query_rows(
        conn,
        "SELECT a.id, a.moxfield_user, a.display_name, a.profile_image_url,
            a.last_decklist_sync_at, a.last_content_check_at, a.last_error, a.created_at
     FROM moxfield_authors a WHERE a.user_id = ? ORDER BY a.created_at DESC",
        &params_of(vec![user_id.into()]),
    )?;
    for a in &mut authors {
        add_author_aggregates(conn, a)?;
        // EVERY tracked deck (no enabled filter), newest Moxfield change first.
        let decks = query_rows(
            conn,
            "SELECT md.public_id, md.name, md.format, md.mainboard_count, md.sideboard_count,
              md.last_updated_at, md.last_synced_updated_at, md.last_content_sync_at, md.last_error,
              md.enabled
       FROM moxfield_decks md WHERE md.author_id = ? ORDER BY md.last_updated_at DESC",
            &params_of(vec![row_i64(a, "id").into()]),
        )?;
        let decks: Vec<Value> = decks.into_iter().map(status_deck).collect();
        a.insert("decks".into(), Value::Array(decks));
    }
    Ok(authors)
}
