//! Compact wire format shared by search and single-card lookup.

use super::flags::{FORMATS, F_GAMECHANGER, L_BANNED, L_LEGAL, L_RESTRICTED};
use super::helpers::{self, STAR};
use super::parse::RawC;
use serde_json::Value;

/// Pre-serialized compact JSON for one printing (served verbatim). Field
/// groups are written by the `json_*` helpers in order; the concatenation of
/// their output is the exact wire format.
#[must_use]
pub(super) fn render(r: &RawC, bulk: &Value, images: &Value) -> String {
    let mut j = String::with_capacity(2048);
    json_identity_fields(&mut j, r);
    json_text_fields(&mut j, r, bulk);
    json_image_and_legal_fields(&mut j, r, images);
    json_prices(&mut j, &bulk["prices"]);
    json_printing_fields(&mut j, bulk);
    json_link_and_legalities_fields(&mut j, r, bulk);
    j
}

/// Identity/identification fields up through `cmc`.
fn json_identity_fields(j: &mut String, r: &RawC) {
    j.push_str("{\"id\":");
    helpers::push_json_str(j, &r.id);
    j.push_str(",\"oracle_id\":");
    helpers::push_json_str(j, &r.oracle_id);
    j.push_str(",\"name\":");
    helpers::push_json_str(j, &r.name);
    j.push_str(",\"set\":");
    helpers::push_json_str(j, &r.set);
    j.push_str(",\"set_name\":");
    helpers::push_json_str(j, &r.set_name);
    j.push_str(",\"collector_number\":");
    helpers::push_json_str(j, &r.collector_number);
    j.push_str(",\"type_line\":");
    helpers::push_json_str(j, &r.type_line);
    j.push_str(",\"mana_cost\":");
    helpers::push_json_str(j, &r.mana_cost);
    j.push_str(",\"cmc\":");
    j.push_str(&if r.cmc.is_nan() {
        "null".into()
    } else {
        helpers::fmt_f32(r.cmc)
    });
}

/// Colour/rarity/oracle/keyword/P-T-loyalty/layout fields.
fn json_text_fields(j: &mut String, r: &RawC, bulk: &Value) {
    push_colour_array(j, ",\"colors\":[", r.colors);
    push_colour_array(j, ",\"color_identity\":[", r.ci);
    j.push_str(",\"rarity\":");
    helpers::push_json_str(j, helpers::str_of_rarity(r.rarity));
    j.push_str(",\"oracle_text\":");
    helpers::push_json_str(j, &r.oracle_text);
    j.push_str(",\"keywords\":[");
    let mut first = true;
    for kw in r.keywords_joined.split(' ') {
        if !kw.is_empty() {
            if !first {
                j.push(',');
            }
            first = false;
            helpers::push_json_str(j, kw);
        }
    }
    j.push_str("],\"power\":");
    j.push_str(&pt_json(r.power, helpers::str_of(bulk, "power")));
    j.push_str(",\"toughness\":");
    j.push_str(&pt_json(r.toughness, helpers::str_of(bulk, "toughness")));
    j.push_str(",\"loyalty\":");
    j.push_str(&loyalty_json(r.loyalty));
    j.push_str(",\"layout\":");
    helpers::push_json_str(j, &r.layout);
}

/// `image_uris` object plus the flat fields the frontend reads directly.
fn json_image_and_legal_fields(j: &mut String, r: &RawC, images: &Value) {
    let normal = helpers::str_of(images, "normal");
    j.push_str(",\"image_uris\":{\"small\":");
    helpers::push_json_str(j, &r.img_small);
    j.push_str(",\"normal\":");
    helpers::push_json_str(j, normal);
    for key in ["png", "art_crop"] {
        let uri = helpers::str_of(images, key);
        if !uri.is_empty() {
            j.push(',');
            helpers::push_json_str(j, key);
            j.push(':');
            helpers::push_json_str(j, uri);
        }
    }
    j.push('}');
    // flat fields the frontend reads directly
    j.push_str(",\"image_url\":");
    helpers::push_json_str(j, normal);
    j.push_str(",\"legal\":\"");
    let mut first = true;
    for (fi, f) in FORMATS.iter().enumerate() {
        if ((r.legal >> (fi as u32 * 2)) & 3) as u32 == L_LEGAL {
            if !first {
                j.push(',');
            }
            first = false;
            j.push_str(f);
        }
    }
    j.push('"');
}

/// The filter row stores five rounded floats, not the six independent quotes
/// on this printing. Never substitute a price from another finish.
fn json_prices(j: &mut String, prices: &Value) {
    let keys = ["usd", "usd_foil", "usd_etched", "eur", "eur_foil", "tix"];
    j.push_str(",\"prices\":{");
    for (i, key) in keys.into_iter().enumerate() {
        if i > 0 {
            j.push(',');
        }
        helpers::push_json_str(j, key);
        j.push(':');
        push_price(j, &prices[key]);
    }
    j.push('}');
}

/// Keep bulk decimal strings exact. Some dumps also use JSON numbers or
/// unpadded strings; only those need formatting. Unparseable quotes are null.
fn push_price(j: &mut String, price: &Value) {
    let amount = match price {
        Value::String(s) if is_decimal_quote(s) => return helpers::push_json_str(j, s),
        Value::String(s) => s.parse::<f64>().ok(),
        _ => price.as_f64(),
    };
    if let Some(value) = amount.filter(|v| v.is_finite()) {
        helpers::push_json_str(j, &format!("{value:.2}"));
    } else {
        j.push_str("null");
    }
}

fn is_decimal_quote(text: &str) -> bool {
    let Some((whole, cents)) = text.split_once('.') else {
        return false;
    };
    !whole.is_empty()
        && cents.len() == 2
        && whole
            .bytes()
            .chain(cents.bytes())
            .all(|b| b.is_ascii_digit())
}

/// These values are not interchangeable with search defaults, lowercased
/// text, or finish flags. Serialize the supplied fields only, including the
/// complete nested face and related-card objects.
fn json_printing_fields(j: &mut String, bulk: &Value) {
    for key in [
        "finishes",
        "lang",
        "flavor_text",
        "card_faces",
        "all_parts",
        "tcgplayer_id",
        "cardmarket_id",
        "mtgo_id",
    ] {
        if let Some(value) = bulk.get(key) {
            j.push(',');
            helpers::push_json_str(j, key);
            j.push(':');
            match value {
                Value::String(text) => helpers::push_json_str(j, text),
                _ => j.push_str(&value.to_string()),
            }
        }
    }
}

/// URI/artist/released fields plus the full `legalities` map.
fn json_link_and_legalities_fields(j: &mut String, r: &RawC, bulk: &Value) {
    j.push_str(",\"scryfall_uri\":");
    helpers::push_json_str(j, helpers::str_of(bulk, "scryfall_uri"));
    j.push_str(",\"artist\":");
    helpers::push_json_str(j, &r.artist);
    j.push_str(",\"released_at\":");
    j.push_str(&released_at_json(r.released));
    j.push_str(",\"game_changer\":");
    j.push_str(if r.flags & F_GAMECHANGER != 0 {
        "true"
    } else {
        "false"
    });
    j.push_str(",\"legalities\":{");
    for (fi, f) in FORMATS.iter().enumerate() {
        if fi > 0 {
            j.push(',');
        }
        helpers::push_json_str(j, f);
        j.push(':');
        match ((r.legal >> (fi as u32 * 2)) & 3) as u32 {
            L_LEGAL => j.push_str("\"legal\""),
            L_BANNED => j.push_str("\"banned\""),
            L_RESTRICTED => j.push_str("\"restricted\""),
            _ => j.push_str("\"not_legal\""),
        }
    }
    j.push_str("}}");
}

/// `["W","U",…]` JSON array for a colour bitmask.
fn push_colour_array(j: &mut String, prefix: &str, mask: u8) {
    j.push_str(prefix);
    for (i, letter) in ['W', 'U', 'B', 'R', 'G'].iter().enumerate() {
        if mask & (1 << i) != 0 {
            if j.as_bytes()[j.len() - 1] != b'[' {
                j.push(',');
            }
            j.push('"');
            j.push(*letter);
            j.push('"');
        }
    }
    j.push(']');
}

/// P/T rendering: null when absent, quoted '*' wildcard, a `*` expression
/// (`1+*`, whose `v` is only its comparison value) verbatim, else quoted number.
fn pt_json(v: f32, txt: &str) -> String {
    if txt.contains('*') {
        let mut j = String::new();
        helpers::push_json_str(&mut j, txt);
        j
    } else if v.is_nan() {
        "null".into()
    } else if v == STAR {
        "\"*\"".into()
    } else {
        format!("\"{}\"", helpers::fmt_f32(v))
    }
}

/// Loyalty rendering (unquoted number, quoted '*' wildcard).
fn loyalty_json(v: f32) -> String {
    if v.is_nan() {
        "null".into()
    } else if v == STAR {
        "\"*\"".into()
    } else {
        helpers::fmt_f32(v)
    }
}

/// `released_at` rendering: null for unknown, otherwise `"YYYY-MM-DD"`.
fn released_at_json(released: u32) -> String {
    if released == 0 {
        return "null".to_string();
    }
    let d = released.to_string();
    format!("\"{}-{}-{}\"", &d[0..4], &d[4..6], &d[6..8])
}

#[cfg(test)]
mod tests {
    use super::{pt_json, STAR};
    use crate::index::parse;
    use serde_json::{json, Value};

    fn served(input: &Value) -> Value {
        let printing = parse::parse_line(&input.to_string()).unwrap();
        serde_json::from_str(&printing.json).unwrap()
    }

    #[test]
    fn preserves_printing_fields_and_exact_quotes() {
        let input = json!({
            "prices": {"usd": "1234567.89", "usd_foil": "10.00", "usd_etched": "9.50",
                       "eur": "0.00", "eur_foil": null, "tix": "0.01"},
            "finishes": ["etched", "nonfoil", "foil"], "lang": "fr",
            "flavor_text": "Une \"Légende\".\n—Étoile",
            "tcgplayer_id": 123, "cardmarket_id": 456, "mtgo_id": 789,
            "image_uris": {"small": "s", "normal": "n", "png": "p", "art_crop": "a"}
        });
        let output = served(&input);
        for (key, expected) in input.as_object().unwrap() {
            assert_eq!(&output[key], expected, "field {key}");
        }
        assert_eq!(output["image_url"], "n");
    }

    #[test]
    fn unavailable_quotes_are_null_without_falling_back_to_other_finishes() {
        let output = served(&json!({
            "prices": {"usd": null, "usd_foil": 7, "eur": "0.5", "tix": "NaN"},
            "foil": true
        }));
        assert_eq!(
            output["prices"],
            json!({
                "usd": null, "usd_foil": "7.00", "usd_etched": null,
                "eur": "0.50", "eur_foil": null, "tix": null
            })
        );
        for key in [
            "lang",
            "finishes",
            "card_faces",
            "all_parts",
            "tcgplayer_id",
        ] {
            assert!(output.get(key).is_none(), "unexpected default for {key}");
        }
        assert_eq!(output["image_uris"], json!({"small": "", "normal": ""}));
    }

    #[test]
    fn keeps_face_images_rules_and_parts_alongside_existing_joined_fields() {
        let input = json!({
            "layout": "transform",
            "card_faces": [
                {"name": "Day", "mana_cost": "{W}", "oracle_text": "Flying",
                 "image_uris": {"small": "s", "normal": "front", "png": "p", "art_crop": "a"}},
                {"name": "Night", "oracle_text": "Draw a card.", "flavor_text": "Moonlight!",
                 "image_uris": {"normal": "back", "png": "back-png"}}
            ],
            "all_parts": [{"id": "related", "component": "token", "name": "Star"}]
        });
        let output = served(&input);
        assert_eq!(output["card_faces"], input["card_faces"]);
        assert_eq!(output["all_parts"], input["all_parts"]);
        assert_eq!(output["image_uris"], input["card_faces"][0]["image_uris"]);
        assert_eq!(output["image_url"], "front");
        assert_eq!(output["oracle_text"], "Flying /// Draw a card.");
        assert!(
            output.get("flavor_text").is_none(),
            "flavor belongs to the face"
        );
    }

    #[test]
    fn card_json_includes_game_changer_and_legalities() {
        for game_changer in [true, false] {
            let input = format!(
                r#"{{"id":"test","name":"Test","game_changer":{game_changer},"legalities":{{"commander":"legal","legacy":"banned","vintage":"restricted"}}}}"#
            );
            let printing = parse::parse_line(&input).unwrap();
            let json: Value = serde_json::from_str(&printing.json).unwrap();
            assert_eq!(json["game_changer"], game_changer);
            assert_eq!(json["legalities"]["commander"], "legal");
            assert_eq!(json["legalities"]["legacy"], "banned");
            assert_eq!(json["legalities"]["vintage"], "restricted");
            assert_eq!(json["legalities"]["standard"], "not_legal");
        }
    }

    /// #246: `1+*` is stored as its comparison value 1 but served verbatim.
    #[test]
    fn star_expression_pt_is_served_verbatim() {
        assert_eq!(pt_json(1.0, "1+*"), "\"1+*\"");
        assert_eq!(pt_json(STAR, "*"), "\"*\"");
        assert_eq!(pt_json(2.0, "2"), "\"2\"");
        assert_eq!(pt_json(f32::NAN, ""), "null");
    }
}
