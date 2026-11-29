use std::collections::{HashMap, HashSet};

use rusqlite::types::Value as SqlValue;
use rusqlite::Connection;
use serde_json::{Map, Value};

use crate::card_cache::cache_normalized_cards;
use crate::card_norm::{normalize_card, scryfall_uuid};
use crate::db;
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
    pub condition: String,
    pub printing: String,
    pub language: String,
    pub added_at: Option<String>,
    pub source: Option<String>,
    pub purchase_price: Option<f64>,
}

/// `${v}` — null/undefined print as the string "null" (Node template rules).
fn js_str(o: Option<&str>) -> String {
    o.map_or_else(|| "null".to_string(), str::to_owned)
}

fn key_of_row(c: &CollRow) -> String {
    format!("{}|{}|{}|{}", c.card_id, js_str(c.printing.as_deref()), js_str(c.condition.as_deref()), js_str(c.language.as_deref()))
}

#[derive(Clone, Debug, Default)]
pub struct AddRow {
    pub card_id: String,
    pub quantity: i64,
    pub condition: String,
    pub printing: String,
    pub language: String,
    pub dates: Vec<Option<String>>,
    pub added_at: Option<String>,
    pub purchase_price: Option<f64>,
}

#[derive(Debug, Default)]
pub struct CollPlan {
    pub add: Vec<AddRow>,
    pub remove: Vec<CollRow>,
    pub redate: Vec<(i64, String)>,
}

/// key -> (manabox row indexes, hand quantity, total quantity), first-seen
/// order in the Vec, lookup in the map.
fn group_rows_by_key(rows: &[CollRow]) -> (Vec<(String, Vec<usize>, i64, i64)>, HashMap<String, usize>) {
    let mut by_key: Vec<(String, Vec<usize>, i64, i64)> = Vec::new(); // key, manabox idxs, hand, total
    let mut by_idx: HashMap<String, usize> = HashMap::new();
    for (i, c) in rows.iter().enumerate() {
        let k = key_of_row(c);
        let gi = if let Some(&x) = by_idx.get(&k) {
            x
        } else {
            by_key.push((k.clone(), Vec::new(), 0, 0));
            by_idx.insert(k.clone(), by_key.len() - 1);
            by_key.len() - 1
        };
        let g = &mut by_key[gi];
        g.3 += c.quantity;
        if c.source.as_deref() == Some("manabox") {
            g.1.push(i);
        } else {
            g.2 += c.quantity;
        }
    }
    (by_key, by_idx)
}

/// Keep the first `owned_qty` quantity of the key's manabox rows (ascending
/// id), re-dating kept rows whose added_at drifted; everything past the
/// owned quantity is removed. Returns the removed quantity.
fn fold_kept(
    plan: &mut CollPlan,
    rows: &[CollRow],
    manabox: &[usize],
    dates: &mut Vec<Option<String>>,
    owned_qty: i64,
) -> i64 {
    let mut sorted = manabox.to_vec();
    sorted.sort_by_key(|&i| rows[i].id); // (a,b) => a.id - b.id, stable
    let mut keep = owned_qty;
    let mut removed_qty_this_key: i64 = 0;
    for &i in &sorted {
        let c = &rows[i];
        if keep >= c.quantity {
            keep -= c.quantity;
            let take = (c.quantity as usize).min(dates.len());
            let d = dates.first().cloned().flatten();
            dates.drain(..take);
            if let Some(d) = d.filter(|d| Some(&*d) != c.added_at.as_ref()) {
                plan.redate.push((c.id, d));
            }
        } else {
            removed_qty_this_key += c.quantity;
            plan.remove.push(c.clone());
        }
    }
    removed_qty_this_key
}

/// Add the missing quantity of an owned key as individual rows, popping one
/// 'Added' date per copy (Node: splice(0,1)[0] || null).
fn push_adds(
    plan: &mut CollPlan,
    o: &OwnedRow,
    dates: &mut Vec<Option<String>>,
    kept: i64,
) {
    let mut a_qty = o.quantity - kept;
    if a_qty < 0 {
        a_qty = 0;
    }
    for _ in 0..a_qty {
        let d = dates.first().cloned().flatten();
        dates.drain(..1);
        plan.add.push(AddRow {
            card_id: o.card_id.clone(),
            quantity: 1,
            condition: o.condition.clone(),
            printing: o.printing.clone(),
            language: o.language.clone(),
            dates: Vec::new(),
            added_at: d,
            purchase_price: o.purchase_price,
        });
    }
}

pub fn plan_collection(rows: &[CollRow], owned: &[OwnedRow]) -> CollPlan {
    let mut want: HashMap<String, usize> = HashMap::new();
    for (i, o) in owned.iter().enumerate() {
        want.insert(o.key.clone(), i);
    }
    let (by_key, by_idx) = group_rows_by_key(rows);
    let mut keys: Vec<String> = by_key.iter().map(|(k, ..)| k.clone()).collect();
    let key_set: HashSet<String> = keys.iter().cloned().collect();
    for o in owned {
        if !key_set.contains(&o.key) {
            keys.push(o.key.clone());
        }
    }
    let mut plan = CollPlan::default();
    for k in keys {
        let gi = by_idx.get(&k).copied().unwrap_or(0);
        let manabox: Vec<usize> = if gi < by_key.len() && by_key[gi].0 == k {
            by_key[gi].1.clone()
        } else {
            Vec::new()
        };
        let total: i64 = if gi < by_key.len() && by_key[gi].0 == k { by_key[gi].3 } else { 0 };
        let o_idx = want.get(&k).copied();
        let owned_qty = o_idx.map_or(0, |x| owned[x].quantity);
        let mut dates: Vec<Option<String>> = o_idx.map_or_else(Vec::new, |x| owned[x].dates.clone());
        let removed_qty_this_key = fold_kept(&mut plan, rows, &manabox, &mut dates, owned_qty);
        let kept = total - removed_qty_this_key;
        if let Some(oi) = o_idx {
            push_adds(&mut plan, &owned[oi], &mut dates, kept);
        }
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
    pub remove: Vec<i64>,
    pub conflicts: Vec<String>,
}

pub fn plan_lists(existing: &[ExistingList], csv_lists: &[(String, Vec<(String, ListEntry)>)]) -> ListsPlan {
    let mut plan = ListsPlan::default();
    for (name, entries) in csv_lists {
        let ex = existing.iter().find(|l| &l.name == name);
        let cards: Vec<ListEntry> = entries.iter().map(|(_, e)| e.clone()).collect();
        match ex {
            Some(l) => {
                plan.update.push((l.id, name.clone(), cards));
                if l.source.as_deref() != Some("manabox") {
                    plan.conflicts.push(name.clone());
                }
            }
            None => plan.create.push((name.clone(), cards)),
        }
    }
    let wanted: HashSet<&str> = csv_lists.iter().map(|(n, _)| n.as_str()).collect();
    for l in existing.iter().filter(|l| l.source.as_deref() == Some("manabox")) {
        if !wanted.contains(l.name.as_str()) {
            plan.remove.push(l.id);
        }
    }
    plan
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
    m.get(k).and_then(Value::as_str).map(str::to_owned)
}

/// One cache chunk: normalized cards already in `cards` go straight into `out`.
fn read_cached_cards(
    conn: &Connection,
    chunk: &[String],
    out: &mut HashMap<String, CardRow>,
) -> Result<(), String> {
    let params: Vec<SqlValue> = chunk.iter().map(|s| SqlValue::Text(s.clone())).collect();
    let placeholders = vec!["?"; chunk.len()].join(",");
    let sql = format!(
        "SELECT id, set, name, printed_name, collector_number FROM cards WHERE id IN ({placeholders})"
    );
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(q(&params), |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (id, set, name, printed_name, number) = row.map_err(|e| e.to_string())?;
        out.insert(
            id.clone(),
            CardRow { set_code: set.to_lowercase(), name, printed_name, number },
        );
    }
    Ok(())
}

/// Bulk-fetch one chunk from Scryfall exactly as Node does: collectorNumber
/// forced to string, blocking bridge onto the caller's runtime (the paced
/// shared queue inside Scry serializes across all lanes).
async fn fetch_fresh(st: &AppState, chunk: &[String]) -> Result<Vec<Map<String, Value>>, String> {
    let scry = st.scry.clone();
    let ids = chunk.to_vec();
    let data = tokio::task::spawn_blocking(move || {
        let rt = tokio::runtime::Handle::current();
        rt.block_on(async move {
            scry
                .by_ids(&ids, &ScryOpts { collector_number_as_string: true, ..Default::default() })
                .await
        })
    })
    .await
    .map_err(|_| "scryfall bulk failed".to_string())?;
    data.map_err(|_| "scryfall bulk failed".to_string())
}

/// Index freshly fetched raw cards through the SAME normalizeCard pipeline
/// as Node (normalizeCard mutates collectorNumber + sets printed_name).
fn index_fresh(fresh: &[Map<String, Value>], out: &mut HashMap<String, CardRow>) {
    for normalized in fresh
        .iter()
        .filter_map(|raw| normalize_card(raw, None).as_object().cloned())
    {
        let Some(id) = scryfall_uuid(&normalized).filter(|u| !u.is_empty()) else {
            continue;
        };
        out.insert(
            id.clone(),
            CardRow {
                set_code: text_of(&normalized, "set").unwrap_or_default().to_lowercase(),
                name: text_of(&normalized, "name").unwrap_or_default(),
                printed_name: text_of(&normalized, "printed_name"),
                number: text_of(&normalized, "collector_number"),
            },
        );
    }
}

pub async fn cards_by_id(st: &AppState, ids: &[String]) -> Result<HashMap<String, CardRow>, String> {
    let mut list: Vec<String> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for id in ids {
        if seen.insert(id.as_str()) {
            list.push(id.clone());
        }
    }
    let mut out: HashMap<String, CardRow> = HashMap::new();
    let pool = st.db.as_ref().ok_or("no db")?;
    for chunk in list.chunks(CACHE_CHUNK) {
        let conn = pool.get().map_err(|e| e.to_string())?;
        read_cached_cards(&conn, chunk, &mut out)?;
    }
    let missing: Vec<String> = list.iter().filter(|id| !out.contains_key(*id)).cloned().collect();
    if missing.is_empty() {
        return Ok(out);
    }
    let mut fresh: Vec<Map<String, Value>> = Vec::new();
    for chunk in missing.chunks(COLLECTION_BATCH) {
        fresh.extend(fetch_fresh(st, chunk).await?);
    }
    if !fresh.is_empty() {
        let conn = pool.get().map_err(|e| e.to_string())?;
        cache_normalized_cards(&conn, &fresh).map_err(|e| e.to_string())?;
        index_fresh(&fresh, &mut out);
    }
    Ok(out)
}

// ---------------------------------------------------------------------------
// buildPlan + summary + report
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct Summary {
    pub before: i64,
    pub after: i64,
    pub add: usize,
    pub removed: usize,
    pub lists_created: usize,
    pub lists_updated: usize,
    pub lists_removed: usize,
    pub lists_skipped: Vec<(String, i64, Option<String>)>,
    pub rejected_count: usize,
    pub redate_count: usize,
}

impl Summary {
    pub fn value(&self) -> Value {
        let mut m = Map::new();
        m.insert("before".into(), Value::from(self.before));
        m.insert("after".into(), Value::from(self.after));
        m.insert("added".into(), Value::from(self.add as i64));
        m.insert("removed".into(), Value::from(self.removed as i64));
        m.insert("listsCreated".into(), Value::from(self.lists_created as i64));
        m.insert("listsUpdated".into(), Value::from(self.lists_updated as i64));
        m.insert("listsRemoved".into(), Value::from(self.lists_removed as i64));
        m.insert(
            "listsSkipped".into(),
            Value::Array(self.lists_skipped.iter().map(|(_, c, _)| Value::from(*c)).collect()),
        );
        m.insert("rejected".into(), Value::from(self.rejected_count as i64));
        Value::Object(m)
    }
}

#[derive(Debug)]
pub struct Plan {
    pub coll: CollPlan,
    pub lists: ListsPlan,
    pub rejected: Vec<Rejected>,
    pub names: HashMap<String, (String, String)>,
    pub before: i64,
    pub after: i64,
    pub summary: Summary,
}

#[derive(Debug)]
pub enum BuildOutcome {
    BadRequest(String),
    ServerError(String),
    Plan(Box<Plan>),
}

/// buildPlan's `includeLists` gate (SB011: enum over bool).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IncludeLists {
    Yes,
    No,
}

/// report()'s preview header switch (SB011: enum over bool).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReportMode {
    Applied,
    Preview,
}

/// The user's collection rows, in table order (Node's SELECT).
fn load_coll_rows(pool: &db::DbPool, user_id: i64) -> Result<Vec<CollRow>, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, card_id, quantity, condition, printing, language, added_at, source, purchase_price FROM collection WHERE user_id = ?")
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map(q(&[SqlValue::Integer(user_id)]), |r| {
            Ok(CollRow {
                id: r.get::<_, i64>(0)?,
                card_id: r.get::<_, String>(1)?,
                quantity: r.get::<_, i64>(2)?,
                condition: r.get::<_, String>(3)?,
                printing: r.get::<_, String>(4)?,
                language: r.get::<_, String>(5)?,
                added_at: r.get::<_, Option<String>>(6)?,
                source: r.get::<_, Option<String>>(7)?,
                purchase_price: r.get::<_, Option<f64>>(8)?,
            })
        })
        .map_err(|e| e.to_string())?;
    rows.collect::<Result<Vec<CollRow>, _>>().map_err(|e| e.to_string())
}

/// Existing manabox lists (with their cards) + ALL of the user's lists
/// (name, id, source) for the created-list name-collision check.
fn load_list_state(
    pool: &db::DbPool,
    user_id: i64,
) -> Result<(Vec<ExistingList>, Vec<(i64, String, Option<String>)>), String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let mut stmt = conn
        .prepare("SELECT id, name, source FROM card_lists WHERE user_id = ? AND source = 'manabox'")
        .map_err(|e| e.to_string())?;
    let triples = stmt
        .query_map(q(&[SqlValue::Integer(user_id)]), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    let mut existing: Vec<ExistingList> = Vec::new();
    for (id, name, source) in triples {
        let mut cs = conn
            .prepare("SELECT card_id, quantity FROM list_cards WHERE list_id = ?")
            .map_err(|e| e.to_string())?;
        let cards = cs
            .query_map(q(&[SqlValue::Integer(id)]), |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        existing.push(ExistingList { id, name, source, cards });
    }
    let mut stmt = conn
        .prepare("SELECT id, name, source FROM card_lists WHERE user_id = ?")
        .map_err(|e| e.to_string())?;
    let card_lists = stmt
        .query_map(q(&[SqlValue::Integer(user_id)]), |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })
        .map_err(|e| e.to_string())?
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| e.to_string())?;
    Ok((existing, card_lists))
}

/// Keep only owned rows whose identity agrees with the resolved card,
/// rejecting the rest exactly like Node (`unknown card id` / mismatch).
fn verify_owned(
    rows: &[OwnedRow],
    cards: &HashMap<String, CardRow>,
    rejected: &mut Vec<Rejected>,
) -> Vec<OwnedRow> {
    rows.iter()
        .filter_map(|o| match cards.get(&o.card_id) {
            Some(card) => match identity_mismatch(&o.expect, Some(card)) {
                None => Some(o.clone()),
                Some(why) => {
                    rejected.push(Rejected {
                        line: None,
                        name: o.expect.name.clone(),
                        reason: why,
                        quantity: Some(o.quantity),
                    });
                    None
                }
            },
            None => {
                rejected.push(Rejected {
                    line: None,
                    name: o.expect.name.clone(),
                    reason: "unknown card id".into(),
                    quantity: Some(o.quantity),
                });
                None
            }
        })
        .collect()
}

/// Drop list entries whose identity does not agree with the resolved card.
fn verify_list_entries(
    lists: &[(String, Vec<(String, ListEntry)>)],
    cards: &HashMap<String, CardRow>,
    rejected: &mut Vec<Rejected>,
) -> Vec<(String, Vec<(String, ListEntry)>)> {
    let mut verified: Vec<(String, Vec<(String, ListEntry)>)> = Vec::new();
    for (name, entries) in lists {
        let mut kept: Vec<(String, ListEntry)> = Vec::new();
        for (cid, e) in entries {
            match cards.get(cid) {
                Some(card) => match identity_mismatch(&e.expect, Some(card)) {
                    None => kept.push((cid.clone(), e.clone())),
                    Some(why) => rejected.push(Rejected {
                        line: None,
                        name: e.expect.name.clone(),
                        reason: why,
                        quantity: Some(e.quantity),
                    }),
                },
                None => rejected.push(Rejected {
                    line: None,
                    name: e.expect.name.clone(),
                    reason: "unknown card id".into(),
                    quantity: Some(e.quantity),
                }),
            }
        }
        if !kept.is_empty() {
            verified.push((name.clone(), kept));
        }
    }
    verified
}

/// Mirror of Node's summary fields (the 200-body key order + listsSkipped).
fn summary_of(
    coll: &CollPlan,
    lists: &ListsPlan,
    rejected: &[Rejected],
    before: i64,
    after: i64,
) -> Summary {
    Summary {
        before,
        after,
        add: coll.add.len(),
        removed: coll.remove.len(),
        lists_created: lists.create.len(),
        lists_updated: lists.update.len(),
        lists_removed: lists.remove.len(),
        lists_skipped: lists.create.clone(),
        rejected_count: rejected.len(),
        redate_count: coll.redate.len(),
    }
}

pub async fn build_plan(
    st: &AppState,
    user_id: i64,
    csv: Value,
    include_lists: IncludeLists,
) -> BuildOutcome {
    let csv_text = js_to_string(&csv);
    let parsed = match parse_manabox_export(&csv_text) {
        Ok(p) => p,
        Err(e) => return BuildOutcome::BadRequest(e),
    };
    let Some(pool) = st.db.as_ref() else {
        return BuildOutcome::ServerError("no db".into());
    };
    let coll_rows = match load_coll_rows(pool, user_id) {
        Ok(v) => v,
        Err(e) => return BuildOutcome::ServerError(e),
    };
    let owned_ids: Vec<String> = parsed.owned.iter().map(|o| o.card_id.clone()).collect();
    let mut list_ids: Vec<String> = Vec::new();
    for (_, entries) in &parsed.lists {
        for (cid, _) in entries {
            list_ids.push(cid.clone());
        }
    }
    let mut all_ids = owned_ids.clone();
    all_ids.extend(list_ids.iter().cloned());
    let cards = match cards_by_id(st, &all_ids).await {
        Ok(c) => c,
        Err(e) => return BuildOutcome::ServerError(e),
    };
    let mut rejected: Vec<Rejected> = parsed.errors.clone();
    let owned = verify_owned(&parsed.owned, &cards, &mut rejected);
    let mut lists: ListsPlan = ListsPlan::default();
    if include_lists == IncludeLists::Yes {
        let (existing, card_lists) = match load_list_state(pool, user_id) {
            Ok(v) => v,
            Err(e) => return BuildOutcome::ServerError(e),
        };
        let verified = verify_list_entries(&parsed.lists, &cards, &mut rejected);
        lists = plan_lists(&existing, &verified);
        let create_names: Vec<String> = lists.create.iter().map(|(n, _)| n.clone()).collect();
        for name in create_names {
            if let Some((_, c, s)) = card_lists.iter().find(|(n, _, _)| n == &name) {
                lists.remove.push(*c);
                if s.as_deref() != Some("manabox") {
                    lists.conflicts.push(name.clone());
                }
            }
        }
    }
    let coll = plan_collection(&coll_rows, &owned);
    let before = coll_rows.iter().map(|c| c.quantity).sum();
    let after = before + coll.add.len() as i64 - coll.remove.len() as i64;
    let mut names: HashMap<String, (String, String)> = HashMap::new();
    for id in owned_ids.iter().chain(list_ids.iter()) {
        if let Some(cr) = cards.get(id) {
            names.insert(id.clone(), (cr.name.clone(), cr.set_code.to_uppercase()));
        }
    }
    BuildOutcome::Plan(Box::new(Plan {
        coll,
        lists,
        rejected,
        names,
        before,
        after,
        summary: summary_of(&coll, &lists, &rejected, before, after),
    }))
}

fn now_stamp() -> String {
    use chrono::{Local, TimeZone};
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    Local
        .timestamp_millis_opt(ms)
        .single()
        .map_or_else(|| "1970-01-01 00:00:00".to_string(), |d| {
            d.format("%Y-%m-%d %H:%M:%S").to_string()
        })
}

/// JS s.slice(0,10) on a "YYYY-MM-DD HH:MM:SS" stamp.
fn js_slice10(s: &str) -> String {
    s.chars().take(10).collect()
}

/// "Name (SET)" fallback to the raw id, Node's lookup.
fn card_label(plan: &Plan, id: &str) -> String {
    plan.names
        .get(id)
        .map_or_else(|| js_str(Some(id)), |(n, s)| format!("{n} ({s})"))
}

/// basename() with win-paths, then `${x}` — Node's fileName header.
fn file_label(file_name: Option<&Value>) -> String {
    let raw = file_name.and_then(Value::as_str).unwrap_or("export");
    let base = raw.replace("\\", "/");
    js_str(base.split('/').next_back())
}

fn removed_lines(plan: &Plan, l: &mut Vec<String>) {
    if plan.coll.remove.is_empty() {
        return;
    }
    l.push(format!("\n## Removed ({}):", plan.coll.remove.len()));
    for r in &plan.coll.remove {
        l.push(format!(
            "- {} · {} · {} · added {}",
            card_label(plan, &r.card_id),
            js_str(r.printing.as_deref()),
            js_str(r.condition.as_deref()),
            js_slice10(r.added_at.as_deref().unwrap_or(""))
        ));
    }
}

fn added_lines(plan: &Plan, l: &mut Vec<String>) {
    if plan.coll.add.is_empty() {
        return;
    }
    l.push(format!("\n## Added ({}):", plan.coll.add.len()));
    for a in &plan.coll.add {
        l.push(format!(
            "- {} · {} · {} · {} · {} · added {}",
            card_label(plan, &a.card_id),
            js_str(a.printing.as_deref()),
            js_str(a.condition.as_deref()),
            js_str(a.language.as_deref()),
            a.purchase_price.map_or_else(|| "-".to_string(), |p| format!("{p:.2}")),
            js_slice10(a.added_at.as_deref().unwrap_or(""))
        ));
    }
}

fn lists_lines(plan: &Plan, l: &mut Vec<String>) {
    if !plan.lists.create.is_empty() {
        l.push(format!("\n## Lists created ({}):", plan.lists.create.len()));
        for (name, cards) in &plan.lists.create {
            let first = cards.first().map(|e| card_label(plan, &e.card_id)).unwrap_or_else(|| "-".to_string());
            l.push(format!("- {name} ({} cards) · {}", cards.len(), first));
        }
    }
    if !plan.lists.update.is_empty() {
        l.push(format!("\n## Lists updated ({}):", plan.lists.update.len()));
        for (id, _n, cards) in &plan.lists.update {
            let first = cards.first().map(|e| card_label(plan, &e.card_id)).unwrap_or_else(|| "-".to_string());
            l.push(format!("- #{id} ({} cards) · {}", cards.len(), first));
        }
    }
    if !plan.lists.remove.is_empty() {
        l.push(format!("\n## Lists removed ({}): {}", plan.lists.remove.len(), plan.lists.remove.iter().map(|i| i.to_string()).collect::<Vec<_>>().join(",")));
    }
    if !plan.lists.conflicts.is_empty() {
        l.push(format!("\n## Conflicts ({}):", plan.lists.conflicts.len()));
        for n in &plan.lists.conflicts {
            l.push(format!("- {n}"));
        }
    }
}

fn rejected_lines(plan: &Plan, l: &mut Vec<String>) {
    if plan.rejected.is_empty() {
        return;
    }
    l.push(format!("\n## Rejected ({}):", plan.rejected.len()));
    for r in &plan.rejected {
        let prefix = match r.line {
            Some(n) if n != 0 => format!("L{n} · "),
            _ => String::new(),
        };
        l.push(format!("- {prefix}{}: {}", r.name, r.reason));
    }
}

pub fn report(plan: &Plan, mode: ReportMode, file_name: Option<&Value>) -> String {
    let mut l: Vec<String> = Vec::new();
    l.push(format!("# ManaBox sync — {}", file_label(file_name)));
    if mode == ReportMode::Preview {
        l.push("*(preview — nothing written)*".into());
    }
    let s = &plan.summary;
    l.push(format!("\n## Summary"));
    l.push(format!("- Collection before: {} → after: {}", s.before, s.after));
    l.push(format!("- Added: {}  removed: {}", s.add, s.removed));
    l.push(format!(
        "- Lists: {} created, {} updated, {} removed{} skipped",
        s.lists_created,
        s.lists_updated,
        s.lists_removed,
        if s.lists_skipped.is_empty() {
            String::new()
        } else {
            format!(", {} skipped (name conflict)", s.lists_skipped.len())
        }
    ));
    if plan.redate_count > 0 {
        l.push(format!("- Re-dated {} ManaBox rows to match the ManaBox \"Added\" field.", plan.redate_count));
    }
    removed_lines(plan, &mut l);
    added_lines(plan, &mut l);
    lists_lines(plan, &mut l);
    rejected_lines(plan, &mut l);
    let mut out = l.join("\n");
    out.push('\n');
    out
}
