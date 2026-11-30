//! CSV parsing and row validation for the `ManaBox` sync (the pure half of the
//! old `backend/src/utils/manaboxSync.js`): export rows, list entries,
//! rejection reasons, and the identity mismatch check.

use std::collections::HashMap;

use serde_json::Value;

use crate::mfx_payload::js_parse_int;

// ---------------------------------------------------------------------------
// Tables of utils/manaboxSync.js
// ---------------------------------------------------------------------------

fn printing_map() -> HashMap<&'static str, &'static str> {
    [
        ("normal", "Normal"),
        ("foil", "Holofoil"),
        ("etched", "Holofoil"),
    ]
    .into_iter()
    .collect()
}

fn condition_map() -> HashMap<&'static str, &'static str> {
    [
        ("mint", "Near Mint"),
        ("near_mint", "Near Mint"),
        ("excellent", "Lightly Played"),
        ("good", "Moderately Played"),
        ("light_played", "Lightly Played"),
        ("played", "Heavily Played"),
        ("poor", "Damaged"),
    ]
    .into_iter()
    .collect()
}

fn language_map() -> HashMap<&'static str, &'static str> {
    [
        ("en", "English"),
        ("ja", "Japanese"),
        ("de", "German"),
        ("fr", "French"),
        ("it", "Italian"),
        ("es", "Spanish"),
        ("pt", "Portuguese"),
        ("ko", "Korean"),
        ("ru", "Russian"),
        ("zhs", "Chinese Simplified"),
        ("zht", "Chinese Traditional"),
        ("ph", "Phyrexian"),
    ]
    .into_iter()
    .collect()
}

const REQUIRED: [&str; 11] = [
    "Binder Name",
    "Binder Type",
    "Name",
    "Set code",
    "Collector number",
    "Foil",
    "Quantity",
    "Scryfall ID",
    "Condition",
    "Language",
    "Added",
];

// ---------------------------------------------------------------------------
// CSV parsing — parseCsv verbatim (RFC 4180 with ManaBox quirks: a bare `"`
// anywhere outside quotes opens quoted mode, a lone \r breaks the line).
// Returns header-mapped row objects; empty text / header-only => empty vec.
// ---------------------------------------------------------------------------

pub fn parse_csv(text: &str) -> Vec<HashMap<String, String>> {
    let t = parse_csv_table(text);
    t.rows
        .iter()
        .map(|r| {
            t.cols
                .iter()
                .map(|(h, &i)| (h.clone(), r.get(i).cloned().unwrap_or_default()))
                .collect()
        })
        .collect()
}

/// Header-indexed CSV (review exec-sync M2): rows stay `Vec<String>`, the
/// header maps to its LAST column index (Object.fromEntries: last dup wins).
pub struct CsvTable {
    cols: HashMap<String, usize>,
    rows: Vec<Vec<String>>,
}

impl CsvTable {
    fn has(&self, k: &str) -> bool {
        self.cols.contains_key(k)
    }
    fn cell(&self, r: usize, k: &str) -> Option<String> {
        self.cols
            .get(k)
            .map(|&i| self.rows[r].get(i).cloned().unwrap_or_default())
    }
}

/// Single linear pass over the bytes. Every delimiter is ASCII, so fields
/// split only on char boundaries and each field is valid UTF-8.
fn parse_csv_table(text: &str) -> CsvTable {
    let b = text.strip_prefix('\u{FEFF}').unwrap_or(text).as_bytes();
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut row: Vec<String> = Vec::new();
    let mut field: Vec<u8> = Vec::new();
    let take = |f: &mut Vec<u8>| String::from_utf8(std::mem::take(f)).unwrap_or_default();
    let mut q = false;
    let mut i = 0usize;
    while i < b.len() {
        let ch = b[i];
        if q {
            if ch == b'"' {
                if i + 1 < b.len() && b[i + 1] == b'"' {
                    field.push(b'"');
                    i += 2;
                    continue;
                }
                q = false;
            } else {
                field.push(ch);
            }
        } else if ch == b'"' {
            q = true;
        } else if ch == b',' {
            row.push(take(&mut field));
        } else if ch == b'\n' || ch == b'\r' {
            if ch == b'\r' && i + 1 < b.len() && b[i + 1] == b'\n' {
                i += 1;
            }
            row.push(take(&mut field));
            if row.len() > 1 || !row[0].is_empty() {
                rows.push(std::mem::take(&mut row));
            }
            row.clear();
        } else {
            field.push(ch);
        }
        i += 1;
    }
    if !field.is_empty() || !row.is_empty() {
        row.push(take(&mut field));
        rows.push(row);
    }
    if rows.is_empty() {
        return CsvTable {
            cols: HashMap::new(),
            rows: Vec::new(),
        };
    }
    let mut cols = HashMap::new();
    for (i, h) in rows[0].iter().enumerate() {
        cols.insert(h.trim().to_string(), i);
    }
    rows.remove(0);
    CsvTable { cols, rows }
}

fn to_sql_date(iso: Option<&str>) -> Option<String> {
    let s = match iso {
        Some(v) if !v.is_empty() => v,
        _ => "",
    };
    let b = s.as_bytes();
    let digit = |i: usize| b.get(i).copied().is_some_and(|c| c.is_ascii_digit());
    let ok = b.len() >= 19
        && (0..4).all(digit)
        && b[4] == b'-'
        && (5..7).all(digit)
        && b[7] == b'-'
        && (8..10).all(digit)
        && b[10] == b'T'
        && (11..13).all(digit)
        && b[13] == b':'
        && (14..16).all(digit)
        && b[16] == b':'
        && (17..19).all(digit);
    if !ok {
        return None;
    }
    Some(format!("{} {}", &s[0..10], &s[11..19]))
}

// ---------------------------------------------------------------------------
// parseManaboxExport
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct Expectation {
    pub set: String,
    pub number: String,
    pub name: String,
}

#[derive(Clone, Debug)]
pub struct OwnedRow {
    pub key: String,
    pub card_id: String,
    pub printing: String,
    pub condition: String,
    pub language: String,
    pub dates: Vec<Option<String>>,
    pub quantity: i64,
    pub purchase_price: Option<f64>,
    pub expect: Expectation,
}

#[derive(Clone, Debug)]
pub struct ListEntry {
    pub card_id: String,
    pub quantity: i64,
    pub expect: Expectation,
}

#[derive(Clone, Debug)]
pub struct Rejected {
    pub line: Option<i64>,
    pub name: String,
    pub reason: String,
    // Parity mirror of Node's rejected-row shape; the route only reports
    // line/name/reason, quantity is kept for the (not yet ported) report.
    pub quantity: Option<i64>,
}

#[derive(Debug)]
pub struct Parsed {
    pub rows: usize,
    pub owned: Vec<OwnedRow>,
    /// Insertion-ordered list name -> insertion-ordered cardId -> entry.
    pub lists: Vec<(String, Vec<(String, ListEntry)>)>,
    pub errors: Vec<Rejected>,
}

fn js_parse_float(v: Option<&str>) -> f64 {
    // JS parseFloat over a CSV cell: leading whitespace, optional sign, then
    // the longest StrUnsignedDecimalLiteral prefix — NOT hex (parseFloat
    // stops at 'x'), NOT a bare 'inf'/'nan' word. 'Infinity' after the sign
    // is the one word it accepts.
    let Some(text) = v else { return f64::NAN };
    let text = text.trim_start();
    let bytes = text.as_bytes();
    let mut pos = 0usize;
    let neg = pos < bytes.len() && bytes[pos] == b'-';
    if pos < bytes.len() && (bytes[pos] == b'+' || bytes[pos] == b'-') {
        pos += 1;
    }
    if text[pos..].starts_with("Infinity") {
        return if neg {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        };
    }
    let int_start = pos;
    let mut end = pos;
    while end < bytes.len() && (bytes[end] as char).is_ascii_digit() {
        end += 1;
    }
    if end < bytes.len() && bytes[end] == b'.' {
        let dot = end;
        end += 1;
        let frac_start = end;
        while end < bytes.len() && (bytes[end] as char).is_ascii_digit() {
            end += 1;
        }
        if end == frac_start && end == dot + 1 && dot == int_start {
            // '.' with no digits on either side ('.', '.e5') -> NaN.
            end = dot;
        }
    }
    if end < bytes.len() && (bytes[end] | 0x20) == b'e' {
        let mut exp_pos = end + 1;
        if exp_pos < bytes.len() && (bytes[exp_pos] == b'+' || bytes[exp_pos] == b'-') {
            exp_pos += 1;
        }
        let exp_digits_start = exp_pos;
        while exp_pos < bytes.len() && (bytes[exp_pos] as char).is_ascii_digit() {
            exp_pos += 1;
        }
        if exp_pos > exp_digits_start {
            end = exp_pos;
        }
    }
    if end == int_start {
        return f64::NAN;
    }
    text[..end].parse::<f64>().unwrap_or(f64::NAN)
}

fn sid_ok(sid: &str) -> bool {
    sid.len() == 36
        && sid
            .bytes()
            .all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c) || c == b'-')
}

/// A CSV row that failed the header-mapping tables, with the offending cell.
enum MappingMiss {
    Foil(String),
    Condition(String),
    Language(String),
}

/// The Node `mapCell` triple: foil/condition/language through the fixed
/// tables; the first miss reports which table rejected which cell.
fn map_export_attrs(
    cell: &impl Fn(&str) -> Option<String>,
    printing: &HashMap<&'static str, &'static str>,
    condition: &HashMap<&'static str, &'static str>,
    language: &HashMap<&'static str, &'static str>,
) -> Result<(&'static str, &'static str, &'static str), MappingMiss> {
    let foil_hit = cell("Foil")
        .as_ref()
        .and_then(|v| printing.get(v.as_str()))
        .copied();
    let cond_hit = cell("Condition")
        .as_ref()
        .and_then(|v| condition.get(v.as_str()))
        .copied();
    let lang_hit = cell("Language")
        .as_ref()
        .and_then(|v| language.get(v.as_str()))
        .copied();
    match (foil_hit, cond_hit, lang_hit) {
        (Some(p), Some(c), Some(l)) => Ok((p, c, l)),
        (None, _, _) => Err(MappingMiss::Foil(cell("Foil").unwrap_or_default())),
        (Some(_), None, _) => Err(MappingMiss::Condition(
            cell("Condition").unwrap_or_default(),
        )),
        _ => Err(MappingMiss::Language(cell("Language").unwrap_or_default())),
    }
}

fn rejected_row(
    cell: &impl Fn(&str) -> Option<String>,
    line: i64,
    reason: &str,
    quantity: Option<i64>,
) -> Rejected {
    Rejected {
        line: Some(line),
        name: cell("Name").unwrap_or_default(),
        reason: reason.to_string(),
        quantity,
    }
}

/// The insertion-ordered list/entry accumulator (Vec order + index maps).
#[derive(Default)]
struct ListFold {
    lists: Vec<(String, Vec<(String, ListEntry)>)>,
    list_idx: HashMap<String, usize>,
    entry_idx: Vec<HashMap<String, usize>>,
}

/// The insertion-ordered key -> `OwnedRow` accumulator (Vec order + index map).
#[derive(Default)]
struct OwnedFold {
    rows: Vec<OwnedRow>,
    idx: HashMap<String, usize>,
}

/// Fold one owned CSV row into the running key -> `OwnedRow` accumulation,
/// creating the row from `template` on first sight (Node's
/// `byKey[key] ??= {...}` fold).
fn upsert_owned(fold: &mut OwnedFold, template: OwnedRow) -> &mut OwnedRow {
    let key = template.key.clone();
    let idx = if let Some(&x) = fold.idx.get(&key) {
        x
    } else {
        fold.rows.push(template);
        fold.idx.insert(key, fold.rows.len() - 1);
        fold.rows.len() - 1
    };
    &mut fold.rows[idx]
}

/// Fold one list CSV row into the insertion-ordered list/entry structure.
fn merge_list_row(
    fold: &mut ListFold,
    binder: Option<String>,
    card_id: String,
    qty: i64,
    expect: Expectation,
) {
    let name = match binder {
        Some(v) if !v.is_empty() => v,
        _ => "ManaBox list".to_string(),
    };
    let li = if let Some(&x) = fold.list_idx.get(&name) {
        x
    } else {
        fold.lists.push((name.clone(), Vec::new()));
        fold.entry_idx.push(HashMap::new());
        fold.list_idx.insert(name, fold.lists.len() - 1);
        fold.lists.len() - 1
    };
    let entries = &mut fold.lists[li].1;
    if let Some(&ei) = fold.entry_idx[li].get(&card_id) {
        entries[ei].1.quantity += qty;
    } else {
        fold.entry_idx[li].insert(card_id.clone(), entries.len());
        entries.push((
            card_id.clone(),
            ListEntry {
                card_id,
                quantity: qty,
                expect,
            },
        ));
    }
}

/// Map foil/condition/language, pushing the Node-shaped rejection on the
/// first miss; None means the caller should continue with the next row.
fn mapped_attrs_or_reject(
    cell: &impl Fn(&str) -> Option<String>,
    line: i64,
    qty: i64,
    errors: &mut Vec<Rejected>,
    maps: &AttrMaps<'_>,
) -> Option<(&'static str, &'static str, &'static str)> {
    match map_export_attrs(cell, maps.printing, maps.condition, maps.language) {
        Ok(triple) => Some(triple),
        Err(miss) => {
            let (which, val) = match miss {
                MappingMiss::Foil(v) => ("foil", v),
                MappingMiss::Condition(v) => ("condition", v),
                MappingMiss::Language(v) => ("language", v),
            };
            errors.push(rejected_row(
                cell,
                line,
                &format!("unknown {which} \"{val}\""),
                Some(qty),
            ));
            None
        }
    }
}

/// The fixed foil/condition/language tables for one parse.
struct AttrMaps<'a> {
    printing: &'a HashMap<&'static str, &'static str>,
    condition: &'a HashMap<&'static str, &'static str>,
    language: &'a HashMap<&'static str, &'static str>,
}

/// The parsed, guard-passed identity fields of one CSV row.
struct RowHead {
    line: i64,
    qty: i64,
    card_id: String,
    expect: Expectation,
}

/// Fold one guard-passed, non-list CSV row into the owned accumulator
/// (Node's `byKey[key] ??= {...}` fold: dates per copy, first positive price
/// wins).
fn fold_owned_row(
    fold: &mut OwnedFold,
    errors: &mut Vec<Rejected>,
    maps: &AttrMaps<'_>,
    head: &RowHead,
    cell: &impl Fn(&str) -> Option<String>,
) {
    let Some((printing_val, condition_val, language_val)) =
        mapped_attrs_or_reject(cell, head.line, head.qty, errors, maps)
    else {
        return;
    };
    let key = format!(
        "{}|{printing_val}|{condition_val}|{language_val}",
        head.card_id
    );
    let added = to_sql_date(cell("Added").as_deref());
    let price = js_parse_float(cell("Purchase price").as_deref());
    let row = upsert_owned(
        fold,
        OwnedRow {
            key,
            card_id: head.card_id.clone(),
            printing: printing_val.to_string(),
            condition: condition_val.to_string(),
            language: language_val.to_string(),
            dates: Vec::new(),
            quantity: 0,
            purchase_price: None,
            expect: head.expect.clone(),
        },
    );
    row.quantity += head.qty;
    for _ in 0..head.qty {
        row.dates.push(added.clone());
    }
    if price > 0.0 && row.purchase_price.is_none() {
        row.purchase_price = Some(price);
    }
}

/// sort by String(a || '') — ASCII dates, code-point order == localeCompare.
fn sort_owned_dates(rows: &mut [OwnedRow]) {
    for row in rows {
        row.dates.sort_by(|a, b| {
            let ka = a.clone().unwrap_or_default();
            let kb = b.clone().unwrap_or_default();
            ka.cmp(&kb)
        });
    }
}

pub fn parse_manabox_export(text: &str) -> Result<Parsed, String> {
    let table = parse_csv_table(text);
    if table.rows.is_empty() {
        return Err("The file is empty.".to_string());
    }
    let missing: Vec<&str> = REQUIRED.iter().copied().filter(|h| !table.has(h)).collect();
    if !missing.is_empty() {
        return Err(format!(
            "This is not a ManaBox collection export (missing {}).",
            missing.join(", ")
        ));
    }
    let printing = printing_map();
    let condition = condition_map();
    let language = language_map();
    let maps = AttrMaps {
        printing: &printing,
        condition: &condition,
        language: &language,
    };
    let mut fold = OwnedFold::default();
    let mut list_fold = ListFold::default();
    let mut errors: Vec<Rejected> = Vec::new();
    for row_idx in 0..table.rows.len() {
        let line = row_idx as i64 + 2;
        let cell = |k: &str| table.cell(row_idx, k);
        let sid = cell("Scryfall ID")
            .unwrap_or_default()
            .trim()
            .to_lowercase();
        let qty = js_parse_int(Some(&Value::String(cell("Quantity").unwrap_or_default())));
        if !sid_ok(&sid) {
            errors.push(rejected_row(&cell, line, "missing Scryfall ID", qty));
            continue;
        }
        if qty.unwrap_or(i64::MIN) <= 0 {
            errors.push(rejected_row(&cell, line, "bad quantity", qty));
            continue;
        }
        // errors-maint L1: bind through the same guard instead of unwrapping
        // a checked Option (identical control flow, no panic edge).
        let Some(qty) = qty.filter(|q| *q > 0) else {
            continue;
        };
        let expect = Expectation {
            set: cell("Set code").unwrap_or_default().to_lowercase(),
            number: cell("Collector number").unwrap_or_default(),
            name: cell("Name").unwrap_or_default(),
        };
        let card_id = format!("mtg-{sid}");
        if cell("Binder Type").as_deref() == Some("list") {
            merge_list_row(&mut list_fold, cell("Binder Name"), card_id, qty, expect);
            continue;
        }
        let head = RowHead {
            line,
            qty,
            card_id,
            expect,
        };
        fold_owned_row(&mut fold, &mut errors, &maps, &head, &cell);
    }
    sort_owned_dates(&mut fold.rows);
    Ok(Parsed {
        rows: table.rows.len(),
        owned: fold.rows,
        lists: list_fold.lists,
        errors,
    })
}

// ---------------------------------------------------------------------------
// identityMismatch
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct CardRow {
    pub id: String,
    pub name: Option<String>,
    pub printed_name: Option<String>,
    pub set_id: Option<String>,
    pub number: Option<String>,
}

fn face(s: Option<&str>) -> String {
    let v = s.unwrap_or("");
    v.split(" // ").next().unwrap_or("").trim().to_lowercase()
}

pub fn identity_mismatch(expect: &Expectation, card: Option<&CardRow>) -> Option<String> {
    // `if (!card) return 'Scryfall has no card with this ID'` — a missing
    // card is a REJECT, not a pass.
    let Some(card) = card else {
        return Some("Scryfall has no card with this ID".to_string());
    };
    // String(card.set_id || '') — a non-empty string is kept, then mtg- stripped.
    let set = match &card.set_id {
        Some(v) if !v.is_empty() => {
            let t = v.strip_prefix("mtg-").unwrap_or(v);
            t.to_lowercase()
        }
        _ => String::new(),
    };
    if !expect.set.is_empty() && set != expect.set {
        return Some(format!(
            "set {} vs {}",
            expect.set.to_uppercase(),
            set.to_uppercase()
        ));
    }
    if !expect.number.is_empty() {
        let cn = card.number.clone().unwrap_or_else(|| "null".to_string());
        if cn != expect.number {
            return Some(format!("collector number {} vs {}", expect.number, cn));
        }
    }
    if !expect.name.is_empty()
        && face(card.name.as_deref()) != face(Some(expect.name.as_str()))
        && face(card.printed_name.as_deref()) != face(Some(expect.name.as_str()))
    {
        return Some(format!(
            "name \"{}\" vs \"{}\"",
            expect.name,
            card.name.clone().unwrap_or_else(|| "null".to_string())
        ));
    }
    None
}
