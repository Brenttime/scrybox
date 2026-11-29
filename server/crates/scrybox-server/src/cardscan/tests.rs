#[cfg(test)]
use serde_json::{Value, json};

use axum::http::{StatusCode, header};

use crate::collection::body_etag;

use super::hydrate::{OutFields, finish_hydrate, js_or_array};
use super::js::truthy;
use super::respond::{js_stringify, res_json};

    #[test]
    fn js_stringify_canonicalises_floats_like_json_stringify() {
        // serde_json preserves the source literal ("1.0", "1e3"); JS emits
        // the shortest round-trip decimal (1, 1000).
        let v: Value = serde_json::from_str(r#"{"a":1.0,"b":1e3,"c":0.5,"d":2.50}"#).unwrap();
        assert_eq!(js_stringify(&v), r#"{"a":1,"b":1000,"c":0.5,"d":2.5}"#);
        // nested + arrays too
        let v: Value = serde_json::from_str(r#"{"t":{"ms":12.0},"xs":[3.0,"7"]}"#).unwrap();
        assert_eq!(js_stringify(&v), r#"{"t":{"ms":12},"xs":[3,"7"]}"#);
    }

    #[test]
    fn truthy_table_matches_js() {
        assert!(!truthy(Some(&json!(""))));
        assert!(truthy(Some(&json!([])))); // JS [] is truthy
        assert!(truthy(Some(&json!({}))));
        assert!(!truthy(Some(&json!(0))));
        assert!(!truthy(Some(&json!(null))));
        assert!(!truthy(None));
    }

    #[test]
    fn finish_hydrate_drops_undefined_slots_in_literal_order() {
        let m = finish_hydrate(OutFields { number: None, ok: true, error: None, title: Value::Null, via: Value::Null, card: None, choices: None });
        let keys: Vec<&String> = m.keys().collect();
        assert_eq!(keys, vec!["ok", "title", "via"]);
        // number present + error assigned (miss branch) keeps literal slots:
        let m = finish_hydrate(OutFields {
            number: Some(json!("7")),
            ok: false,
            error: Some(json!("printing not in the card database yet")),
            title: Value::Null,
            via: Value::Null,
            card: None,
            choices: None,
        });
        let keys: Vec<&String> = m.keys().collect();
        assert_eq!(keys, vec!["number", "ok", "error", "title", "via"]);
    }

    #[test]
    fn js_or_array_semantics() {
        let d = json!({});
        assert_eq!(js_or_array(&d, "results").unwrap(), Vec::<Value>::new());
        let d = json!({"results": null});
        assert_eq!(js_or_array(&d, "results").unwrap(), Vec::<Value>::new());
        let d = json!({"results": 0}); // falsy → || []
        assert_eq!(js_or_array(&d, "results").unwrap(), Vec::<Value>::new());
        let d = json!({"results": [1, 2]});
        assert_eq!(js_or_array(&d, "results").unwrap(), vec![json!(1), json!(2)]);
        let d = json!({"results": {"a": 1}}); // truthy non-array → .map TypeError
        assert!(js_or_array(&d, "results").is_err());
        let d = json!({"results": "abc"});
        assert!(js_or_array(&d, "results").is_err());
    }

    #[test]
    fn res_json_etag_is_hex_len_and_unpadded_b64() {
        let res = res_json(StatusCode::OK, &json!({"ok":true}));
        let et = res.headers()[header::ETAG].to_str().unwrap().to_string();
        assert_eq!(et, body_etag(br#"{"ok":true}"#).as_str());
        // 11 bytes → hex "b", never decimal 11 in the wrong base; digest
        // has no '=' padding.
        assert!(et.starts_with("W/\"b-") && !et.contains('='), "{et}");
    }
