//! Pure planning for the `ManaBox` sync: loads the current collection/lists
//! state and folds the parsed CSV rows into add/remove plan entries. No HTTP,
//! no SQL writes (the apply transaction lives in `routes`).

use rusqlite::types::Value as SqlValue;
use serde_json::{Map, Value};
use std::collections::HashMap;

use crate::card_cache::cache_normalized_cards;
use crate::card_norm::{normalize_card, scryfall_uuid};
use crate::mfx_payload::{js_to_string, js_truthy};
use crate::scryfall::ScryOpts;
use crate::AppState;

use super::export::{
    identity_mismatch, parse_manabox_export, CardRow, ListEntry, OwnedRow, Rejected,
};

// ---------------------------------------------------------------------------
// planCollection
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct CollRow {
    pub id: i64,
    pub card_id: String,
    pub quantity: i64,
    pub printing: Option<String>,
    pub condition: Option<String>,
    pub language: Option<String>,
    pub added_at: Option<String>,
    pub source: Option<String>,
}

fn js_str(o: Option<&str>) -> String {
    // `${v}` over a node-sqlite3 column value: null -> "null".
    o.map_or_else(|| "null".to_string(), str::to_owned)
}

fn key_of_row(c: &CollRow) -> String {
    format!(
        "{}|{}|{}|{}",
        c.card_id,
        js_str(c.printing.as_deref()),
        js_str(c.condition.as_deref()),
        js_str(c.language.as_deref())
    )
}

#[derive(Clone, Debug, Default)]
pub struct AddRow {
    pub card_id: String,
    pub printing: String,
    pub condition: String,
    pub language: String,
    pub purchase_price: Option<f64>,
    pub added_at: Option<String>,
}

#[derive(Debug, Default)]
pub struct CollPlan {
    pub remove: Vec<CollRow>,
    pub redate: Vec<(i64, String)>,
    pub add: Vec<AddRow>,
}

/// Collection rows sharing one identity key (keyOf), as folded by
/// `group_rows_by_key`.
struct KeyGroup {
    key: String,
    /// Indexes into the input rows whose source is 'manabox'.
    manabox_idxs: Vec<usize>,
    /// Quantity sum over rows NOT sourced from `ManaBox`.
    hand: i64,
    /// Quantity sum over every row with this key.
    total: i64,
}

/// Fold the collection rows into insertion-ordered identity groups (Node's
/// `byKey[key] ??= {manabox: [], hand: 0, total: 0}` accumulation).
fn group_rows_by_key(rows: &[CollRow]) -> (Vec<KeyGroup>, HashMap<String, usize>) {
    let mut by_key: Vec<KeyGroup> = Vec::new();
    let mut by_idx: HashMap<String, usize> = HashMap::new();
    for (i, c) in rows.iter().enumerate() {
        let k = key_of_row(c);
        let gi = if let Some(x) = by_idx.get(&k) {
            *x
        } else {
            by_key.push(KeyGroup {
                key: k.clone(),
                manabox_idxs: Vec::new(),
                hand: 0,
                total: 0,
            });
            by_idx.insert(k.clone(), by_key.len() - 1);
            by_key.len() - 1
        };
        let g = &mut by_key[gi];
        g.total += c.quantity;
        if c.source.as_deref() == Some("manabox") {
            g.manabox_idxs.push(i);
        } else {
            g.hand += c.quantity;
        }
    }
    (by_key, by_idx)
}

/// Read-only inputs shared by the per-key reconciliation in `plan_collection`.
struct ReconcileCtx<'a> {
    rows: &'a [CollRow],
    owned: &'a [OwnedRow],
    by_key: &'a [KeyGroup],
    by_idx: &'a HashMap<String, usize>,
    want: &'a HashMap<String, usize>,
}

/// Reconcile one identity key against what `ManaBox` owns: keep `owned` copies
/// (ascending by id, consuming the `ManaBox` added dates), delete the surplus
/// manabox rows, re-date the kept ones whose date drifted, and queue the
/// missing copies for insertion.
fn reconcile_key(plan: &mut CollPlan, ctx: &ReconcileCtx<'_>, k: &str) {
    let ReconcileCtx {
        rows,
        owned,
        by_key,
        by_idx,
        want,
    } = *ctx;
    let gi = by_idx.get(k).copied();
    let mut sorted: Vec<usize> = gi
        .map(|x| by_key[x].manabox_idxs.clone())
        .unwrap_or_default();
    let total = gi.map_or(0, |x| by_key[x].total);
    let o_idx = want.get(k).copied();
    let owned_qty = o_idx.map_or(0, |x| owned[x].quantity);
    let mut dates: Vec<Option<String>> = o_idx.map(|x| owned[x].dates.clone()).unwrap_or_default();
    let mut keep = owned_qty;
    sorted.sort_by_key(|&i| rows[i].id); // (a,b) => a.id - b.id, stable
    let mut removed_qty_this_key: i64 = 0;
    for &i in &sorted {
        let c = &rows[i];
        if keep >= c.quantity {
            keep -= c.quantity;
            let take = (c.quantity as usize).min(dates.len());
            let d = dates.first().cloned().flatten();
            dates.drain(..take);
            if let Some(d) = d.filter(|d| Some(d) != c.added_at.as_ref()) {
                plan.redate.push((c.id, d));
            }
        } else {
            removed_qty_this_key += c.quantity;
            plan.remove.push(c.clone());
        }
    }
    let kept = total - removed_qty_this_key;
    if let Some(oi) = o_idx {
        let o = &owned[oi];
        let mut n = kept;
        while n < owned_qty {
            plan.add.push(AddRow {
                card_id: o.card_id.clone(),
                printing: o.printing.clone(),
                condition: o.condition.clone(),
                language: o.language.clone(),
                purchase_price: o.purchase_price,
                added_at: if dates.is_empty() {
                    None
                } else {
                    dates.remove(0).filter(|s| !s.is_empty())
                },
            });
            n += 1;
        }
    }
}

/// The diff between the collection (quantity>0) and the `ManaBox` owned set.
pub fn plan_collection(rows: &[CollRow], owned: &[OwnedRow]) -> CollPlan {
    let mut want: HashMap<String, usize> = HashMap::new();
    for (i, o) in owned.iter().enumerate() {
        want.insert(o.key.clone(), i);
    }
    let (by_key, by_idx) = group_rows_by_key(rows);
    // Union: collection keys in first-row order, then owned-only keys in
    // owned order (JS Set semantics).
    let mut keys: Vec<String> = by_key.iter().map(|g| g.key.clone()).collect();
    let key_set: std::collections::HashSet<String> = keys.iter().cloned().collect();
    for o in owned {
        if !key_set.contains(&o.key) {
            keys.push(o.key.clone());
        }
    }
    let mut plan = CollPlan::default();
    let ctx = ReconcileCtx {
        rows,
        owned,
        by_key: &by_key,
        by_idx: &by_idx,
        want: &want,
    };
    for k in keys {
        reconcile_key(&mut plan, &ctx, &k);
    }
    plan
}

// ---------------------------------------------------------------------------
// planLists
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct ExistingList {
    pub id: i64,
    pub name: String,
    pub source: Option<String>,
    pub cards: Vec<(String, i64)>,
}

#[derive(Debug, Default)]
pub struct ListsPlan {
    pub create: Vec<(String, Vec<ListEntry>)>,
    pub update: Vec<(i64, String, Vec<ListEntry>)>,
    pub skipped: Vec<String>,
}

pub fn plan_lists(
    existing: &[ExistingList],
    csv_lists: &[(String, Vec<(String, ListEntry)>)],
) -> ListsPlan {
    let mut out = ListsPlan::default();
    for (name, cards) in csv_lists {
        let entries: Vec<ListEntry> = cards.iter().map(|(_, e)| e.clone()).collect();
        let ex = existing.iter().find(|l| l.name == *name);
        let Some(ex) = ex else {
            out.create.push((name.clone(), entries));
            continue;
        };
        if ex.source.as_deref() != Some("manabox") {
            out.skipped.push(name.clone());
            continue;
        }
        let same = ex.cards.len() == entries.len()
            && entries.iter().all(|e| {
                ex.cards
                    .iter()
                    .find(|(cid, _)| cid == &e.card_id)
                    .map(|(_, q)| *q)
                    == Some(e.quantity)
            });
        if !same {
            out.update.push((ex.id, name.clone(), entries));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// cardsById — cache probe + rate-limited bulk fetch on the shared paced queue
// ---------------------------------------------------------------------------

const CACHE_CHUNK: usize = 500;
const COLLECTION_BATCH: usize = 75;

pub(super) fn q(list: &[SqlValue]) -> impl rusqlite::Params + '_ {
    rusqlite::params_from_iter(list.iter())
}

fn text_of(m: &Map<String, Value>, k: &str) -> Option<String> {
    m.get(k).and_then(Value::as_str).map(ToString::to_string)
}

pub async fn cards_by_id(
    st: &AppState,
    ids: &[String],
) -> Result<HashMap<String, CardRow>, String> {
    let mut list: Vec<String> = Vec::new();
    let mut seen: std::collections::HashSet<&str> = std::collections::HashSet::new();
    for id in ids {
        if seen.insert(id.as_str()) {
            list.push(id.clone());
        }
    }
    let mut out: HashMap<String, CardRow> = HashMap::new();
    let pool = st.db.as_ref().ok_or("no db")?;
    for chunk in list.chunks(CACHE_CHUNK) {
        let conn = pool.get().map_err(|e| e.to_string())?;
        let ph = vec!["?"; chunk.len()].join(",");
        let params: Vec<SqlValue> = chunk.iter().map(|s| SqlValue::Text(s.clone())).collect();
        let mut stmt = conn
            .prepare(&format!(
                "SELECT id, name, printed_name, set_id, number FROM card_cache WHERE id IN ({ph})"
            ))
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(q(&params), |r| {
                Ok(CardRow {
                    id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                    name: r.get::<_, Option<String>>(1)?,
                    printed_name: r.get::<_, Option<String>>(2)?,
                    set_id: r.get::<_, Option<String>>(3)?,
                    number: r.get::<_, Option<String>>(4)?,
                })
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            let r = r.map_err(|e| e.to_string())?;
            out.insert(r.id.clone(), r);
        }
    }
    let missing: Vec<String> = list
        .iter()
        .filter(|id| !out.contains_key(*id))
        .cloned()
        .collect();
    if !missing.is_empty() {
        backfill_missing(st, pool, &missing, &mut out).await?;
    }
    Ok(out)
}

/// Fetch ids absent from `card_cache` via the Scryfall collection endpoint
/// (Node's cardsById missing branch), cache the normalized rows, and merge
/// them into `out`.
async fn backfill_missing(
    st: &AppState,
    pool: &crate::db::DbPool,
    missing: &[String],
    out: &mut HashMap<String, CardRow>,
) -> Result<(), String> {
    let mut fresh: Vec<Map<String, Value>> = Vec::new();
    for chunk in missing.chunks(COLLECTION_BATCH) {
        let identifiers: Vec<Value> = chunk
            .iter()
            .map(|id| match scryfall_uuid(Some(id)) {
                Some(uuid) => serde_json::json!({ "id": uuid }),
                None => serde_json::json!({ "name": "" }),
            })
            .collect();
        let mut body = Map::new();
        body.insert("identifiers".into(), Value::Array(identifiers));
        let resp = st
            .scry
            // Node: scryPostRetried default retries = 4 attempts on 429.
            .post_retried(
                "/cards/collection",
                Value::Object(body),
                &ScryOpts::default(),
                4,
            )
            .await
            .map_err(|e| e.to_string())?;
        if let Some(batch) = resp
            .as_ref()
            .and_then(|v| v.get("data"))
            .and_then(Value::as_array)
        {
            fresh.extend(
                batch
                    .iter()
                    .filter_map(|raw| normalize_card(raw, None).as_object().cloned()),
            );
        }
    }
    if fresh.is_empty() {
        return Ok(());
    }
    let conn = pool.get().map_err(|e| e.to_string())?;
    cache_normalized_cards(&conn, &fresh).map_err(|e| e.to_string())?;
    for c in &fresh {
        let id = text_of(c, "id").unwrap_or_default();
        out.insert(
            id.clone(),
            CardRow {
                id,
                name: text_of(c, "name"),
                printed_name: text_of(c, "printed_name"),
                set_id: text_of(c, "set_id"),
                number: text_of(c, "number"),
            },
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// buildPlan + summary + report
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct Summary {
    pub csv_rows: i64,
    pub owned: i64,
    pub before: i64,
    pub after: i64,
    pub add: i64,
    pub remove: i64,
    pub redate: i64,
    pub hand_added: i64,
    pub lists_create: i64,
    pub lists_update: i64,
    pub lists_skipped: Vec<String>,
    pub rejected: i64,
}

impl Summary {
    pub fn value(&self) -> Value {
        let mut m = Map::new();
        m.insert("csvRows".into(), Value::from(self.csv_rows));
        m.insert("owned".into(), Value::from(self.owned));
        m.insert("before".into(), Value::from(self.before));
        m.insert("after".into(), Value::from(self.after));
        m.insert("add".into(), Value::from(self.add));
        m.insert("remove".into(), Value::from(self.remove));
        m.insert("redate".into(), Value::from(self.redate));
        m.insert("handAdded".into(), Value::from(self.hand_added));
        m.insert("listsCreate".into(), Value::from(self.lists_create));
        m.insert("listsUpdate".into(), Value::from(self.lists_update));
        m.insert(
            "listsSkipped".into(),
            Value::Array(
                self.lists_skipped
                    .iter()
                    .map(|s| Value::String(s.clone()))
                    .collect(),
            ),
        );
        m.insert("rejected".into(), Value::from(self.rejected));
        Value::Object(m)
    }
}

#[derive(Debug)]
pub struct Plan {
    pub summary: Summary,
    pub coll: CollPlan,
    pub lists: ListsPlan,
    pub rejected: Vec<Rejected>,
    pub cards: HashMap<String, CardRow>,
}

pub enum BuildOutcome {
    Plan(Box<Plan>),
    /// parseManaboxExport's `error` field — the route answers 400 {error}.
    BadRequest(String),
    /// A thrown leg (Scryfall fetch, DB) — the route's catch arm.
    ServerError(String),
}

/// buildPlan's `includeLists` gate (SB011: enum over bool).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncludeLists {
    Yes,
    No,
}

/// The APPLIED/PREVIEW header switch for `report()` (SB011: enum over bool).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportMode {
    Applied,
    Preview,
}

/// Keep only owned rows whose identity agrees with the resolved Scryfall
/// card; rejects land in `rejected` in CSV order (Node's forEach).
fn verify_owned_rows(
    parsed: &[OwnedRow],
    cards: &HashMap<String, CardRow>,
    rejected: &mut Vec<Rejected>,
) -> Vec<OwnedRow> {
    parsed
        .iter()
        .filter(
            |o| match identity_mismatch(&o.expect, cards.get(&o.card_id)) {
                Some(why) => {
                    rejected.push(Rejected {
                        line: None,
                        name: o.expect.name.clone(),
                        reason: why,
                        quantity: Some(o.quantity),
                    });
                    false
                }
                None => true,
            },
        )
        .cloned()
        .collect()
}

/// List-entry rejects delete from the (name, entries) vecs (Node keeps the
/// name even when every entry is rejected, so push is unconditional).
fn verify_list_rows(
    parsed: &[(String, Vec<(String, ListEntry)>)],
    cards: &HashMap<String, CardRow>,
    rejected: &mut Vec<Rejected>,
) -> Vec<(String, Vec<(String, ListEntry)>)> {
    let mut lists: Vec<(String, Vec<(String, ListEntry)>)> = Vec::new();
    for (name, m) in parsed {
        let mut kept_entries = Vec::new();
        for (cid, e) in m {
            match identity_mismatch(&e.expect, cards.get(cid)) {
                Some(why) => rejected.push(Rejected {
                    line: None,
                    name: e.expect.name.clone(),
                    reason: format!("{why} (list {name})"),
                    quantity: Some(e.quantity),
                }),
                None => kept_entries.push((cid.clone(), e.clone())),
            }
        }
        lists.push((name.clone(), kept_entries));
    }
    lists
}

/// The user's collection rows, in table order (Node's SELECT).
fn load_coll_rows(pool: &crate::db::DbPool, user_id: i64) -> Result<Vec<CollRow>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare(
            "SELECT id, card_id, quantity, printing, condition, language, added_at, source FROM collection WHERE user_id = ?",
        )
        .map_err(|e| e.to_string())?;
    let params = vec![SqlValue::Integer(user_id)];
    let rows = stmt
        .query_map(q(&params), |r| {
            Ok(CollRow {
                id: r.get(0)?,
                card_id: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                quantity: r.get::<_, Option<i64>>(2)?.unwrap_or(0),
                printing: r.get::<_, Option<String>>(3)?,
                condition: r.get::<_, Option<String>>(4)?,
                language: r.get::<_, Option<String>>(5)?,
                added_at: r.get::<_, Option<String>>(6)?,
                source: r.get::<_, Option<String>>(7)?,
            })
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok(rows)
}

/// Existing manabox-tagged lists folded through `plan_lists` against the CSV.
fn load_lists_plan(
    pool: &crate::db::DbPool,
    user_id: i64,
    lists: &[(String, Vec<(String, ListEntry)>)],
) -> Result<ListsPlan, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, name, source FROM card_lists WHERE user_id = ?")
        .map_err(|e| e.to_string())?;
    let params = vec![SqlValue::Integer(user_id)];
    let ls: Vec<(i64, String, Option<String>)> = stmt
        .query_map(q(&params), |r| {
            Ok((
                r.get(0)?,
                r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let existing: Option<Vec<ExistingList>> = ls
        .into_iter()
        .map(|(id, name, source)| {
            let mut stmt = conn
                .prepare("SELECT card_id, quantity FROM list_cards WHERE list_id = ?")
                .ok()?;
            let params = vec![SqlValue::Integer(id)];
            let cards = stmt
                .query_map(q(&params), |r| {
                    Ok((
                        r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                        r.get::<_, Option<i64>>(1)?.unwrap_or(0),
                    ))
                })
                .ok()?
                .collect::<Result<Vec<_>, _>>()
                .ok()?;
            Some(ExistingList {
                id,
                name,
                source,
                cards,
            })
        })
        .collect();
    let Some(existing) = existing else {
        return Err("list query failed".into());
    };
    Ok(plan_lists(&existing, lists))
}

/// Inputs to the Node summary object.
struct SummaryInput<'a> {
    csv_rows: i64,
    rows: &'a [CollRow],
    owned: &'a [OwnedRow],
    coll: &'a CollPlan,
    lists_plan: &'a ListsPlan,
    rejected: &'a [Rejected],
}

/// Mirror of Node's summary object (key order lives in `Summary::value`).
fn summary_of(input: &SummaryInput<'_>) -> Summary {
    let SummaryInput {
        csv_rows,
        rows,
        owned,
        coll,
        lists_plan,
        rejected,
    } = *input;
    let before: i64 = rows.iter().map(|r| r.quantity).sum();
    let removed: i64 = coll.remove.iter().map(|r| r.quantity).sum();
    Summary {
        csv_rows,
        owned: owned.iter().map(|o| o.quantity).sum(),
        before,
        after: before - removed + coll.add.len() as i64,
        add: coll.add.len() as i64,
        remove: removed,
        redate: coll.redate.len() as i64,
        hand_added: rows
            .iter()
            .filter(|r| r.source.as_deref() != Some("manabox"))
            .count() as i64,
        lists_create: lists_plan.create.len() as i64,
        lists_update: lists_plan.update.len() as i64,
        lists_skipped: lists_plan.skipped.clone(),
        rejected: rejected.len() as i64,
    }
}

pub async fn build_plan(
    st: &AppState,
    user_id: i64,
    csv: Value,
    include_lists: IncludeLists,
) -> BuildOutcome {
    // req.body?.csv — parseCsv does String(text): a missing key stringifies
    // undefined/null to 'undefined'/'null' — a one-cell CSV whose rows.slice(1)
    // is empty, so every non-string csv ends up 'The file is empty.'. js_to_string
    // mirrors JS String() for the exotic shapes.
    let csv_text = match csv {
        Value::String(s) => s,
        other => js_to_string(&other),
    };
    // Review exec-sync M2: a 40 MB parse must not pin a runtime worker.
    let parsed = match tokio::task::spawn_blocking(move || parse_manabox_export(&csv_text)).await {
        Ok(Ok(p)) => p,
        Ok(Err(e)) => return BuildOutcome::BadRequest(e),
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    };
    let mut entry_ids: Vec<String> = parsed.owned.iter().map(|o| o.card_id.clone()).collect();
    for (_, m) in &parsed.lists {
        for (cid, _) in m {
            entry_ids.push(cid.clone());
        }
    }
    let cards = match cards_by_id(st, &entry_ids).await {
        Ok(c) => c,
        Err(e) => return BuildOutcome::ServerError(e),
    };
    // Every printing must agree with the CSV's set, collector number and name.
    let mut rejected = parsed.errors.clone();
    let owned = verify_owned_rows(&parsed.owned, &cards, &mut rejected);
    let lists = verify_list_rows(&parsed.lists, &cards, &mut rejected);
    let Some(pool) = st.db.as_ref() else {
        return BuildOutcome::ServerError("no db".into());
    };
    let rows = match load_coll_rows(pool, user_id) {
        Ok(v) => v,
        Err(e) => return BuildOutcome::ServerError(e),
    };
    let coll = plan_collection(&rows, &owned);
    let lists_plan = if include_lists == IncludeLists::Yes {
        match load_lists_plan(pool, user_id, &lists) {
            Ok(v) => v,
            Err(e) => return BuildOutcome::ServerError(e),
        }
    } else {
        ListsPlan::default()
    };
    let summary = summary_of(&SummaryInput {
        csv_rows: parsed.rows as i64,
        rows: &rows,
        owned: &owned,
        coll: &coll,
        lists_plan: &lists_plan,
        rejected: &rejected,
    });
    BuildOutcome::Plan(Box::new(Plan {
        summary,
        coll,
        lists: lists_plan,
        rejected,
        cards,
    }))
}

fn now_stamp() -> String {
    // new Date().toISOString().slice(0, 16).replace('T', ' ')
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    chrono::DateTime::<chrono::Utc>::from_timestamp_millis(ms).map_or_else(
        || "1970-01-01 00:00".to_string(),
        |d| d.format("%Y-%m-%d %H:%M").to_string(),
    )
}

fn js_slice10(s: &str) -> String {
    s.chars().take(10).collect()
}

/// "Card | Set #" cell from the resolved card (Node's lookup).
fn card_label(plan: &Plan, id: &str) -> String {
    match plan.cards.get(id) {
        Some(c) => format!(
            "{} | {} {}",
            c.name.clone().unwrap_or_else(|| "null".to_string()),
            c.set_id
                .clone()
                .unwrap_or_else(|| "null".to_string())
                .to_uppercase(),
            c.number.clone().unwrap_or_else(|| "null".to_string())
        ),
        None => format!("{id} | ?"),
    }
}

fn removed_table(plan: &Plan, l: &mut Vec<String>) {
    l.push(String::new());
    l.push("## Removed".into());
    l.push(String::new());
    l.push("Row | Card | Set # | Printing | Condition | Language | Added".into());
    l.push("---|---|---|---|---|---|---".into());
    for r in &plan.coll.remove {
        l.push(format!(
            "{} | {} | {} | {} | {} | {}",
            r.id,
            card_label(plan, &r.card_id),
            js_str(r.printing.as_deref()),
            js_str(r.condition.as_deref()),
            js_str(r.language.as_deref()),
            js_slice10(r.added_at.as_deref().unwrap_or("null"))
        ));
    }
}

fn added_table(plan: &Plan, l: &mut Vec<String>) {
    l.push(String::new());
    l.push("## Added".into());
    l.push(String::new());
    l.push("Card | Set # | Printing | Condition | Language | ManaBox added".into());
    l.push("---|---|---|---|---|---".into());
    for a in &plan.coll.add {
        l.push(format!(
            "{} | {} | {} | {} | {}",
            card_label(plan, &a.card_id),
            a.printing,
            a.condition,
            a.language,
            js_slice10(a.added_at.as_deref().unwrap_or(""))
        ));
    }
}

fn lists_section(plan: &Plan, l: &mut Vec<String>) {
    l.push(String::new());
    l.push("## Lists".into());
    l.push(String::new());
    for (name, cards) in &plan.lists.create {
        let qty: i64 = cards.iter().map(|c| c.quantity).sum();
        l.push(format!("- Created **{name}** ({qty} cards)"));
    }
    for (_, name, cards) in &plan.lists.update {
        let qty: i64 = cards.iter().map(|c| c.quantity).sum();
        l.push(format!("- Updated **{name}** to {qty} cards"));
    }
}

fn rejected_section(plan: &Plan, l: &mut Vec<String>) {
    l.push(String::new());
    l.push("## Rejected".into());
    l.push(String::new());
    for r in &plan.rejected {
        let prefix = match r.line {
            Some(n) if n != 0 => format!("line {n}: "),
            _ => String::new(),
        };
        l.push(format!("- {prefix}{}: {}", r.name, r.reason));
    }
}

pub fn report(plan: &Plan, mode: ReportMode, file_name: Option<&Value>) -> String {
    let s = &plan.summary;
    let file_label = match file_name {
        Some(v) if js_truthy(Some(v)) => js_to_string(v),
        _ => "ManaBox export".to_string(),
    };
    let skipped = if s.lists_skipped.is_empty() {
        String::new()
    } else {
        format!(
            ", skipped (a Scrybox list already has the name): {}",
            s.lists_skipped.join(", ")
        )
    };
    let mut l: Vec<String> = Vec::new();
    l.push(format!(
        "# ManaBox sync {} UTC ({})",
        now_stamp(),
        if mode == ReportMode::Applied {
            "APPLIED"
        } else {
            "PREVIEW - nothing changed"
        }
    ));
    l.push(String::new());
    l.push(format!(
        "- File: {file_label} ({} rows, {} owned copies)",
        s.csv_rows, s.owned
    ));
    l.push(format!("- Collection: {} -> {} copies", s.before, s.after));
    l.push(format!(
        "- Added: **{}**, removed: **{}**, dates set from ManaBox: {}",
        s.add, s.remove, s.redate
    ));
    l.push(format!(
        "- Kept untouched: {} rows added in Scrybox itself",
        s.hand_added
    ));
    l.push(format!(
        "- Lists created: {}, updated: {}{skipped}",
        s.lists_create, s.lists_update
    ));
    l.push(format!(
        "- Rejected rows (set/number/name did not match the Scryfall ID, or unreadable): {}",
        s.rejected
    ));
    removed_table(plan, &mut l);
    added_table(plan, &mut l);
    lists_section(plan, &mut l);
    rejected_section(plan, &mut l);
    let mut out = l.join("\n");
    out.push('\n');
    out
}
