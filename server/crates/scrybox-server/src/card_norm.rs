//! Port of `normalizeCard` + `oracleFields` + `scryfallUuid` from
//! `backend/src/scryfallApi.js` (and `utils/oracleId.js`). Maps a raw
//! Scryfall card object onto the `card_cache` shape the whole app speaks.

use serde_json::{Map, Value};

use crate::search::to_name;

const COLOR_NAMES: [(&str, &str); 5] = [
    ("W", "White"),
    ("U", "Blue"),
    ("B", "Black"),
    ("R", "Red"),
    ("G", "Green"),
];

fn color_name(c: &str) -> String {
    COLOR_NAMES
        .iter()
        .find(|(k, _)| *k == c)
        .map_or_else(|| c.to_string(), |(_, v)| v.to_string())
}

/// `oracleIdForCard` (utils/oracleId.js): top-level `oracle_id`, else the
/// shared face identity only when every populated face agrees.
#[expect(
    clippy::unwrap_in_result,
    reason = "the only panicking call is INFALLIBLE (guarded pop above)"
)]
pub fn oracle_id_for_card(card: &Value) -> Option<String> {
    if let Some(o) = card
        .get("oracle_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        return Some(o.to_string());
    }
    let mut ids: Vec<String> = Vec::new();
    if let Some(faces) = card.get("card_faces").and_then(Value::as_array) {
        for face in faces {
            if let Some(o) = face
                .get("oracle_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
            {
                let o = o.to_string();
                if !ids.contains(&o) {
                    ids.push(o);
                }
            }
        }
    }
    if ids.len() == 1 {
        // INFALLIBLE: ids.len() == 1 checked on the line above
        Some(ids.pop().expect("len checked == 1"))
    } else {
        None
    }
}

/// `defaultSearchEligible`: /cards/search hides these supplemental layouts
/// unless asked for; the local planner's rows must mirror that pool.
pub fn default_search_eligible(card: &Value) -> Option<i64> {
    const EXTRA_LAYOUTS: [&str; 7] = [
        "planar",
        "scheme",
        "vanguard",
        "token",
        "double_faced_token",
        "emblem",
        "art_series",
    ];
    let layout = card.get("layout").and_then(Value::as_str)?;
    Some(i64::from(u8::from(
        !EXTRA_LAYOUTS.contains(&layout.to_ascii_lowercase().as_str()),
    )))
}

/// `scryfallUuid` — strip the `mtg-` prefix, keep only real UUIDs.
pub fn scryfall_uuid(id: Option<&str>) -> Option<String> {
    let raw = id
        .unwrap_or("")
        .strip_prefix("mtg-")
        .unwrap_or(id.unwrap_or(""));
    if raw.len() != 36 {
        return None;
    }
    let bytes = raw.as_bytes();
    let groups = [8, 4, 4, 4, 12];
    let mut i = 0;
    for (g, &len) in groups.iter().enumerate() {
        for _ in 0..len {
            let b = *bytes.get(i)?;
            if !b.is_ascii_hexdigit() {
                return None;
            }
            i += 1;
        }
        if g < groups.len() - 1 {
            if bytes.get(i) != Some(&b'-') {
                return None;
            }
            i += 1;
        }
    }
    Some(raw.to_string())
}

/// `oracleFields`: per-face rules text for multi-face cards (len > 1),
/// joined fallback when the top level carries none.
fn oracle_fields(raw: &Map<String, Value>) -> (Value, Value) {
    let faces = match raw.get("card_faces").and_then(Value::as_array) {
        Some(a) if a.len() > 1 => {
            let mut out = Vec::with_capacity(a.len());
            for f in a {
                let fm = f.as_object();
                let get = |k: &str| -> String {
                    fm.and_then(|m| m.get(k))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string()
                };
                let mut o = Map::new();
                o.insert("name".into(), Value::String(get("name")));
                o.insert("mana_cost".into(), Value::String(get("mana_cost")));
                o.insert("type_line".into(), Value::String(get("type_line")));
                o.insert("oracle_text".into(), Value::String(get("oracle_text")));
                out.push(Value::Object(o));
            }
            Some(out)
        }
        _ => None,
    };
    let text = match raw.get("oracle_text") {
        Some(v) if !v.is_null() => v.as_str().map_or_else(|| v.to_string(), str::to_string),
        _ => match &faces {
            Some(fs) => fs
                .iter()
                .filter_map(|f| f.get("oracle_text").and_then(Value::as_str))
                .filter(|s| !s.is_empty())
                .collect::<Vec<_>>()
                .join("\n\n//\n\n"),
            None => String::new(),
        },
    };
    (Value::String(text), faces.map_or(Value::Null, Value::Array))
}

fn str_field(raw: &Map<String, Value>, face: &Map<String, Value>, key: &str) -> String {
    raw.get(key)
        .and_then(Value::as_str)
        .or_else(|| face.get(key).and_then(Value::as_str))
        .unwrap_or("")
        .to_string()
}

fn str_or_null(raw: &Map<String, Value>, face: &Map<String, Value>, key: &str) -> Option<String> {
    raw.get(key)
        .and_then(Value::as_str)
        .or_else(|| face.get(key).and_then(Value::as_str))
        .map(str::to_string)
}

fn str_array(raw: &Map<String, Value>, face: &Map<String, Value>, key: &str) -> Vec<String> {
    raw.get(key)
        .and_then(Value::as_array)
        .or_else(|| face.get(key).and_then(Value::as_array))
        .cloned()
        .unwrap_or_default()
        .iter()
        .filter_map(|v| v.as_str().map(String::from))
        .collect()
}

/// Scryfall money: string or number (or null). Node's `money(v)` =
/// `v != null ? parseFloat(v) : null` — unparseable values become NULL in
/// the bind (NaN), so anything that is not null but not a number maps to
/// None here.
fn money(v: Option<&Value>) -> Option<f64> {
    match v {
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        // null, missing, booleans, arrays, objects → None (match_same_arms:
        // a single catch-all arm instead of two identical bodies).
        _ => None,
    }
}

/// DFCs carry art/type on `card_faces[0]`; fall back to the front face only
/// when the top level has no `image_uris`.
fn front_face(raw_m: &Map<String, Value>, raw: &Value) -> Map<String, Value> {
    raw_m
        .get("image_uris")
        .is_none_or(Value::is_null)
        .then(|| {
            raw_m
                .get("card_faces")
                .and_then(Value::as_array)
                .filter(|a| !a.is_empty())
        })
        .flatten()
        .and_then(|a| a.first())
        .cloned()
        .unwrap_or_else(|| raw.clone())
        .as_object()
        .cloned()
        .unwrap_or_default()
}

/// Capitalize the first char, Node-style; empty/missing rarity is Common.
fn normalized_rarity(raw_m: &Map<String, Value>) -> String {
    match raw_m.get("rarity").and_then(Value::as_str) {
        Some(r) if !r.is_empty() => {
            let mut c = r.chars();
            let first = c
                .next()
                .map(|ch| ch.to_uppercase().collect::<String>())
                .unwrap_or_default();
            format!("{first}{}", c.as_str())
        }
        _ => "Common".to_string(),
    }
}

/// Identity block: `id`, `oracle_id`, search eligibility, name, type lines,
/// rarity — inserted in this order (JSON key order is a response contract).
fn push_identity(
    out: &mut Map<String, Value>,
    raw: &Value,
    raw_m: &Map<String, Value>,
    face: &Map<String, Value>,
) {
    out.insert(
        "id".into(),
        Value::String(format!(
            "mtg-{}",
            raw_m.get("id").and_then(Value::as_str).unwrap_or("")
        )),
    );
    out.insert(
        "oracle_id".into(),
        oracle_id_for_card(raw).map_or(Value::Null, Value::String),
    );
    out.insert(
        "scryfall_search_eligible".into(),
        default_search_eligible(raw).map_or(Value::Null, Value::from),
    );
    // Node: `face.name || raw.name || ''` — FACE FIRST (a face-picked DFC
    // row keeps its front-face name), then raw. NOT str_field's raw-first.
    let n = face.get("name").and_then(Value::as_str).unwrap_or("");
    let name = if n.is_empty() {
        raw_m
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string()
    } else {
        n.to_string()
    };
    out.insert("name".into(), Value::String(name));
    out.insert("supertype".into(), Value::String("MTG".into()));
    let subtypes: Vec<String> = str_field(raw_m, face, "type_line")
        .split(|c: char| !c.is_ascii_alphabetic())
        .filter(|s| !s.is_empty())
        .map(String::from)
        .collect();
    out.insert(
        "subtypes".into(),
        Value::Array(subtypes.into_iter().map(Value::String).collect()),
    );
    let types: Vec<String> = str_array(raw_m, face, "colors")
        .iter()
        .map(|c| color_name(c))
        .collect();
    out.insert(
        "types".into(),
        Value::Array(types.into_iter().map(Value::String).collect()),
    );
    out.insert("rarity".into(), Value::String(normalized_rarity(raw_m)));
}

/// Set legs, image pick and the price block (trend + three finishes + cmc).
fn push_set_image_and_prices(
    out: &mut Map<String, Value>,
    raw_m: &Map<String, Value>,
    face: &Map<String, Value>,
) {
    out.insert(
        "set_id".into(),
        Value::String(
            raw_m
                .get("set")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    out.insert(
        "set_name".into(),
        Value::String(
            raw_m
                .get("set_name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    out.insert(
        "number".into(),
        Value::String(
            raw_m
                .get("collector_number")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
        ),
    );
    let img_src = raw_m
        .get("image_uris")
        .filter(|v| v.is_object())
        .or_else(|| face.get("image_uris").filter(|v| v.is_object()))
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let image_url = ["normal", "large", "small"]
        .iter()
        .find_map(|k| {
            img_src
                .get(*k)
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
        })
        .unwrap_or("")
        .to_string();
    out.insert("image_url".into(), Value::String(image_url));

    // A response WITHOUT a `prices` object says nothing about the market:
    // leave the numbers null and price_source null so the cache write keeps
    // the row's last real quote instead of stamping $0 over it.
    let has_prices = raw_m.get("prices").is_some_and(Value::is_object);
    let prices = raw_m.get("prices").and_then(Value::as_object);
    let usd = money(prices.and_then(|p| p.get("usd")));
    let usd_foil = money(prices.and_then(|p| p.get("usd_foil")));
    let usd_etched = money(prices.and_then(|p| p.get("usd_etched")));
    let cmc = money(raw_m.get("cmc"));

    let price_trend = if has_prices {
        Value::from(usd.or(usd_foil).or(usd_etched).unwrap_or(0.0))
    } else {
        Value::Null
    };
    out.insert("price_trend".into(), price_trend);
    out.insert("price_normal".into(), usd.map_or(Value::Null, Value::from));
    out.insert(
        "price_holofoil".into(),
        usd_foil.map_or(Value::Null, Value::from),
    );
    out.insert(
        "price_etched".into(),
        usd_etched.map_or(Value::Null, Value::from),
    );
    out.insert("cmc".into(), cmc.map_or(Value::Null, Value::from));
}

/// Colour identity, language, printed name, market urls/ids, price source
/// and the response-only hints (`finishes`, `released_at`).
fn push_rules_and_market(
    out: &mut Map<String, Value>,
    raw_m: &Map<String, Value>,
    face: &Map<String, Value>,
    lang: Option<&str>,
) {
    let ci: Vec<String> = str_array(raw_m, face, "color_identity")
        .iter()
        .map(|c| color_name(c))
        .collect();
    out.insert(
        "color_identity".into(),
        Value::Array(ci.into_iter().map(Value::String).collect()),
    );
    let language = to_name(
        raw_m
            .get("lang")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .or(lang),
    );
    out.insert("language".into(), Value::String(language));
    out.insert(
        "printed_name".into(),
        str_or_null(raw_m, face, "printed_name").map_or(Value::Null, Value::String),
    );
    let purchase = raw_m.get("purchase_uris").and_then(Value::as_object);
    out.insert(
        "tcgplayer_url".into(),
        purchase
            .and_then(|p| p.get("tcgplayer"))
            .and_then(Value::as_str)
            .map_or(Value::Null, |s| Value::String(s.to_string())),
    );
    out.insert(
        "cardmarket_url".into(),
        purchase
            .and_then(|p| p.get("cardmarket"))
            .and_then(Value::as_str)
            .map_or(Value::Null, |s| Value::String(s.to_string())),
    );
    let tcgplayer_product_id = raw_m
        .get("tcgplayer_id")
        .or_else(|| raw_m.get("tcgplayer_etched_id"))
        .cloned()
        .filter(|v| !v.is_null())
        .unwrap_or(Value::Null);
    out.insert("tcgplayer_product_id".into(), tcgplayer_product_id);
    let has_prices = raw_m.get("prices").is_some_and(Value::is_object);
    out.insert(
        "price_source".into(),
        if has_prices {
            Value::String("scryfall".into())
        } else {
            Value::Null
        },
    );
    out.insert("price_currency".into(), Value::String("USD".into()));
    if let Some(f) = raw_m.get("finishes").filter(|v| v.is_array()) {
        out.insert("finishes".into(), f.clone());
    }
    if let Some(r) = raw_m
        .get("released_at")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        out.insert("released_at".into(), Value::String(r.to_string()));
    }
}

/// `normalizeCard(raw, lang)` — full field-for-field port. Returns the
/// normalized object including the response-only hints (`finishes`,
/// `released_at`) cacheNormalizedCards ignores. Insertion order of the push
/// helpers mirrors Node's object literal — JSON key order is a contract.
pub fn normalize_card(raw: &Value, lang: Option<&str>) -> Value {
    let Some(raw_m) = raw.as_object() else {
        return Value::Null;
    };
    let face = front_face(raw_m, raw);

    let mut out = Map::new();
    push_identity(&mut out, raw, raw_m, &face);
    push_set_image_and_prices(&mut out, raw_m, &face);
    push_rules_and_market(&mut out, raw_m, &face, lang);
    let (oracle_text, oracle_faces) = oracle_fields(raw_m);
    out.insert("oracle_text".into(), oracle_text);
    out.insert("oracle_faces".into(), oracle_faces);
    Value::Object(out)
}
