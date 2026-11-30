use axum::extract::Query;
use axum::extract::Request;
use axum::http::HeaderMap;
use axum::http::HeaderName;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::any;
use axum::Router;
use serde_json::json;
use serde_json::Value;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::Mutex;

/// Fake Node: echoes so proxy-fallback assertions can see the hop happened.
pub(crate) async fn spawn_fake_node() -> SocketAddr {
    let echo = any(|req: Request| async move {
        let (parts, body) = req.into_parts();
        let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
        let mut out = HeaderMap::new();
        out.insert(
            HeaderName::from_static("x-node"),
            HeaderValue::from_static("1"),
        );
        out.insert(
            HeaderName::from_static("x-source"),
            HeaderValue::from_static("live"),
        );
        (
            StatusCode::OK,
            out,
            axum::Json(json!({
                "pq": parts.uri.path_and_query().unwrap().as_str(),
                "body": String::from_utf8_lossy(&body),
            })),
        )
            .into_response()
    });
    let health =
        axum::routing::get(|| async { (StatusCode::OK, axum::Json(json!({"status":"ok"}))) });
    let r = Router::new().route("/api/health", health).fallback(echo);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    addr
}

/// Scryfall-shaped raw card (what the sidecar serves: no `prices`, no `lang`,
/// no `supertype` — the normalizeCard null-paths are the point).
pub(crate) fn raw_card(id: &str, name: &str, collector: &str, n: i64) -> Value {
    json!({
        "object": "card", "id": id, "oracle_id": format!("or-{id}"), "layout": "normal",
        "name": name, "manaid": null, "cmc": n, "colors": ["G"], "color_identity": ["G"],
        "keywords": ["Reach"], "type_line": "Legendary Creature — Spirit",
        "oracle_text": "Reach\nModified creatures you control have trample.",
        "power": "3", "toughness": "3", "mana_cost": "{2}{G}", "collector_number": collector,
        "released_at": "2022-02-18", "rarity": "mythic", "set": "neo", "set_name": "Kamigawa: Neon Dynasty",
        "image_uris": {"small": "https://x/small.jpg", "normal": "https://x/normal.jpg", "large": "https://x/large.jpg"},
        "scryfall_uri": "https://scryfall/card",
    })
}

/// (total, page-size) the fake sidecar serves per query family; `None` is
/// the empty-list default.
fn fake_sidecar_totals(q: &str) -> Option<(u64, u64)> {
    if q.starts_with("Kodama of the West Tree") {
        Some((7, 7))
    } else if q.starts_with("Kodama unique") {
        Some((41, 41)) // the real sidecar's total for the first-word fallback
    } else if q.starts_with("Elvish Mystic") {
        Some((200, 75))
    } else if q.starts_with("sol ring")
        || q.starts_with("t:creature c:g")
        || q.starts_with("t:Creature c:G")
    {
        // collection walk (4 unique:cards printings of one name) and the
        // operator-conjunction walk (green printings of an owned name).
        Some((4, 4))
    } else if q.starts_with("fire // ice") || q.starts_with("dfcwalk") {
        // one DFC — the walk must add full + both faces; dfcwalk reaches the
        // same card via a gated name query.
        Some((1, 1))
    } else {
        None
    }
}

/// The card name the fake sidecar echoes for a query family.
fn fake_sidecar_name(q: &str) -> String {
    if q.starts_with("sol ring")
        || q.starts_with("t:Creature c:G")
        || q.starts_with("t:creature c:g")
    {
        "Sol Ring".to_string()
    } else if q.starts_with("fire // ice") || q.starts_with("dfcwalk") {
        "Fire // Ice".to_string()
    } else {
        q.split_whitespace().next().unwrap_or("Card").to_string()
    }
}

/// Fake scryfall-local. Pages at 75 like the real sidecar (the walk's
/// 175-window math must ride whatever the sidecar does). Every received
/// (q, page) pair is recorded for the pagination assertions.
pub(crate) async fn spawn_fake_sidecar() -> (String, Arc<Mutex<Vec<(String, i64)>>>) {
    let seen: Arc<Mutex<Vec<(String, i64)>>> = Arc::new(Mutex::new(vec![]));
    let seen2 = Arc::clone(&seen);
    let search = axum::routing::get(
        move |Query(params): Query<std::collections::HashMap<String, String>>| {
            let seen = Arc::clone(&seen2);
            async move {
                let q = params.get("q").cloned().unwrap_or_default();
                let page: i64 = params.get("page").and_then(|p| p.parse().ok()).unwrap_or(1);
                seen.lock().unwrap().push((q.clone(), page));
                if q.contains("boom") {
                    return (StatusCode::INTERNAL_SERVER_ERROR, "").into_response();
                } else if q.contains("invalidq") {
                    // The engine's own syntax verdict → INVALID_QUERY 400, uncached.
                    return (StatusCode::UNPROCESSABLE_ENTITY, "").into_response();
                } else if q.contains("nomatch") {
                    // Scryfall "no cards found" family — tryQuery's 404/422 catch.
                    return (StatusCode::NOT_FOUND, "").into_response();
                }
                let (total, size) = fake_sidecar_totals(&q).unwrap_or((0, 0));
                let start = (page as u64 - 1) * size;
                let n = total.saturating_sub(start).min(size);
                let cards: Vec<Value> = (0..n)
                    .map(|i| {
                        let idx = start + i;
                        raw_card(
                            &format!("sid-{q}-p{page}-{i}"),
                            &fake_sidecar_name(&q),
                            &format!("{}", idx + 1),
                            (idx % 8) as i64,
                        )
                    })
                    .collect();
                let has_more = start + n < total;
                axum::Json(json!({
                    "object": "list", "type": "card", "context": "search",
                    "data": cards, "cards": cards, "total_cards": total, "total": total,
                    "page": page, "page_size": size, "per_page": size, "offset": start,
                    "has_more": has_more,
                }))
                .into_response()
            }
        },
    );
    let r = Router::new().route("/cards/search", search);
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(l, r).await.unwrap() });
    (format!("http://{addr}"), seen)
}
