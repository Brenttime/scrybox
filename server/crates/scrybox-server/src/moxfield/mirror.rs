//! Local deck mirroring: card-cache backfill, the mirror deck itself, its
//! tracking row, commander flags, the maybeboard, and retirement.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::card_cache::{cache_normalized_cards, card_key_sql};
use crate::card_norm::{normalize_card, scryfall_uuid};
use crate::collection_writes::{alloc_lock, Tx};
use crate::mfx_payload::{
    js_to_string, js_truthy, mfx_format_label, scrybox_card_id, synthesize_moxfield_card,
    target_size_for_format, BoardEntry,
};
use crate::scryfall::ScryOpts;
use crate::AppState;

use super::error::SyncError;
use super::sql::{
    count_param, db, delete_mirror, exec, js_or, params_of, query_one, query_rows, row_i64,
    row_str, row_val, row_val_or_null, Row,
};

// ---------------------------------------------------------------------------
// Scryfall backfill for cards not yet in card_cache (backfillMissingCards)
// ---------------------------------------------------------------------------

/// Row-truthiness existence check — Node's `db.get('SELECT id …')`. Read the
/// TEXT id as text: casting to i64 would always fail and mark every card
/// missing. A query error counts as "not cached", exactly as before.
fn card_cached(conn: &Connection, id: &str) -> bool {
    conn.query_row("SELECT id FROM card_cache WHERE id = ?", [id], |r| {
        r.get::<_, Option<String>>(0)
    })
    .ok()
    .flatten()
    .is_some()
}

/// Uncached card ids (first entry per id, entry order) with their Moxfield
/// card blocks.
fn find_uncached(st: &AppState, entries: &[BoardEntry]) -> Result<Vec<(String, Value)>, SyncError> {
    let conn = db(st)?;
    let mut missing: Vec<(String, Value)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for e in entries {
        let id = scrybox_card_id(&e.card);
        if seen.insert(id.clone()) && !card_cached(&conn, &id) {
            missing.push((id, e.card.clone()));
        }
    }
    Ok(missing)
}

/// `bulkFetchByIdentifier` in 75-identifier batches. Rows carry only {id},
/// so a non-uuid id falls to {name:''} exactly like Node.
async fn fetch_from_scryfall(
    st: &AppState,
    missing: &[(String, Value)],
) -> Result<Vec<Row>, SyncError> {
    let mut fresh: Vec<Row> = Vec::new();
    for chunk in missing.chunks(75) {
        let identifiers: Vec<Value> = chunk
            .iter()
            .map(|(id, _)| match scryfall_uuid(Some(id)) {
                Some(uuid) => serde_json::json!({ "id": uuid }),
                None => serde_json::json!({ "name": "" }),
            })
            .collect();
        let mut body = Map::new();
        body.insert("identifiers".into(), Value::Array(identifiers));
        let resp = st
            .scry
            .post_retried(
                "/cards/collection",
                Value::Object(body),
                &ScryOpts::default(),
                3,
            )
            .await
            .map_err(|e| SyncError::plain(e.to_string()))?;
        let cards = resp
            .as_ref()
            .and_then(|v| v.get("data"))
            .and_then(Value::as_array);
        for raw in cards.into_iter().flatten() {
            if let Some(norm) = normalize_card(raw, None).as_object().cloned() {
                fresh.push(norm);
            }
        }
    }
    Ok(fresh)
}

/// Cards Scryfall itself has no record of, synthesized from the Moxfield
/// card block. Same TEXT-id caveat as `card_cached`: a broken check would
/// clobber the Scryfall row `cache_normalized_cards` just wrote.
fn synthesize_still_missing(
    st: &AppState,
    missing: &[(String, Value)],
) -> Result<Vec<Row>, SyncError> {
    let conn = db(st)?;
    let mut synthesized: Vec<Row> = Vec::new();
    for (id, card) in missing {
        if !card_cached(&conn, id) {
            synthesized.push(synthesize_moxfield_card(id, card));
        }
    }
    Ok(synthesized)
}

pub(super) async fn backfill_missing_cards(
    st: &AppState,
    entries: &[BoardEntry],
) -> Result<(), SyncError> {
    let missing = find_uncached(st, entries)?;
    if missing.is_empty() {
        return Ok(());
    }
    let fresh = fetch_from_scryfall(st, &missing).await?;
    if !fresh.is_empty() {
        let conn = db(st)?;
        cache_normalized_cards(&conn, &fresh).map_err(|e| SyncError::plain(e.to_string()))?;
    }
    let synthesized = synthesize_still_missing(st, &missing)?;
    if !synthesized.is_empty() {
        let names: Vec<String> = synthesized
            .iter()
            .filter_map(|c| c.get("name").and_then(Value::as_str).map(str::to_string))
            .collect();
        tracing::warn!(
            "Moxfield sync: {} card(s) unknown to Scryfall — synthesized from Moxfield data: {}",
            synthesized.len(),
            names.join(", ")
        );
        let conn = db(st)?;
        cache_normalized_cards(&conn, &synthesized).map_err(|e| SyncError::plain(e.to_string()))?;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Local deck mirroring
// ---------------------------------------------------------------------------

/// Sum duplicate card ids in first-appearance order (JS Map semantics).
/// exec-sync L1: quantity is parseInt of untrusted JSON (up to `i64::MAX`);
/// release builds have no overflow checks, so saturate instead of wrapping
/// to a negative deck quantity.
pub(super) fn sum_by_card_id(entries: &[BoardEntry]) -> Vec<(String, i64)> {
    let mut summed: Vec<(String, i64)> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for e in entries {
        let id = scrybox_card_id(&e.card);
        if let Some(&i) = index.get(&id) {
            summed[i].1 = summed[i].1.saturating_add(e.quantity);
        } else {
            index.insert(id.clone(), summed.len());
            summed.push((id, e.quantity));
        }
    }
    summed
}

/// Flag deck rows whose logical card is in `commander_keys`; clear the rest.
/// Always runs over EVERY `deck_cards` row — the `IS NOT ?` guard keeps the
/// write count honest while still normalising NULL rows to 0.
pub(super) fn mark_deck_commanders(
    conn: &Connection,
    deck_id: i64,
    commander_keys: &HashSet<String>,
) -> Result<(), SyncError> {
    let rows = query_rows(
        conn,
        &format!(
            "SELECT dc.card_id, {} AS card_key
    FROM deck_cards dc LEFT JOIN card_cache cc ON cc.id = dc.card_id
    WHERE dc.deck_id = ?",
            card_key_sql("cc")
        ),
        &params_of(vec![deck_id.into()]),
    )
    .map_err(SyncError::plain)?;
    for row in rows {
        let key = row_str(&row, "card_key").filter(|k| !k.is_empty());
        let flag: i64 = match &key {
            Some(k) if commander_keys.contains(k) => 1,
            _ => 0,
        };
        let card_id = row_val_or_null(&row, "card_id");
        exec(
            conn,
            "UPDATE deck_cards SET is_commander = ? WHERE deck_id = ? AND card_id = ? AND is_commander IS NOT ?",
            &params_of(vec![flag.into(), deck_id.into(), card_id.into(), flag.into()]),
        )
        .map_err(SyncError::plain)?;
    }
    Ok(())
}

/// Replace a deck's maybeboard rows. `deck_maybe_cards` is display-only: it
/// never feeds totals, stats, value or checkout allocation, so it is
/// refreshed even for checked-out decks.
pub(super) fn replace_maybeboard(
    conn: &Connection,
    deck_id: i64,
    maybe_entries: &[BoardEntry],
) -> Result<(), SyncError> {
    let summed = sum_by_card_id(maybe_entries);
    exec(
        conn,
        "DELETE FROM deck_maybe_cards WHERE deck_id = ?",
        &params_of(vec![deck_id.into()]),
    )
    .map_err(SyncError::plain)?;
    for (card_id, quantity) in summed {
        exec(
            conn,
            "INSERT INTO deck_maybe_cards (deck_id, card_id, quantity)
       SELECT ?, ?, ? WHERE EXISTS (SELECT 1 FROM card_cache WHERE id = ?)",
            &params_of(vec![
                deck_id.into(),
                card_id.clone().into(),
                quantity.into(),
                card_id.into(),
            ]),
        )
        .map_err(SyncError::plain)?;
    }
    Ok(())
}

/// Create the local mirror deck for a summary (or details-derived summary) if
/// one does not already exist. Returns the local deck id. An existing row is
/// returned UNTOUCHED — renames flow through `upsertTrackingRow`'s UPDATE.
pub(super) fn ensure_local_deck(
    conn: &Connection,
    author: &Row,
    summary: &Row,
) -> Result<i64, SyncError> {
    let user_id = row_i64(author, "user_id");
    let existing = query_one(
        conn,
        "SELECT id FROM decks WHERE user_id = ? AND moxfield_public_id = ?",
        &params_of(vec![
            user_id.into(),
            js_or(summary.get("publicId"), &Value::Null).clone().into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    if let Some(existing) = existing {
        return Ok(row_i64(&existing, "id").unwrap_or(0));
    }
    let public_id = js_or(summary.get("publicId"), &Value::Null).clone();
    let name = js_or(summary.get("name"), &public_id).clone();
    let description = js_or(summary.get("description"), &Value::String(String::new())).clone();
    let format = summary.get("format");
    exec(
        conn,
        "INSERT INTO decks (name, description, format, category, accent_color, target_size, user_id, source, moxfield_public_id)
     VALUES (?, ?, ?, 'Moxfield Sync', '#22d3ee', ?, ?, 'moxfield', ?)",
        &params_of(vec![
            name.clone().into(),
            description.into(),
            Value::String(mfx_format_label(format)).into(),
            target_size_for_format(format).into(),
            user_id.into(),
            public_id.into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    let last_id = conn.last_insert_rowid();
    tracing::info!(
        "Moxfield sync: created local deck #{} \"{}\" for {}",
        last_id,
        js_to_string(&name),
        row_str(author, "moxfield_user").unwrap_or_default()
    );
    Ok(last_id)
}

/// Upsert the `moxfield_decks` row for a remote summary and read it back.
fn upsert_deck_row(
    conn: &Connection,
    live_author: &Row,
    summary: &Value,
) -> Result<Row, SyncError> {
    let public_id = summary.get("publicId").cloned().unwrap_or(Value::Null);
    let null = Value::Null;
    // 10 placeholders, 9 Node params: the 10th (bindarr_deck_id) gets
    // undefined → NULL on insert, and COALESCE keeps the live value on update.
    // commander_count is bound NULL and NEVER updated here.
    exec(
        conn,
        "INSERT INTO moxfield_decks
         (author_id, public_id, name, format, mainboard_count, sideboard_count, maybeboard_count, commander_count, last_updated_at, bindarr_deck_id)
       VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
       ON CONFLICT(author_id, public_id) DO UPDATE SET
         name = excluded.name,
         format = excluded.format,
         mainboard_count = excluded.mainboard_count,
         sideboard_count = excluded.sideboard_count,
         maybeboard_count = excluded.maybeboard_count,
         last_updated_at = excluded.last_updated_at,
         bindarr_deck_id = COALESCE(excluded.bindarr_deck_id, moxfield_decks.bindarr_deck_id)",
        &params_of(vec![
            row_i64(live_author, "id").into(),
            public_id.clone().into(),
            js_or(summary.get("name"), &public_id).clone().into(),
            js_or(summary.get("format"), &null).clone().into(),
            count_param(summary.get("mainboardCount")),
            count_param(summary.get("sideboardCount")),
            count_param(summary.get("maybeboardCount")),
            null.clone().into(),
            js_or(summary.get("lastUpdatedAtUtc"), &null).clone().into(),
            null.clone().into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    query_one(
        conn,
        "SELECT * FROM moxfield_decks WHERE author_id = ? AND public_id = ?",
        &params_of(vec![row_i64(live_author, "id").into(), public_id.into()]),
    )
    .map_err(SyncError::plain)?
    .ok_or_else(|| SyncError::plain("Moxfield tracking row disappeared"))
}

/// Create (or find) the local mirror for an enabled, unlinked tracking row
/// and link it. The row inside the transaction is authoritative: a
/// concurrent disable must never be undone by late deck-list work.
fn link_mirror_if_enabled(
    conn: &Connection,
    live_author: &Row,
    summary: &Value,
    row: &mut Row,
) -> Result<(), SyncError> {
    // JS: !row.bindarr_deck_id && row.enabled !== 0 — NULL enabled !== 0.
    if js_truthy(row.get("bindarr_deck_id")) || row.get("enabled") == Some(&Value::from(0)) {
        return Ok(());
    }
    // ensureLocalDeck reads publicId/name/description/format off the summary.
    let mut summary_like = Map::new();
    for k in ["publicId", "name", "description", "format"] {
        if let Some(v) = summary.get(k) {
            summary_like.insert(k.to_string(), v.clone());
        }
    }
    let deck_id = ensure_local_deck(conn, live_author, &summary_like)?;
    let changes = exec(
        conn,
        "UPDATE moxfield_decks SET bindarr_deck_id = ? WHERE id = ?",
        &params_of(vec![deck_id.into(), row_i64(row, "id").into()]),
    )
    .map_err(SyncError::plain)?;
    if changes != 1 {
        return Err(SyncError::plain(
            "Moxfield tracking row disappeared while linking its mirror",
        ));
    }
    row.insert("bindarr_deck_id".into(), Value::from(deck_id));
    Ok(())
}

/// Keep the tracking row for a deck in step with the remote summary, and link
/// the local deck to it. Only creates the local mirror when the deck is
/// enabled — an unchecked deck is tracked (so re-enabling is instant) but
/// never imported. Returns None when the author vanished mid-sync.
pub(super) async fn upsert_tracking_row(
    st: &AppState,
    author: &Row,
    summary: &Value,
) -> Result<Option<Row>, SyncError> {
    let author_id = row_i64(author, "id");
    let author_user_id = row_i64(author, "user_id");
    let _guard = alloc_lock().lock().await;
    let conn = db(st)?;
    let mut tx = Tx::begin(&conn).map_err(SyncError::tx)?;

    // Discovery is remote work and may finish after the author was removed.
    // Revalidate lifecycle ownership inside the same lock/transaction used by
    // teardown before creating or linking a local mirror.
    let live_author = query_one(
        &conn,
        "SELECT * FROM moxfield_authors WHERE id = ? AND user_id = ?",
        &params_of(vec![author_id.into(), author_user_id.into()]),
    )
    .map_err(SyncError::plain)?;
    let Some(live_author) = live_author else {
        tx.rollback();
        return Ok(None);
    };

    let mut row = upsert_deck_row(&conn, &live_author, summary)?;
    if let Err(err) = link_mirror_if_enabled(&conn, &live_author, summary, &mut row) {
        tx.rollback();
        return Err(err);
    }
    // Renames on Moxfield propagate to the mirror.
    let public_id = summary.get("publicId").cloned().unwrap_or(Value::Null);
    let empty = Value::String(String::new());
    exec(
        &conn,
        "UPDATE decks SET name = ?, description = ? WHERE id = ? AND moxfield_public_id = ? AND source = 'moxfield'",
        &params_of(vec![
            js_or(summary.get("name"), &public_id).clone().into(),
            js_or(summary.get("description"), &empty).clone().into(),
            row_val_or_null(&row, "bindarr_deck_id").into(),
            public_id.into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    tx.commit().map_err(SyncError::tx)?;
    Ok(Some(row))
}

/// Retire a tracked deck: drop the local mirror and its tracking row. Cards
/// stay in `card_cache` (they may be referenced by other decks and by price
/// history).
pub(super) async fn retire_deck(
    st: &AppState,
    author_id: Option<i64>,
    public_id: &str,
) -> Result<bool, SyncError> {
    let _guard = alloc_lock().lock().await;
    let conn = db(st)?;
    let mut tx = Tx::begin(&conn).map_err(SyncError::tx)?;
    let row = query_one(
        &conn,
        "SELECT md.bindarr_deck_id, d.checked_out
      FROM moxfield_decks md
      LEFT JOIN decks d ON d.id = md.bindarr_deck_id
      WHERE md.author_id = ? AND md.public_id = ?",
        &params_of(vec![author_id.into(), public_id.into()]),
    )
    .map_err(SyncError::plain)?;
    let Some(row) = row else {
        tx.commit().map_err(SyncError::tx)?;
        return Ok(false);
    };
    if js_truthy(row.get("checked_out")) {
        tx.rollback();
        return Err(SyncError::conflict(
            "Check this deck in before removing its Moxfield mirror",
        ));
    }
    if let Some(bind) = row_val(&row, "bindarr_deck_id") {
        delete_mirror(&conn, bind)?;
    }
    exec(
        &conn,
        "DELETE FROM moxfield_decks WHERE author_id = ? AND public_id = ?",
        &params_of(vec![author_id.into(), public_id.into()]),
    )
    .map_err(SyncError::plain)?;
    tx.commit().map_err(SyncError::tx)?;
    tracing::info!("Moxfield sync: retired deck \"{public_id}\" (removed on Moxfield)");
    Ok(true)
}
