//! utils/csvExporters.js / csvMappers.js / utils/priceHelpers.js twins:
//! the `EXPORT_STRATEGIES` row builders, the CSV writer, the third-party CSV
//! mapper and the export price resolver.

use serde_json::{Map, Value};

use crate::collection::truthy;
use crate::precons::{js_string, num_out};

use super::{js_number_as_f64, js_parse_float, js_parse_int_str, orf, str_or_empty};

// ---------------------------------------------------------------------------
// utils/csvExporters.js — generateExportCSV
// ---------------------------------------------------------------------------

fn reverse_condition(format: &str, condition: Option<&Value>) -> Option<&'static str> {
    let c = condition?.as_str()?;
    let table: &[(&str, &str)] = if format == "dragonshield" {
        &[
            ("Near Mint", "NM"),
            ("Lightly Played", "LP"),
            ("Moderately Played", "MP"),
            ("Heavily Played", "HP"),
            ("Damaged", "POOR"),
        ]
    } else {
        &[
            ("Near Mint", "near_mint"),
            ("Lightly Played", "lightly_played"),
            ("Moderately Played", "moderately_played"),
            ("Heavily Played", "heavily_played"),
            ("Damaged", "damaged"),
        ]
    };
    table.iter().find(|(k, _)| *k == c).map(|(_, v)| *v)
}

/// True when the row's `printing` is exactly "Holofoil" (Node's
/// `item.printing === 'Holofoil'`).
fn is_holofoil(item: &Map<String, Value>) -> bool {
    item.get("printing").and_then(Value::as_str) == Some("Holofoil")
}

/// One `EXPORT_STRATEGIES` row for the tcgplayer columns.
fn tcgplayer_row(item: &Map<String, Value>) -> Vec<(&'static str, Value)> {
    vec![
        (
            "Card Name",
            orf(item, &["name", "card_name"], Value::String(String::new())),
        ),
        (
            "Set Code",
            orf(item, &["set_code", "set_id"], Value::String(String::new())),
        ),
        (
            "Number",
            orf(
                item,
                &["collector_number", "number", "card_number"],
                Value::String(String::new()),
            ),
        ),
        ("Quantity", orf(item, &["quantity"], Value::from(1))),
        (
            "Condition",
            orf(item, &["condition"], Value::String("Near Mint".into())),
        ),
        (
            "Printing",
            Value::String(if is_holofoil(item) { "Foil" } else { "Normal" }.into()),
        ),
    ]
}

/// One `EXPORT_STRATEGIES` row for the dragonshield columns.
fn dragonshield_row(item: &Map<String, Value>) -> Vec<(&'static str, Value)> {
    vec![
        (
            "Card Name",
            orf(item, &["name", "card_name"], Value::String(String::new())),
        ),
        (
            "Set Code",
            orf(item, &["set_code", "set_id"], Value::String(String::new())),
        ),
        (
            "Card Number",
            orf(
                item,
                &["collector_number", "number", "card_number"],
                Value::String(String::new()),
            ),
        ),
        ("Quantity", orf(item, &["quantity"], Value::from(1))),
        (
            "Condition",
            Value::String(
                reverse_condition("dragonshield", item.get("condition"))
                    .unwrap_or("NM")
                    .into(),
            ),
        ),
        (
            "Printing",
            Value::String(if is_holofoil(item) { "Foil" } else { "Normal" }.into()),
        ),
    ]
}

/// One `EXPORT_STRATEGIES` row for the manabox columns.
fn manabox_row(item: &Map<String, Value>) -> Vec<(&'static str, Value)> {
    vec![
        (
            "Name",
            orf(item, &["name", "card_name"], Value::String(String::new())),
        ),
        (
            "Set code",
            orf(item, &["set_code", "set_id"], Value::String(String::new())),
        ),
        (
            "Card number",
            orf(
                item,
                &["collector_number", "number", "card_number"],
                Value::String(String::new()),
            ),
        ),
        ("Quantity", orf(item, &["quantity"], Value::from(1))),
        (
            "Condition",
            Value::String(
                reverse_condition("manabox", item.get("condition"))
                    .unwrap_or("near_mint")
                    .into(),
            ),
        ),
        (
            "Foil",
            Value::String(if is_holofoil(item) { "true" } else { "false" }.into()),
        ),
    ]
}

/// One `EXPORT_STRATEGIES` row for the default (internal) columns.
fn internal_row(item: &Map<String, Value>) -> Vec<(&'static str, Value)> {
    vec![
        (
            "Card ID",
            orf(item, &["card_id"], Value::String(String::new())),
        ),
        (
            "Name",
            orf(item, &["name", "card_name"], Value::String(String::new())),
        ),
        (
            "Set Name",
            orf(item, &["set_name"], Value::String(String::new())),
        ),
        (
            "Set ID",
            orf(item, &["set_id", "set_code"], Value::String(String::new())),
        ),
        (
            "Card Number",
            orf(
                item,
                &["collector_number", "number", "card_number"],
                Value::String(String::new()),
            ),
        ),
        (
            "Rarity",
            orf(item, &["rarity"], Value::String("Common".into())),
        ),
        ("Quantity", orf(item, &["quantity"], Value::from(1))),
        (
            "Condition",
            orf(item, &["condition"], Value::String("Near Mint".into())),
        ),
        (
            "Printing",
            orf(item, &["printing"], Value::String("Normal".into())),
        ),
        (
            "Language",
            orf(item, &["language"], Value::String("English".into())),
        ),
        (
            "Purchase Price",
            orf(item, &["purchase_price"], Value::from(0)),
        ),
        (
            "Market Price",
            orf(item, &["price_trend", "market_price"], Value::from(0)),
        ),
        (
            "Added At",
            orf(item, &["added_at"], Value::String(String::new())),
        ),
    ]
}

/// One `EXPORT_STRATEGIES` row: (headers, values) in literal key order.
fn export_strategy_row(format_key: &str, item: &Map<String, Value>) -> Vec<(&'static str, Value)> {
    match format_key {
        "tcgplayer" => tcgplayer_row(item),
        "dragonshield" => dragonshield_row(item),
        "manabox" => manabox_row(item),
        _ => internal_row(item),
    }
}

/// csvExporters.generateExportCSV, verbatim: headers joined bare, every cell
/// `"…"`-quoted with `"` doubled, rows joined with '\n', '' for no rows.
pub(crate) fn generate_export_csv(rows: &[Map<String, Value>], format_type: &str) -> String {
    let format_key = format_type.to_lowercase();
    if rows.is_empty() {
        return String::new();
    }
    let first = export_strategy_row(&format_key, &rows[0]);
    let headers: Vec<&str> = first.iter().map(|(k, _)| *k).collect();
    let mut out: Vec<String> = Vec::with_capacity(rows.len() + 1);
    out.push(headers.join(","));
    for row in rows {
        let mapped = export_strategy_row(&format_key, row);
        let cells: Vec<String> = headers
            .iter()
            .map(|h| {
                let v = mapped
                    .iter()
                    .find(|(k, _)| k == h)
                    .map(|(_, v)| v)
                    .filter(|v| !v.is_null());
                let s = match v {
                    Some(v) => js_string(v),
                    None => String::new(),
                };
                format!("\"{}\"", s.replace('"', "\"\""))
            })
            .collect();
        out.push(cells.join(","));
    }
    out.join("\n")
}

// ---------------------------------------------------------------------------
// utils/csvMappers.js — parseThirdPartyCSV (note: Node calls this TWICE per
// CSV row; the per-row cardData pass sees an already-mapped row — see the
// module header). Only `name` is load-bearing, but the whole strategy is
// ported so a future caller inherits it faithfully.
// ---------------------------------------------------------------------------

const CONDITION_MAP: &[(&str, &str)] = &[
    ("near mint", "Near Mint"),
    ("nm", "Near Mint"),
    ("near_mint", "Near Mint"),
    ("lightly played", "Lightly Played"),
    ("lp", "Lightly Played"),
    ("lightly_played", "Lightly Played"),
    ("moderately played", "Moderately Played"),
    ("mp", "Moderately Played"),
    ("heavily played", "Heavily Played"),
    ("hp", "Heavily Played"),
    ("damaged", "Damaged"),
    ("dmg", "Damaged"),
    ("poor", "Damaged"),
];

fn map_condition(row: &Map<String, Value>) -> Value {
    let raw = str_or_empty(row.get("Condition")).to_lowercase();
    let condition = CONDITION_MAP
        .iter()
        .find(|(k, _)| *k == raw.as_str())
        .map_or("Near Mint", |(_, v)| *v);
    Value::String(condition.into())
}

fn mapped_quantity(row: &Map<String, Value>, keys: &[&str]) -> Value {
    // `parseInt(row['Quantity'] || row['quantity'], 10) || 1`
    for k in keys {
        if let Some(v) = row.get(*k) {
            if truthy(v) {
                if let Some(n) = js_parse_int_str(v) {
                    return Value::from(n);
                }
                break;
            }
        }
    }
    Value::from(1)
}

/// The shared tcgplayer/dragonshield column mapping; the two strategies
/// differ only in the collector-number alias order.
fn mapped_third_party_row(row: &Map<String, Value>, number_keys: &[&str]) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".into(), orf(row, &["Card Name", "Name"], Value::Null));
    m.insert(
        "set_code".into(),
        orf(row, &["Set Code", "Set"], Value::Null),
    );
    m.insert(
        "collector_number".into(),
        orf(row, number_keys, Value::Null),
    );
    m.insert("quantity".into(), mapped_quantity(row, &["Quantity"]));
    m.insert("condition".into(), map_condition(row));
    let p = row.get("Printing").and_then(|v| v.as_str());
    m.insert(
        "printing".into(),
        Value::String(
            if p == Some("Foil") || p == Some("Holofoil") {
                "Holofoil"
            } else {
                "Normal"
            }
            .into(),
        ),
    );
    m
}

/// The manabox column mapping (Foil truth set: "true", "1", bool true).
fn mapped_manabox_row(row: &Map<String, Value>) -> Map<String, Value> {
    let mut m = Map::new();
    m.insert("name".into(), orf(row, &["Name", "Card Name"], Value::Null));
    m.insert(
        "set_code".into(),
        orf(row, &["Set code", "Set Code", "Set"], Value::Null),
    );
    m.insert(
        "collector_number".into(),
        orf(row, &["Card number", "Number"], Value::Null),
    );
    m.insert("quantity".into(), mapped_quantity(row, &["Quantity"]));
    m.insert("condition".into(), map_condition(row));
    let f = match row.get("Foil") {
        Some(Value::String(s)) => s == "true" || s == "1",
        Some(Value::Bool(true)) => true,
        _ => false,
    };
    m.insert(
        "printing".into(),
        Value::String(if f { "Holofoil" } else { "Normal" }.into()),
    );
    m
}

/// The default (internal) column mapping.
fn mapped_internal_row(row: &Map<String, Value>) -> Map<String, Value> {
    let mut m = Map::new();
    // internal. Falsy name keeps the key absent (=== undefined).
    if let Some(v) = orf(row, &["Name", "card_name", "Name"], Value::Null).into_option_none() {
        m.insert("name".into(), v);
    }
    if let Some(v) = orf(row, &["Set ID", "set_code", "Set Code"], Value::Null).into_option_none() {
        m.insert("set_code".into(), v);
    }
    if let Some(v) = orf(row, &["Set Name", "set_name"], Value::Null).into_option_none() {
        m.insert("set_name".into(), v);
    }
    if let Some(v) =
        orf(row, &["Card Number", "card_number", "number"], Value::Null).into_option_none()
    {
        m.insert("collector_number".into(), v);
    }
    if let Some(v) = orf(row, &["Card ID", "card_id"], Value::Null).into_option_none() {
        m.insert("card_id".into(), v);
    }
    m.insert(
        "quantity".into(),
        mapped_quantity(row, &["Quantity", "quantity"]),
    );
    m.insert("condition".into(), map_condition(row));
    m.insert(
        "printing".into(),
        orf(row, &["Printing"], Value::String("Normal".into())),
    );
    m.insert(
        "language".into(),
        orf(row, &["Language"], Value::String("English".into())),
    );
    // parseFloat(row['Purchase Price'] || row['purchase_price']) || 0
    let pp = orf(row, &["Purchase Price", "purchase_price"], Value::Null);
    let f = match &pp {
        Value::Null => None,
        v => js_parse_float(&js_string(v)),
    };
    m.insert(
        "purchase_price".into(),
        match f {
            Some(f) if f != 0.0 => num_out(f),
            _ => Value::from(0),
        },
    );
    m
}

fn csv_strategy(format_key: &str, row: &Map<String, Value>) -> Map<String, Value> {
    match format_key {
        "tcgplayer" => mapped_third_party_row(row, &["Number", "Card Number"]),
        "dragonshield" => mapped_third_party_row(row, &["Card Number", "Number"]),
        "manabox" => mapped_manabox_row(row),
        _ => mapped_internal_row(row),
    }
}

/// Helper so the internal strategy keeps 'undefined' (missing key) distinct
/// from null: `orf` folds falsy to Null, truthy passes through.
trait IntoOptionNone {
    fn into_option_none(self) -> Option<Value>;
}
impl IntoOptionNone for Value {
    fn into_option_none(self) -> Option<Value> {
        if self.is_null() {
            None
        } else {
            Some(self)
        }
    }
}

/// parseThirdPartyCSV(rows, formatType) — the bulk pass.
pub(crate) fn parse_third_party_csv(
    rows: &[Map<String, Value>],
    format_type: &Value,
) -> Vec<Value> {
    let fk = match format_type {
        v if truthy(v) => js_string(v).to_lowercase(),
        _ => "internal".into(),
    };
    rows.iter()
        .map(|r| Value::Object(csv_strategy(&fk, r)))
        .collect()
}

// ---------------------------------------------------------------------------
// utils/priceHelpers.js — resolveCardPrice on the EXPORT call shape
// ---------------------------------------------------------------------------

/// The printing-gated price pick: `card.printing === printing &&
/// card.<price_key> !== null && card.<price_key> > 0` — returns the RAW
/// value cloned (JS style) when it wins.
fn printing_price(card: &Map<String, Value>, printing: &str, price_key: &str) -> Option<Value> {
    if card.get("printing").and_then(Value::as_str) != Some(printing) {
        return None;
    }
    let v = card.get(price_key)?;
    if v.is_null() || !js_number_as_f64(v).is_some_and(|f| f > 0.0) {
        return None;
    }
    Some(v.clone())
}

/// utils/priceHelpers.resolveCardPrice, verbatim twin (the call site spreads
/// `{ price_trend, price_normal, price_holofoil, ...keep }`, so all three
/// price fields are present — possibly null from SQLite). ALWAYS returns a
/// value: `market_price` is never undefined in the export row.
pub(crate) fn resolve_card_price_for_export(card: &Map<String, Value>) -> Value {
    // if (card.is_proxy) return 0;
    if card.get("is_proxy").is_some_and(truthy) {
        return num_out(0.0);
    }
    // if (card.printing === 'Holofoil' && card.price_holofoil !== null && card.price_holofoil > 0)
    if let Some(h) = printing_price(card, "Holofoil", "price_holofoil") {
        return h;
    }
    // if (card.printing === 'Normal' && card.price_normal !== null && card.price_normal > 0)
    if let Some(n) = printing_price(card, "Normal", "price_normal") {
        return n;
    }
    // return card.price_trend || 0;
    match card.get("price_trend") {
        Some(v) if truthy(v) => v.clone(),
        _ => num_out(0.0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn m(pairs: &[(&str, Value)]) -> Map<String, Value> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect()
    }

    #[test]
    fn csv_internal_headers_quoting_and_market_price_fold() {
        let rows = vec![m(&[
            ("card_id", Value::String("mtg-1".into())),
            ("name", Value::String("Ab\"C".into())),
            ("set_name", Value::String("Set".into())),
            ("set_code", Value::String("10e".into())),
            ("collector_number", Value::String("1".into())),
            ("rarity", Value::String("Common".into())),
            ("quantity", Value::from(2)),
            ("condition", Value::String("Near Mint".into())),
            ("printing", Value::String("Holofoil".into())),
            ("language", Value::String("English".into())),
            ("purchase_price", Value::from(1.5)),
            // market_price absent (non-proxy resolveCardPrice → undefined):
            // the strategy folds price_trend||market_price||0 → 0.
            ("added_at", Value::String("2026-01-01 00:00:00".into())),
        ])];
        let csv = generate_export_csv(&rows, "internal");
        let lines: Vec<&str> = csv.split('\n').collect();
        assert_eq!(
            lines[0],
            "Card ID,Name,Set Name,Set ID,Card Number,Rarity,Quantity,Condition,Printing,Language,Purchase Price,Market Price,Added At"
        );
        assert_eq!(
            lines[1],
            "\"mtg-1\",\"Ab\"\"C\",\"Set\",\"10e\",\"1\",\"Common\",\"2\",\"Near Mint\",\"Holofoil\",\"English\",\"1.5\",\"0\",\"2026-01-01 00:00:00\""
        );
        assert_eq!(generate_export_csv(&[], "internal"), "");
    }

    #[test]
    fn csv_reverse_condition_maps_and_foil_flags() {
        let row = m(&[
            ("name", Value::String("N".into())),
            ("set_code", Value::String("s".into())),
            ("collector_number", Value::String("7".into())),
            ("quantity", Value::from(3)),
            ("condition", Value::String("Lightly Played".into())),
            ("printing", Value::String("Holofoil".into())),
        ]);
        assert_eq!(
            generate_export_csv(std::slice::from_ref(&row), "manabox"),
            "Name,Set code,Card number,Quantity,Condition,Foil\n\"N\",\"s\",\"7\",\"3\",\"lightly_played\",\"true\""
        );
        assert_eq!(
            generate_export_csv(std::slice::from_ref(&row), "dragonshield"),
            "Card Name,Set Code,Card Number,Quantity,Condition,Printing\n\"N\",\"s\",\"7\",\"3\",\"LP\",\"Foil\""
        );
        assert_eq!(
            generate_export_csv(std::slice::from_ref(&row), "tcgplayer"),
            "Card Name,Set Code,Number,Quantity,Condition,Printing\n\"N\",\"s\",\"7\",\"3\",\"Lightly Played\",\"Foil\""
        );
        // unknown format → internal strategy (lower-cased key)
        assert!(generate_export_csv(std::slice::from_ref(&row), "NONSENSE").starts_with("Card ID,"));
    }

    #[test]
    fn csv_strategy_maps_once() {
        // parseThirdPartyCSV runs EXACTLY ONCE at parse time — validation
        // then reads the mapped (lowercase-key) row directly.
        let raw = m(&[
            ("Card Name", Value::String("Lightning Bolt".into())),
            ("Set Code", Value::String("m10".into())),
            ("Number", Value::String("146".into())),
        ]);
        let once = csv_strategy("tcgplayer", &raw);
        assert_eq!(once["name"], Value::String("Lightning Bolt".into()));
        assert_eq!(once["set_code"], Value::String("m10".into()));
        assert_eq!(once["collector_number"], Value::String("146".into()));
        assert_eq!(once["printing"], Value::String("Normal".into()));
        let raw_i = m(&[("Name", Value::String("X".into()))]);
        let once_i = csv_strategy("internal", &raw_i);
        assert_eq!(once_i["name"], Value::String("X".into()));
        assert_eq!(once_i["quantity"], Value::from(1));
        assert_eq!(once_i["condition"], Value::String("Near Mint".into()));
        // parseInt trap: '2x' → 2, 'x' → 1 (NaN || 1)
        let q = m(&[("Quantity", Value::String("2x".into()))]);
        assert_eq!(csv_strategy("internal", &q)["quantity"], Value::from(2));
        let q = m(&[("Quantity", Value::String("x".into()))]);
        assert_eq!(csv_strategy("internal", &q)["quantity"], Value::from(1));
        // manabox Foil truth set
        let f = m(&[("Foil", Value::String("1".into()))]);
        assert_eq!(
            csv_strategy("manabox", &f)["printing"],
            Value::String("Holofoil".into())
        );
        let f = m(&[("Foil", Value::Bool(true))]);
        assert_eq!(
            csv_strategy("manabox", &f)["printing"],
            Value::String("Holofoil".into())
        );
        // CONDITION_MAP folds the reverse-mapped export conditions back.
        let c = m(&[("Condition", Value::String("lightly_played".into()))]);
        assert_eq!(
            csv_strategy("manabox", &c)["condition"],
            Value::String("Lightly Played".into())
        );
    }

    #[test]
    fn resolve_price_export_shape() {
        // verbatim priceHelpers.resolveCardPrice on the export call shape.
        // Proxy wins first: is_proxy TRUTHY → 0 (not its own price!).
        let proxy = m(&[
            ("is_proxy", Value::from(1)),
            ("price_trend", Value::from(1.25)),
            ("printing", Value::String("Normal".into())),
            ("price_normal", Value::from(9.0)),
        ]);
        assert_eq!(resolve_card_price_for_export(&proxy), Value::from(0));
        // is_proxy 2 is truthy too.
        let proxy2 = m(&[
            ("is_proxy", Value::from(2)),
            ("price_trend", Value::from(3.0)),
        ]);
        assert_eq!(resolve_card_price_for_export(&proxy2), Value::from(0));
        // Holofoil + price_holofoil > 0 → price_holofoil.
        let holo = m(&[
            ("is_proxy", Value::from(0)),
            ("printing", Value::String("Holofoil".into())),
            ("price_holofoil", Value::from(3.0)),
            ("price_trend", Value::from(1.0)),
        ]);
        assert_eq!(resolve_card_price_for_export(&holo), Value::from(3.0));
        // holofoil price null/0 → falls through to price_trend || 0.
        let holo_null = m(&[
            ("is_proxy", Value::from(0)),
            ("printing", Value::String("Holofoil".into())),
            ("price_holofoil", Value::Null),
            ("price_trend", Value::from(2.25)),
        ]);
        assert_eq!(resolve_card_price_for_export(&holo_null), Value::from(2.25));
        // Normal + price_normal > 0 → price_normal (RAW value cloned, JS
        // style; sqlite_value's INTEGER affinity makes real rows Number(2)).
        let normal = m(&[
            ("is_proxy", Value::from(0)),
            ("printing", Value::String("Normal".into())),
            ("price_normal", Value::from(2.0)),
            ("price_trend", Value::from(7.0)),
        ]);
        assert_eq!(resolve_card_price_for_export(&normal), Value::from(2.0));
        let normal_int = m(&[
            ("is_proxy", Value::from(0)),
            ("printing", Value::String("Normal".into())),
            ("price_normal", Value::from(2)),
            ("price_trend", Value::from(7.0)),
        ]);
        assert_eq!(resolve_card_price_for_export(&normal_int), Value::from(2));
        // no printing match, price_trend null → 0. market_price ALWAYS present.
        let empty_printing = m(&[
            ("is_proxy", Value::from(0)),
            ("printing", Value::String(String::new())),
            ("price_trend", Value::Null),
        ]);
        assert_eq!(
            resolve_card_price_for_export(&empty_printing),
            Value::from(0)
        );
        // string price > 0 coerces, and the RAW string is returned (JS).
        let string_price = m(&[
            ("is_proxy", Value::from(0)),
            ("printing", Value::String("Normal".into())),
            ("price_normal", Value::String("4".into())),
        ]);
        assert_eq!(
            resolve_card_price_for_export(&string_price),
            Value::String("4".into())
        );
    }
}
