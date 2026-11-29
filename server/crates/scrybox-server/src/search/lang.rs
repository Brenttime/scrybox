use std::{
    collections::HashMap,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc, Mutex, OnceLock,
    },
};
use tokio::sync::{OnceCell, Semaphore};

use axum::{
    body::Body,
    extract::{ConnectInfo, Request, State},
    http::{header, HeaderMap, HeaderValue, Method, StatusCode},
    response::Response,
};
use bytes::Bytes;
use rusqlite::{Connection, Row};
use serde_json::{json, Map, Value};

use crate::poison::LockExt;
use crate::{
    auth, collq,
    collection::{
        body_etag, etag_matches, gzip_bytes, parse_array_col, sqlite_value, truthy,
        wants_encoding,
    },
    db::DbPool,
    ip_limit,
    name_index::{self, NameIndex, OwnedCache, Txn},
    sidecar, AppState,
};
use crate::util::{json_error, now_ms};

use super::plan::*;
use super::sql::*;
use super::cache::*;
use super::live::*;
use super::prices::*;
use super::handler::*;
use super::*;
// ---------------------------------------------------------------------------
// Language resolution — port of utils/languages.js resolve()/toName().
// Same table, same fallback order (code, name, provider), English default.
// ---------------------------------------------------------------------------

pub(super) fn langs() -> &'static Vec<(String, String, String)> {
    static L: OnceLock<Vec<(String, String, String)>> = OnceLock::new();
    L.get_or_init(|| {
        let v: Vec<Value> = serde_json::from_str(include_str!("../../../../../shared/languages.json"))
            // INFALLIBLE: languages.json is embedded at compile time via include_str! and parsed by tests
            .expect("shared/languages.json");
        v.iter()
            .map(|l| {
                (
                    l["code"].as_str().unwrap_or("").to_string(),
                    l["name"].as_str().unwrap_or("").to_string(),
                    l["scryfall"].as_str().unwrap_or("").to_string(),
                )
            })
            .collect()
    })
}

/// `languages.toName(input)` — display name ('English'). `None`/empty is the
/// JS falsy path → DEFAULT (LANGUAGES[0], English).
pub(crate) fn to_name(input: Option<&str>) -> String {
    let default = || langs()[0].1.clone();
    let Some(input) = input.filter(|s| !s.is_empty()) else { return default() };
    let lower = input.trim().to_lowercase();
    for (code, name, scry) in langs() {
        if lower == *code
            || lower == name.to_lowercase()
            || (!scry.is_empty() && lower == *scry)
        {
            return name.clone();
        }
    }
    default()
}

// ---------------------------------------------------------------------------
// Query parsing (express req.query semantics for this route)
// ---------------------------------------------------------------------------


/// `languages.resolve(input)` → (code, scryfall) — the two codes the q-leg
/// needs separately: `.code` keys the durable walk cache, `.scryfall` drives
/// langSearch's ` lang:xx` scoping and the non-English parenthesisation.
pub(crate) fn lang_codes(input: Option<&str>) -> (String, String) {
    let default = || (langs()[0].0.clone(), langs()[0].2.clone());
    let Some(input) = input.filter(|s| !s.is_empty()) else { return default() };
    let lower = input.trim().to_lowercase();
    for (code, name, scry) in langs() {
        if lower == *code
            || lower == name.to_lowercase()
            || (!scry.is_empty() && lower == *scry)
        {
            return (code.clone(), scry.clone());
        }
    }
    default()
}
