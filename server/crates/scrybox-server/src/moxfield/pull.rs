//! One deck's contents: pull from Moxfield and reconcile onto the local
//! mirror deck by logical card identity.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::card_cache::card_key_sql;
use crate::collection_writes::{alloc_lock, Tx};
use crate::mfx_payload::{
    board_counts, extract_deck_cards, extract_maybe_cards, js_to_string, js_truthy,
    scrybox_card_id, BoardEntry,
};
use crate::AppState;

use super::error::SyncError;
use super::mirror::{
    backfill_missing_cards, ensure_local_deck, mark_deck_commanders, replace_maybeboard,
    sum_by_card_id,
};
use super::sql::{
    db, exec, js_or, params_of, query_one, query_rows, report, row_i64, row_str, row_val,
    row_val_or_null, Row, P,
};

const CHECKOUT_RACE: &str = "Deck was checked out while Moxfield changes were syncing";

/// One logical card the mirror should hold: its identity key, the
/// representative printing id and the summed quantity.
struct Desired {
    key: String,
    id: String,
    quantity: i64,
}

/// Where the content goes.
enum Target {
    /// A live, checked-in mirror deck (possibly just created).
    Deck(i64),
    /// The mirror is Built (checked out): only its maybeboard may change.
    Built(i64),
}

fn placeholders(n: usize) -> String {
    vec!["?"; n].join(",")
}

/// Re-read the tracking row under the allocation lock. A content pull may
/// spend seconds in remote/cache I/O, so stale work can never recreate a
/// mirror that was paused or deleted while the request was in flight.
fn live_tracking_row(
    conn: &Connection,
    author: &Row,
    public_id: &str,
) -> Result<Option<Row>, SyncError> {
    let live_row = query_one(
        conn,
        "SELECT md.*
      FROM moxfield_decks md
      JOIN moxfield_authors ma ON ma.id = md.author_id
      WHERE md.author_id = ? AND md.public_id = ? AND ma.user_id = ?",
        &params_of(vec![
            row_i64(author, "id").into(),
            public_id.into(),
            row_i64(author, "user_id").into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    Ok(live_row.filter(|r| js_truthy(r.get("enabled"))))
}

/// Mint a fresh local mirror from the details payload and link it.
fn mint_mirror(
    conn: &Connection,
    author: &Row,
    row: &Row,
    details: &Value,
    public_id: &str,
) -> Result<i64, SyncError> {
    let mut synth = Map::new();
    synth.insert("publicId".into(), Value::String(public_id.to_string()));
    synth.insert(
        "name".into(),
        js_or(details.get("name"), &row_val_or_null(row, "name")).clone(),
    );
    synth.insert(
        "description".into(),
        js_or(details.get("description"), &Value::String(String::new())).clone(),
    );
    synth.insert(
        "format".into(),
        js_or(details.get("format"), &row_val_or_null(row, "format")).clone(),
    );
    let id = ensure_local_deck(conn, author, &synth)?;
    exec(
        conn,
        "UPDATE moxfield_decks SET bindarr_deck_id = ? WHERE id = ?",
        &params_of(vec![id.into(), row_i64(row, "id").into()]),
    )
    .map_err(SyncError::plain)?;
    Ok(id)
}

/// Resolve the mirror deck. A stored `bindarr_deck_id` can dangle if the
/// mirror deck was deleted through the generic deck-delete (which doesn't
/// clear the Moxfield pointer). Validate the pointer; if it's gone, re-mint
/// the mirror.
fn resolve_target(
    conn: &Connection,
    author: &Row,
    row: &Row,
    details: &Value,
    public_id: &str,
) -> Result<Target, SyncError> {
    let mut target_deck_id: Option<Value> = row_val(row, "bindarr_deck_id").cloned();
    if let Some(target) = target_deck_id.clone() {
        let alive = query_one(
            conn,
            "SELECT id, checked_out FROM decks WHERE id = ? AND source = 'moxfield'",
            &params_of(vec![target.into()]),
        )
        .map_err(SyncError::plain)?;
        if let Some(alive) = &alive {
            if js_truthy(alive.get("checked_out")) {
                return Ok(Target::Built(row_i64(alive, "id").unwrap_or(0)));
            }
        } else {
            target_deck_id = None;
            exec(
                conn,
                "UPDATE moxfield_decks SET bindarr_deck_id = NULL WHERE id = ?",
                &params_of(vec![row_i64(row, "id").into()]),
            )
            .map_err(SyncError::plain)?;
        }
    }
    let Some(v) = target_deck_id else {
        return mint_mirror(conn, author, row, details, public_id).map(Target::Deck);
    };
    let Ok(id) = js_to_string(&v).parse::<i64>() else {
        return Err(SyncError::plain("bindarr_deck_id is not a deck id"));
    };
    Ok(Target::Deck(id))
}

/// Logical card key per raw card id (None when the cache row has no key).
fn card_keys(
    conn: &Connection,
    raw: &[(String, i64)],
) -> Result<HashMap<String, Option<String>>, SyncError> {
    let mut keys_by_id: HashMap<String, Option<String>> = HashMap::new();
    if raw.is_empty() {
        return Ok(keys_by_id);
    }
    let args: Vec<P> = raw
        .iter()
        .map(|(id, _)| P::Val(Value::String(id.clone())))
        .collect();
    let cached = query_rows(
        conn,
        &format!(
            "SELECT id, {} AS card_key
       FROM card_cache WHERE id IN ({})",
            card_key_sql("card_cache"),
            placeholders(raw.len())
        ),
        &args,
    )
    .map_err(SyncError::plain)?;
    for c in cached {
        keys_by_id.insert(
            row_str(&c, "id").unwrap_or_default(),
            row_str(&c, "card_key").filter(|k| !k.is_empty()),
        );
    }
    Ok(keys_by_id)
}

/// Reconcile quantities by logical card identity. Moxfield can name more
/// than one printing of the same game card; retain one representative id
/// and sum those quantities instead of creating parallel deck rows.
fn merge_by_key(
    raw: &[(String, i64)],
    keys_by_id: &HashMap<String, Option<String>>,
) -> Result<Vec<Desired>, SyncError> {
    let mut desired: Vec<Desired> = Vec::new();
    let mut desired_index: HashMap<String, usize> = HashMap::new();
    for (id, quantity) in raw {
        let Some(key) = keys_by_id.get(id).and_then(Clone::clone) else {
            return Err(SyncError::plain(format!(
                "Card cache metadata is incomplete for {id}"
            )));
        };
        if let Some(&i) = desired_index.get(&key) {
            // exec-sync L1: saturating merge across printings.
            desired[i].quantity = desired[i].quantity.saturating_add(*quantity);
        } else {
            desired_index.insert(key.clone(), desired.len());
            desired.push(Desired {
                key,
                id: id.clone(),
                quantity: *quantity,
            });
        }
    }
    Ok(desired)
}

/// Delete current deck rows that are not desired (or whose cache row lost
/// its identity), guarded against a concurrent check-out. Returns the
/// surviving card ids grouped by logical key.
fn prune_current(
    conn: &Connection,
    deck_id: i64,
    wanted_keys: &HashSet<&str>,
) -> Result<HashMap<String, Vec<String>>, SyncError> {
    let current = query_rows(
        conn,
        &format!(
            "SELECT dc.card_id, {} AS card_key
    FROM deck_cards dc
    LEFT JOIN card_cache current_cc ON current_cc.id = dc.card_id
    WHERE dc.deck_id = ?
    ORDER BY dc.card_id
  ",
            card_key_sql("current_cc")
        ),
        &params_of(vec![deck_id.into()]),
    )
    .map_err(SyncError::plain)?;
    let mut current_by_key: HashMap<String, Vec<String>> = HashMap::new();
    for c in current {
        let card_id = row_str(&c, "card_id").unwrap_or_default();
        match row_str(&c, "card_key").filter(|k| !k.is_empty()) {
            Some(k) if wanted_keys.contains(k.as_str()) => {
                current_by_key.entry(k).or_default().push(card_id);
            }
            _ => {
                let changes = exec(
                    conn,
                    "DELETE FROM deck_cards
        WHERE deck_id = ? AND card_id = ?
          AND EXISTS (SELECT 1 FROM decks WHERE id = ? AND checked_out = 0)
      ",
                    &params_of(vec![
                        deck_id.into(),
                        Value::String(card_id).into(),
                        deck_id.into(),
                    ]),
                )
                .map_err(SyncError::plain)?;
                if changes == 0 {
                    return Err(SyncError::plain(CHECKOUT_RACE));
                }
            }
        }
    }
    Ok(current_by_key)
}

/// Set the representative row's quantity, zero the other printings, then
/// drop the zeroed rows.
fn update_existing(
    conn: &Connection,
    deck_id: i64,
    want: &Desired,
    existing_ids: &[String],
) -> Result<(), SyncError> {
    let representative = if existing_ids.contains(&want.id) {
        want.id.clone()
    } else {
        existing_ids[0].clone()
    };
    let mut args: Vec<P> = vec![
        Value::String(representative).into(),
        want.quantity.into(),
        deck_id.into(),
    ];
    for id in existing_ids {
        args.push(Value::String(id.clone()).into());
    }
    args.push(deck_id.into());
    let changes = exec(
        conn,
        &format!(
            "UPDATE deck_cards
        SET quantity = CASE WHEN card_id = ? THEN ? ELSE 0 END
        WHERE deck_id = ?
          AND card_id IN ({})
          AND EXISTS (SELECT 1 FROM decks WHERE id = ? AND checked_out = 0)
      ",
            placeholders(existing_ids.len())
        ),
        &args,
    )
    .map_err(SyncError::plain)?;
    if changes == 0 {
        return Err(SyncError::plain(CHECKOUT_RACE));
    }
    let mut del_args: Vec<P> = vec![deck_id.into()];
    for id in existing_ids {
        del_args.push(Value::String(id.clone()).into());
    }
    exec(
        conn,
        &format!(
            "DELETE FROM deck_cards
         WHERE deck_id = ? AND quantity <= 0
           AND card_id IN ({})",
            placeholders(existing_ids.len())
        ),
        &del_args,
    )
    .map_err(SyncError::plain)?;
    Ok(())
}

fn insert_new(conn: &Connection, deck_id: i64, want: &Desired) -> Result<(), SyncError> {
    let changes = exec(
        conn,
        "INSERT INTO deck_cards (deck_id, card_id, quantity)
        SELECT ?, ?, ?
        WHERE EXISTS (SELECT 1 FROM decks WHERE id = ? AND checked_out = 0)
      ",
        &params_of(vec![
            deck_id.into(),
            Value::String(want.id.clone()).into(),
            want.quantity.into(),
            deck_id.into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    if changes == 0 {
        return Err(SyncError::plain(CHECKOUT_RACE));
    }
    Ok(())
}

/// Bring the mirror's main and commander rows to the desired logical quantities and
/// flag its commanders. Returns nothing; any error aborts the transaction.
fn reconcile_cards(
    conn: &Connection,
    deck_id: i64,
    entries: &[BoardEntry],
) -> Result<(), SyncError> {
    let raw = sum_by_card_id(entries);
    let keys_by_id = card_keys(conn, &raw)?;
    let desired = merge_by_key(&raw, &keys_by_id)?;
    let wanted_keys: HashSet<&str> = desired.iter().map(|d| d.key.as_str()).collect();
    let current_by_key = prune_current(conn, deck_id, &wanted_keys)?;
    for want in &desired {
        match current_by_key.get(&want.key) {
            Some(existing_ids) if !existing_ids.is_empty() => {
                update_existing(conn, deck_id, want, existing_ids)?;
            }
            _ => insert_new(conn, deck_id, want)?,
        }
    }
    // Record which rows are the deck's commander(s), by logical card so a
    // reprint representative still carries the flag.
    let mut commander_keys: HashSet<String> = HashSet::new();
    for e in entries {
        if e.board != "commanders" {
            continue;
        }
        if let Some(Some(k)) = keys_by_id.get(&scrybox_card_id(&e.card)) {
            commander_keys.insert(k.clone());
        }
    }
    mark_deck_commanders(conn, deck_id, &commander_keys)
}

/// Refresh the tracking row: the stamp we just mirrored is now "current",
/// and the mirror picks up name drift from the details payload.
fn stamp_tracking_row(
    conn: &Connection,
    row: &Row,
    details: &Value,
    deck_id: i64,
) -> Result<(), SyncError> {
    let stamp = js_or(details.get("lastUpdatedAtUtc"), &Value::Null).clone();
    let board_count = |board: &str| -> Value {
        match details.get("boards").and_then(|b| b.get(board)) {
            Some(b) if js_truthy(Some(b)) => b.get("count").cloned().unwrap_or(Value::Null),
            _ => Value::Null,
        }
    };
    exec(
        conn,
        "UPDATE moxfield_decks SET
        last_synced_updated_at = ?, last_content_sync_at = CURRENT_TIMESTAMP, last_error = NULL,
        name = ?, format = ?,
        mainboard_count = ?, sideboard_count = ?, maybeboard_count = ?, commander_count = ?
     WHERE id = ?",
        &params_of(vec![
            stamp.into(),
            js_or(details.get("name"), &row_val_or_null(row, "name"))
                .clone()
                .into(),
            js_or(details.get("format"), &row_val_or_null(row, "format"))
                .clone()
                .into(),
            board_count("mainboard").into(),
            board_count("sideboard").into(),
            board_count("maybeboard").into(),
            board_count("commanders").into(),
            row_i64(row, "id").into(),
        ]),
    )
    .map_err(SyncError::plain)?;
    // Name drift between the summary list and the details payload.
    if js_truthy(details.get("name")) {
        exec(
            conn,
            "UPDATE decks SET name = ? WHERE id = ? AND source = 'moxfield'",
            &params_of(vec![
                details.get("name").cloned().unwrap_or(Value::Null).into(),
                deck_id.into(),
            ]),
        )
        .map_err(SyncError::plain)?;
    }
    Ok(())
}

/// The tracking row, as passed in or read from the DB.
fn tracking_row(
    st: &AppState,
    author: &Row,
    public_id: &str,
    known_row: Option<Row>,
) -> Result<Row, SyncError> {
    let row = if known_row.is_some() {
        known_row
    } else {
        let conn = db(st)?;
        query_one(
            &conn,
            "SELECT * FROM moxfield_decks WHERE author_id = ? AND public_id = ?",
            &params_of(vec![row_i64(author, "id").into(), public_id.into()]),
        )
        .map_err(SyncError::plain)?
    };
    row.ok_or_else(|| {
        let user = row_str(author, "moxfield_user").unwrap_or_default();
        SyncError::plain(format!("Deck {public_id} is not tracked for {user}"))
    })
}

/// Pull one deck's full contents from Moxfield and mirror onto the local deck.
pub async fn pull_deck_content(
    st: &AppState,
    author: &Row,
    public_id: &str,
    known_row: Option<Row>,
) -> Result<Row, SyncError> {
    // Only existence matters here: the row is re-read under the lock below.
    tracking_row(st, author, public_id, known_row)?;
    let details = st
        .mfx
        .get_deck_details(public_id)
        .await
        .map_err(SyncError::from_mox)?;
    let entries = extract_deck_cards(&details);
    let maybe_entries = extract_maybe_cards(&details);

    // Fetch/cache provider metadata BEFORE taking the allocation lock;
    // network I/O must never stall checkouts. From the first mirror-deck read
    // through the final reconciliation write, however, checkout and sync are
    // one ordered operation.
    let all_entries: Vec<BoardEntry> = entries
        .iter()
        .cloned()
        .chain(maybe_entries.iter().cloned())
        .collect();
    backfill_missing_cards(st, &all_entries).await?;

    let _guard = alloc_lock().lock().await;
    let conn = db(st)?;
    let mut tx = Tx::begin(&conn).map_err(SyncError::tx)?;
    let Some(row) = live_tracking_row(&conn, author, public_id)? else {
        tx.commit().map_err(SyncError::tx)?;
        return Ok(report([
            ("ok", Value::from(true)),
            ("skipped", Value::from(true)),
            ("public_id", Value::String(public_id.to_string())),
            (
                "reason",
                Value::String("tracking-disabled-or-removed".into()),
            ),
        ]));
    };
    let deck_id = match resolve_target(&conn, author, &row, &details, public_id)? {
        Target::Deck(id) => id,
        Target::Built(id) => {
            // Main/side boards stay frozen while built; the maybeboard
            // still syncs.
            replace_maybeboard(&conn, id, &maybe_entries)?;
            conn.execute(
                "UPDATE decks SET maybeboard_enabled = ?1 WHERE id = ?2",
                rusqlite::params![!maybe_entries.is_empty(), id],
            ).map_err(|e| SyncError::plain(e.to_string()))?;
            tx.commit().map_err(SyncError::tx)?;
            return Err(SyncError::conflict(
                "Check this deck in before syncing Moxfield changes",
            ));
        }
    };
    let side_entries: Vec<BoardEntry> = entries.iter().filter(|e| e.board == "sideboard").cloned().collect();
    let main_entries: Vec<BoardEntry> = entries.iter().filter(|e| e.board != "sideboard").cloned().collect();
    reconcile_cards(&conn, deck_id, &main_entries)?;
    conn.execute("DELETE FROM deck_sideboard_cards WHERE deck_id = ?1", [deck_id])
        .map_err(|e| SyncError::plain(e.to_string()))?;
    for (card_id, quantity) in sum_by_card_id(&side_entries) {
        conn.execute(
            "INSERT INTO deck_sideboard_cards (deck_id, card_id, quantity) VALUES (?1, ?2, ?3)",
            rusqlite::params![deck_id, card_id, quantity],
        ).map_err(|e| SyncError::plain(e.to_string()))?;
    }
    conn.execute(
        "UPDATE decks SET sideboard_enabled = ?1, maybeboard_enabled = ?2 WHERE id = ?3",
        rusqlite::params![!side_entries.is_empty(), !maybe_entries.is_empty(), deck_id],
    ).map_err(|e| SyncError::plain(e.to_string()))?;
    // Maybeboard: replaced wholesale (its own table, never in deck stats).
    replace_maybeboard(&conn, deck_id, &maybe_entries)?;
    stamp_tracking_row(&conn, &row, &details, deck_id)?;
    tx.commit().map_err(SyncError::tx)?;

    let counts = board_counts(&entries);
    Ok(report([
        ("ok", Value::from(true)),
        ("public_id", Value::String(public_id.to_string())),
        (
            "deck",
            js_or(details.get("name"), &row_val_or_null(&row, "name")).clone(),
        ),
        ("mainboard", Value::from(counts[0])),
        ("sideboard", Value::from(counts[1])),
        ("commanders", Value::from(counts[3])),
    ]))
}
