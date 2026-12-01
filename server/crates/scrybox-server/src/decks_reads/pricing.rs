//! Price helpers — utils/deckPricing.js twins.

use serde_json::{Map, Value};

use crate::collection::json_num;

use super::js::{js_math_round, js_number, js_to_string};

const PRICE_FIELDS: [&str; 4] = [
    "price_normal",
    "price_holofoil",
    "price_etched",
    "price_trend",
];

pub(super) fn cheapest_eligible_price(row: &Map<String, Value>) -> Option<f64> {
    let mut cheapest: Option<f64> = None;
    for field in PRICE_FIELDS {
        let value = js_number(row.get(field));
        if !value.is_finite() || value <= 0.0 {
            continue;
        }
        if cheapest.is_none_or(|c| value < c) {
            cheapest = Some(value);
        }
    }
    cheapest
}

/// deckPricing.currentPrintingPrice — USD gate with the same COALESCE
/// semantics as the floor query.
pub(crate) fn current_printing_price(row: &Map<String, Value>) -> Option<f64> {
    let currency = match row.get("price_currency") {
        None | Some(Value::Null) => "USD".to_string(),
        Some(v) => js_to_string(Some(v)).to_uppercase(),
    };
    if currency != "USD" {
        return None;
    }
    cheapest_eligible_price(row)
}

/// deckPricing.deckCurrentPrintValues over formatted card rows.
pub(crate) fn deck_current_print_values(rows: &[Map<String, Value>]) -> Map<String, Value> {
    let mut value = 0f64;
    let mut unpriced_copies = 0f64;
    let mut estimated_copies = 0f64;
    for row in rows {
        let quantity = {
            let q = js_number(row.get("quantity"));
            if q.is_nan() {
                0.0
            } else {
                q
            }
        };
        if quantity <= 0.0 {
            continue;
        }
        match row.get("current_price") {
            None | Some(Value::Null) => unpriced_copies += quantity,
            Some(price) => {
                let price = js_number(Some(price));
                value += quantity * price;
                if js_number(row.get("price_estimated")) != 0.0
                    && !js_number(row.get("price_estimated")).is_nan()
                    && price > 0.0
                {
                    estimated_copies += quantity;
                }
            }
        }
    }
    let mut out = Map::new();
    out.insert("current_printing_value".into(), round_cents(value));
    out.insert("current_unpriced_cards".into(), json_num(unpriced_copies));
    out.insert("current_estimated_cards".into(), json_num(estimated_copies));
    out
}

pub(crate) fn empty_deck_minimum_value() -> Map<String, Value> {
    let mut out = Map::new();
    out.insert("minimum_value".into(), Value::from(0));
    out.insert("minimum_value_currency".into(), Value::from("USD"));
    out.insert("unpriced_cards".into(), Value::from(0));
    out.insert("unpriced_card_types".into(), Value::from(0));
    out
}

/// `Math.round((v + Number.EPSILON) * 100) / 100` rendered through the
/// JSON.stringify number rules.
pub(crate) fn round_cents(v: f64) -> Value {
    let r = js_math_round((v + f64::EPSILON) * 100.0) / 100.0;
    json_num(r)
}
