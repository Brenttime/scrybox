//! `POST /api/precons/import`: precon card list -> new deck, plus the
//! JS number helpers its rows share with export.

use super::{
    authenticate_async, bearer_token, bulk_fetch_by_identifier, cache_normalized_cards,
    default_shape, get_precon_card_list, header, internal_error, js_str_or_empty, js_string,
    js_trim, json_error, json_response, read_json_body, truthy, AppState, Body, BulkOut, HashMap,
    HeaderMap, Map, Method, Request, Response, State, StatusCode, Value, BODY_LIMIT,
};

/// The `includeCommander` body flag, resolved (the destructuring-default
/// semantics — undefined is true, explicit null is false — live at the
/// call site).
#[derive(Clone, Copy, PartialEq, Eq)]
enum IncludeCommander {
    Yes,
    No,
}

/// The import route's row shape built from the MTGJSON card list: mainboard
/// rows, plus commander rows when `include_commander` is Yes.
fn import_rows_from_list(
    list: &Value,
    include_commander: IncludeCommander,
) -> Vec<Map<String, Value>> {
    list.get("cards")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|c| {
            let section = c.get("section").and_then(|v| v.as_str()).unwrap_or("");
            (include_commander == IncludeCommander::Yes && section == "commander")
                || section == "mainboard"
        })
        .map(|c| {
            let mut r = Map::new();
            r.insert(
                "set_id".into(),
                c.get("setCode")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            r.insert(
                "number".into(),
                c.get("number")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            r.insert(
                "quantity".into(),
                c.get("count").cloned().unwrap_or(Value::from(1)),
            );
            r.insert(
                "commander".into(),
                Value::Bool(c.get("section").and_then(|v| v.as_str()) == Some("commander")),
            );
            r
        })
        .collect()
}

/// uniq fold — `u.quantity += r.quantity; u.commander = u.commander ||
/// !!r.commander` on the FIRST row's object; later rows with the same key
/// only feed the accumulator.
fn fold_unique_rows(rows_all: Vec<Map<String, Value>>) -> Vec<Map<String, Value>> {
    let mut uniq: Vec<Map<String, Value>> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    for r in rows_all {
        let key = format!(
            "{}|{}",
            js_string(r.get("set_id").unwrap_or(&Value::Null)).to_lowercase(),
            js_string(r.get("number").unwrap_or(&Value::Null)).to_lowercase()
        );
        if let Some(&i) = index.get(&key) {
            let lead = &mut uniq[i];
            let summed = js_num(lead.get("quantity")) + js_num(r.get("quantity"));
            lead.insert("quantity".into(), num_out(summed));
            let merged = truthy(lead.get("commander").unwrap_or(&Value::Bool(false)))
                || truthy(r.get("commander").unwrap_or(&Value::Bool(false)));
            lead.insert("commander".into(), Value::Bool(merged));
        } else {
            index.insert(key, uniq.len());
            uniq.push(r);
        }
    }
    uniq
}

/// Resolve every printing against Scryfall (the route injects
/// bulkFetchByIdentifier as cardById). Scryfall client errors and unmatched
/// uniq rows are states where Node answers PARTIALLY (notFound>0) or with
/// its own axios message — Rust replays the WHOLE untouched request to Node
/// instead of approximating; nothing local has been written yet, so the
/// replay is clean. Err carries the response the route must answer with
/// (boxed: `Response` is far larger than the success arm, clippy
/// `result_large_err`).
async fn resolve_bulk_import(
    st: &AppState,
    headers: &HeaderMap,
    body_req: &Value,
    uniq: &[Map<String, Value>],
) -> Result<BulkOut, Box<Response>> {
    let bulk = match bulk_fetch_by_identifier(st, uniq).await {
        Ok(b) => b,
        Err(e) => {
            return Err(Box::new(
                bulk_fetch_failure(st, headers, body_req, &e).await,
            ))
        }
    };
    if !st.cfg.node_upstream.is_empty() && has_unmatched_printing(&bulk, uniq) {
        tracing::debug!("precons import: unresolvable printing, forwarding to Node");
        return Err(Box::new(
            forward_import(st.clone(), headers, body_req).await,
        ));
    }
    Ok(bulk)
}

/// The route answer for a failed `bulkFetchByIdentifier`: Node-free mode
/// answers the route catch's own 500 (the axios error has no `.status`, so
/// `err.notFound || 0`), hybrid mode replays the whole request to Node.
async fn bulk_fetch_failure(
    st: &AppState,
    headers: &HeaderMap,
    body_req: &Value,
    e: &str,
) -> Response {
    if st.cfg.node_upstream.is_empty() {
        tracing::warn!("precons import: scryfall bulk fetch failed ({e})");
        return import_failed(StatusCode::INTERNAL_SERVER_ERROR, e, Value::from(0));
    }
    tracing::warn!("precons import: scryfall bulk fetch failed ({e}); forwarding to Node");
    forward_import(st.clone(), headers, body_req).await
}

/// True when some uniq row has no matched printing in `bulk.pairs`.
/// Node-free: an unmatched printing is simply absent from `pairs` and
/// counted in Scryfall's `not_found` — the native fold below is Node's
/// importPreconCardsIntoDeck verbatim (partial deck, notFound>0, or the
/// 422 when nothing resolved), so only hybrid mode replays.
fn has_unmatched_printing(bulk: &BulkOut, uniq: &[Map<String, Value>]) -> bool {
    let matched: std::collections::HashSet<usize> = bulk.pairs.iter().map(|(i, _)| *i).collect();
    uniq.iter().enumerate().any(|(i, _)| !matched.contains(&i))
}

/// cacheCards input: cards BEFORE any deck write (importPreconCardsIntoDeck
/// order), deduped by id, mtg- ids only.
fn fresh_card_rows(cards: &[Value]) -> Vec<Map<String, Value>> {
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    cards
        .iter()
        .filter_map(|c| c.as_object().cloned())
        .filter(|c| {
            c.get("id")
                .map(js_string)
                .unwrap_or_default()
                .starts_with("mtg-")
                && seen.insert(c.get("id").map(js_string).unwrap_or_default())
        })
        .collect()
}

/// cardIdsByName over pairs IN RESPONSE ORDER: first printing per canonical
/// name is the representative; reprints fold quantity and OR the commander
/// flag; blank keys drop the pair. Item is (key, cardId, quantity, commander).
fn fold_card_ids_by_name(
    pairs: &[(usize, Map<String, Value>)],
    uniq: &[Map<String, Value>],
) -> Vec<(String, String, f64, bool)> {
    let mut by_name: Vec<(String, String, f64, bool)> = Vec::new();
    for (row_i, card) in pairs {
        let id = js_string(card.get("id").unwrap_or(&Value::Null));
        if !id.starts_with("mtg-") {
            continue;
        }
        let key = js_trim(&js_str_or_empty(card.get("name"))).to_lowercase();
        if key.is_empty() {
            continue;
        }
        let row = &uniq[*row_i];
        let row_quantity = js_num(row.get("quantity"));
        let row_commander = truthy(row.get("commander").unwrap_or(&Value::Bool(false)));
        if let Some(entry) = by_name.iter_mut().find(|(k, _, _, _)| *k == key) {
            entry.2 += row_quantity;
            entry.3 = entry.3 || row_commander;
        } else {
            by_name.push((key, id, row_quantity, row_commander));
        }
    }
    by_name
}

/// The decks-row columns the import route derives from body + MTGJSON list
/// shape (route-side, runs AFTER the resolver in Node's try block).
struct PreconDeckMeta {
    name: String,
    description: String,
    format: String,
    category: Option<String>,
    accent: String,
    target_size: f64,
}

/// Body-over-shape precedence for every decks column, matching the Node
/// route's `body.x || list.y` ladders verbatim.
fn deck_meta_from(
    body_obj: &Map<String, Value>,
    list: &Value,
    list_type: &Value,
) -> PreconDeckMeta {
    let list_name = list.get("name").cloned().unwrap_or(Value::Null);
    let list_code = list.get("code").cloned().unwrap_or(Value::Null);
    let (shape_format, shape_accent, shape_size) = default_shape(
        list_type.as_str().unwrap_or("\u{0}never-matches"), // COMMANDER_TYPES.has(non-string) === false
    );
    let name_v = body_obj.get("name").cloned().unwrap_or(Value::Null);
    let name = if truthy(&name_v) {
        js_string(&name_v)
    } else if truthy(&list_name) {
        js_string(&list_name)
    } else {
        "Preconstructed Deck".into()
    };
    let description = if truthy(&list_code) {
        format!(
            "Preconstructed: {} ({})",
            js_string(&list_name),
            js_string(&list_code)
        )
    } else {
        format!("Preconstructed: {}", js_string(&list_name))
    };
    let format_v = body_obj.get("format").cloned().unwrap_or(Value::Null);
    let format = if truthy(&format_v) {
        js_string(&format_v)
    } else {
        shape_format.to_string()
    };
    // `category || shape.category` — shape.category is null, but a TRUTHY
    // body category flows through (the route passes it verbatim).
    let category_v = body_obj.get("category").cloned().unwrap_or(Value::Null);
    let category: Option<String> = if truthy(&category_v) {
        Some(js_string(&category_v))
    } else {
        None
    };
    let accent_v = body_obj.get("accentColor").cloned().unwrap_or(Value::Null);
    let accent = if truthy(&accent_v) {
        js_string(&accent_v)
    } else {
        shape_accent.to_string()
    };
    // Number(targetSize): an absent key is UNDEFINED (NaN → shape default),
    // an explicit null is Number(null) === 0 — a finite override.
    let target_size = match body_obj.get("targetSize") {
        Some(v) => match js_number(v) {
            Some(f) if f.is_finite() => f,
            _ => shape_size as f64,
        },
        None => shape_size as f64,
    };
    PreconDeckMeta {
        name,
        description,
        format,
        category,
        accent,
        target_size,
    }
}

/// INSERT INTO decks — db.run autocommits, no transaction in Node.
/// JS-number binds mirror node-sqlite3: integer-valued numbers store as
/// INTEGER, only true fractions become REAL (a Rust-authored 100.0 vs
/// Node's 100 would diverge on read-back through GET /api/decks).
fn insert_precon_deck(
    conn: &rusqlite::Connection,
    meta: &PreconDeckMeta,
    user_id: i64,
) -> rusqlite::Result<i64> {
    let ts_bind = int_or_f64(meta.target_size);
    conn.execute(
        "INSERT INTO decks (name, description, format, category, accent_color, target_size, user_id, source)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        rusqlite::params![meta.name, meta.description, meta.format, meta.category, meta.accent, &*ts_bind, user_id, "precon"],
    )?;
    Ok(conn.last_insert_rowid())
}

/// One `deck_cards` row per resolved canonical name (upsert fold, Node's
/// `ON CONFLICT` ladder).
fn insert_precon_deck_cards(
    conn: &rusqlite::Connection,
    deck_id: i64,
    by_name: &[(String, String, f64, bool)],
) -> rusqlite::Result<()> {
    for (_, card_id, quantity, commander) in by_name {
        let qty_bind = int_or_f64(*quantity);
        conn.execute(
            "INSERT INTO deck_cards (deck_id, card_id, quantity, is_commander) VALUES (?1,?2,?3,?4)
             ON CONFLICT(deck_id, card_id) DO UPDATE SET
               quantity = quantity + EXCLUDED.quantity,
               is_commander = MAX(is_commander, EXCLUDED.is_commander)",
            rusqlite::params![
                deck_id,
                card_id,
                &*qty_bind,
                i32::from(u8::from(*commander))
            ],
        )?;
    }
    Ok(())
}

/// Everything the write phase needs once the import has resolved.
#[derive(Clone, Copy)]
struct ImportCommit<'a> {
    fresh: &'a [Map<String, Value>],
    meta: &'a PreconDeckMeta,
    by_name: &'a [(String, String, f64, bool)],
    user_id: i64,
    not_found: f64,
}

/// Write phase of the import: mirror the printings into `card_cache`, insert
/// the decks row, fold the resolved canonical names into `deck_cards`, and
/// build the 201 body — all in Node's `importPreconCardsIntoDeck` order
/// (autocommit, no transaction).
fn commit_imported_deck(conn: &rusqlite::Connection, plan: &ImportCommit<'_>) -> Response {
    let ImportCommit {
        fresh,
        meta,
        by_name,
        user_id,
        not_found,
    } = *plan;
    match stage_imported_deck(conn, fresh, meta, by_name, user_id) {
        Ok(deck_id) => imported_deck_response(deck_id, by_name, not_found),
        Err(failure) => *failure,
    }
}

/// The three writes in Node's order; every failure answers the route's
/// 500 `{error, notFound: 0}` shape (db.run autocommits per statement,
/// exactly like Node — no rollback exists on either side). The response
/// error arm is boxed per clippy `result_large_err`.
fn stage_imported_deck(
    conn: &rusqlite::Connection,
    fresh: &[Map<String, Value>],
    meta: &PreconDeckMeta,
    by_name: &[(String, String, f64, bool)],
    user_id: i64,
) -> Result<i64, Box<Response>> {
    if !fresh.is_empty() {
        cache_normalized_cards(conn, fresh)
            .map_err(|e| Box::new(import_write_500("cacheCards", &e)))?;
    }
    let deck_id = insert_precon_deck(conn, meta, user_id)
        .map_err(|e| Box::new(import_write_500("deck insert", &e)))?;
    insert_precon_deck_cards(conn, deck_id, by_name)
        .map_err(|e| Box::new(import_write_500("deck_cards insert", &e)))?;
    Ok(deck_id)
}

/// Logged 500 for a failed import write stage (`err.notFound || 0` → 0).
fn import_write_500(stage: &str, e: &dyn std::error::Error) -> Response {
    tracing::error!("precons import: {stage} failed: {e}");
    import_failed(
        StatusCode::INTERNAL_SERVER_ERROR,
        &e.to_string(),
        Value::from(0),
    )
}

/// The 201 `{message, id, cards, notFound}` body, Node's key order.
fn imported_deck_response(
    deck_id: i64,
    by_name: &[(String, String, f64, bool)],
    not_found: f64,
) -> Response {
    let mut out = Map::new();
    out.insert(
        "message".into(),
        Value::String(format!(
            "Precon imported: {} card types in the deck",
            by_name.len()
        )),
    );
    out.insert("id".into(), Value::from(deck_id));
    out.insert("cards".into(), Value::from(by_name.len()));
    out.insert("notFound".into(), num_out(not_found));
    json_response(StatusCode::CREATED, &out)
}

/// The `fileName` body check + extraction (missing / non-string / empty all
/// answer the same 400). Error boxed for clippy `result_large_err`.
fn file_name_from_body(body_obj: &Map<String, Value>) -> Result<String, Box<Response>> {
    match body_obj.get("fileName") {
        Some(Value::String(s)) if !s.is_empty() => Ok(s.clone()),
        _ => Err(Box::new(json_error(
            StatusCode::BAD_REQUEST,
            "fileName is required",
        ))),
    }
}

/// getPreconCardList with the route's error fold: AxiosError.status forwards,
/// everything else is the 500, both as the `import_failed` shape. Error
/// boxed for clippy `result_large_err`.
async fn card_list_or_failed(base: &str, file_name: &str) -> Result<Value, Box<Response>> {
    get_precon_card_list(base, file_name).await.map_err(|e| {
        let status = StatusCode::from_u16(e.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        Box::new(import_failed(status, &e.message, Value::from(0)))
    })
}

/// `includeCommander = true` destructuring default fires only on
/// undefined; an explicit null is falsy.
fn include_commander_from(body_obj: &Map<String, Value>) -> IncludeCommander {
    match body_obj.get("includeCommander") {
        None => IncludeCommander::Yes,
        Some(v) if truthy(v) => IncludeCommander::Yes,
        Some(_) => IncludeCommander::No,
    }
}

/// POST /api/precons/import — routes/precons.js POST /import plus
/// importPreconCardsIntoDeck (preconData.js).
pub async fn route_import(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("precons") || req.method() != Method::POST {
        return crate::proxy(State(st), req).await;
    }
    let Some(pool) = st.db.clone() else {
        return crate::proxy(State(st), req).await;
    };
    let headers: HeaderMap = req.headers().clone();
    // normalJson is mounted above authenticateToken (server.js), so
    // malformed/oversized bodies answer BEFORE the auth gate.
    let (body_req, early) = read_json_body(req, BODY_LIMIT).await;
    if let Some(res) = early {
        return res;
    }
    let token = bearer_token(&headers).map(str::to_string);
    let user = match authenticate_async(&pool, token.as_deref(), false).await {
        Ok(u) => u,
        Err(res) => return res,
    };
    let body_obj = body_req.as_object().cloned().unwrap_or_default();
    let file_name = match file_name_from_body(&body_obj) {
        Ok(name) => name,
        Err(res) => return *res,
    };
    let base = st.mtgjson_base.clone();

    let list = match card_list_or_failed(&base, &file_name).await {
        Ok(v) => v,
        Err(res) => return *res,
    };

    let rows_all = import_rows_from_list(&list, include_commander_from(&body_obj));
    let uniq = fold_unique_rows(rows_all);

    let bulk = match resolve_bulk_import(&st, &headers, &body_req, &uniq).await {
        Ok(b) => b,
        Err(res) => return *res,
    };
    let fresh = fresh_card_rows(&bulk.cards);
    let by_name = fold_card_ids_by_name(&bulk.pairs, &uniq);
    if by_name.is_empty() {
        return import_failed(
            StatusCode::UNPROCESSABLE_ENTITY,
            "None of this preconstructed deck's cards could be resolved to card printings",
            num_out(bulk.not_found as f64),
        );
    }

    let conn = match pool.get() {
        Ok(c) => c,
        Err(e) => {
            tracing::error!(error = %e, "precons: cannot open write connection");
            return import_failed(
                StatusCode::INTERNAL_SERVER_ERROR,
                &e.to_string(),
                Value::from(0),
            );
        }
    };
    let list_type = list.get("type").cloned().unwrap_or(Value::Null);
    let meta = deck_meta_from(&body_obj, &list, &list_type);
    let plan = ImportCommit {
        fresh: &fresh,
        meta: &meta,
        by_name: &by_name,
        user_id: user.id,
        not_found: bulk.not_found as f64,
    };
    commit_imported_deck(&conn, &plan)
}

fn import_failed(status: StatusCode, message: &str, not_found: Value) -> Response {
    let mut m = Map::new();
    m.insert(
        "error".into(),
        Value::String(format!("Precon import failed: {message}")),
    );
    // `err.notFound || 0` — non-truthy (0/undefined/NaN) answers 0.
    m.insert(
        "notFound".into(),
        if truthy(&not_found) {
            not_found
        } else {
            Value::from(0)
        },
    );
    json_response(status, &m)
}

// small JS numeric helpers ---------------------------------------------------

/// `Number(v)` for JSON values (deck `count`/`number` arrive as JSON
/// scalars; strings use JS String→Number semantics).
pub(crate) fn js_number(v: &Value) -> Option<f64> {
    match v {
        Value::Null => Some(0.0), // Number(null) === 0
        Value::Bool(b) => Some(if *b { 1.0 } else { 0.0 }),
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let t = js_trim(s);
            if t.is_empty() {
                Some(0.0)
            } else {
                t.parse::<f64>().ok()
            }
        }
        Value::Array(a) if a.is_empty() => Some(0.0),
        _ => None, // undefined / {} / [1] → NaN
    }
}

/// `a + b` over row quantities: every value reaching the fold is a JSON
/// number (getPreconCardList guarantees `count`), non-numbers answer NaN and
/// poison the sum exactly like JS (JSON.stringify(NaN) === 'null').
fn js_num(v: Option<&Value>) -> f64 {
    match v {
        Some(v) => js_number(v).unwrap_or(f64::NAN),
        None => f64::NAN,
    }
}

pub(crate) fn num_out(v: f64) -> Value {
    if v.is_finite() && v.fract() == 0.0 && v.abs() < 9.007_199_254_740_992e15 {
        Value::from(v as i64)
    } else if v.is_finite() {
        serde_json::Number::from_f64(v).map_or(Value::Null, Value::Number)
    } else {
        Value::Null
    }
}

/// node-sqlite3 number binding: JS numbers with no fractional part bind as
/// INTEGER; only true fractions bind REAL.
fn int_or_f64(v: f64) -> Box<dyn rusqlite::ToSql> {
    if v.fract() == 0.0 && v.abs() < 9.007_199_254_740_992e15 {
        Box::new(v as i64)
    } else {
        Box::new(v)
    }
}

/// Re-issue the WHOLE untouched POST import to Node: same method, path,
/// headers (minus content-length, which the body re-derives) and JSON body.
/// Node replays auth against the shared DB and completes the import itself.
async fn forward_import(st: AppState, headers: &HeaderMap, body: &Value) -> Response {
    let mut rb = Request::builder()
        .method(Method::POST)
        .uri("/api/precons/import");
    for (k, v) in headers {
        if k != header::CONTENT_LENGTH {
            rb = rb.header(k, v);
        }
    }
    // Header names/values come from a parsed inbound request, so builder
    // rejection is unreachable in practice; surface it as the module's 500
    // rather than proxying a body-less request.
    let Ok(req) = rb.body(Body::from(body.to_string())) else {
        tracing::error!("precons import forward: request build failed");
        return internal_error();
    };
    crate::proxy(State(st), req).await
}
