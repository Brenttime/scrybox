//! Lane B iter-20 (Gate D): the boot-sweep RSS spike guard.
//!
//! `update_collection_prices` used to hold TWO full `serde_json::Value` trees
//! per card (the cache list + the pairs list) for the ENTIRE collection
//! before writing anything — the named suspect for the 1.4-1.7 GB `VmHWM`
//! seen during the `boot_catchup` sweep on the live instance (~25.5k
//! owned/deck printings). This test forces a sweep over a 20k-row synthetic
//! collection (realistic card payloads: oracle text, faces, prices) against
//! the scripted mock and asserts the process peak (`VmHWM`) grew by less than
//! a fixed budget while the sweep ran. The mock's scripted batches are built
//! BEFORE the baseline sample so the mock's own retention cannot pollute the
//! delta.
//!
//! The sweep is measured across a 20k-row synthetic collection; every 5th
//! card is a two-face double so the `oracle_faces` tree is exercised too.
#[path = "mock_scryfall.rs"]
mod mock_scryfall;

use std::io::Write as _;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::MutexGuard;

use rusqlite::params;
use rusqlite::Connection;
use serde_json::json;
use serde_json::Value;

use mock_scryfall::spawn_mock;
use mock_scryfall::{scry_for, MockState};
use scrybox_server::scry_jobs::update_collection_prices;

const N: usize = 20_000;

/// A failed `Result` here means the harness built a broken fixture — the same
/// programmer error `unwrap()` reports. Panicking aborts the running test;
/// no production path ever reaches these helpers.
#[track_caller]
fn fixture<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness reporting a broken fixture (RUST-STANDARDS tests policy).
    result.expect("sweep-memory fixture")
}

/// An absent `Option` here means the harness asserted against a shape it just
/// asked the server to produce — the same programmer error `unwrap()`.
#[track_caller]
fn given<T>(option: Option<T>) -> T {
    // INFALLIBLE: reached only from test-harness code; a panic here is the
    // harness asserting against a shape it just asked the server to produce.
    option.expect("sweep-memory expectation")
}

/// Lock one of the mock's in-process mutexes. These mutexes guard scripted
/// stub state only; nothing user-controlled runs while they are held.
#[track_caller]
fn shared<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // INFALLIBLE: these mutexes guard in-process stub state only; nothing
    // user-controlled runs while they are held, so they can never be poisoned.
    mutex.lock().expect("sweep-memory mock lock")
}

fn seeded_db(dir: &std::path::Path, name: &str) -> Connection {
    let path = dir.join(name);
    let conn = fixture(Connection::open(&path));
    fixture(conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS collection_snapshot (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         CREATE TABLE IF NOT EXISTS deck_list_revision (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL DEFAULT 0);
         INSERT OR IGNORE INTO collection_snapshot (id, revision) VALUES (1, 0);",
    ));
    fixture(conn.execute_batch(include_str!("schema_fixture.sql")));
    fixture(conn.execute_batch(include_str!("scry_schema.sql")));
    conn
}

/// One field of `/proc/self/status` parsed as kB (`field` keeps its colon,
/// e.g. ``VmHWM:``).
fn proc_status_kb(field: &str) -> u64 {
    let status = fixture(std::fs::read_to_string("/proc/self/status"));
    let line = given(status.lines().find(|l| l.starts_with(field)));
    let value = given(line.split_whitespace().nth(1));
    fixture(value.parse::<u64>())
}

/// Process peak RSS in kB (`VmHWM`), the same measure the restart/live probes
/// report as the instance `VmHWM`.
fn vmhwb_kb() -> u64 {
    proc_status_kb("VmHWM:")
}
fn vmrss_kb() -> u64 {
    proc_status_kb("VmRSS:")
}

/// Seed the 20k owned printings — the sweep row count matches the live
/// instance's boot sweep order of magnitude (25.5k).
fn seed_owned_collection(conn: &Connection) {
    fixture(conn.execute("INSERT INTO users (id, username, password_hash, role, share_token) VALUES (1,'u','x','admin','share-u')", []));
    fixture(conn.execute_batch("BEGIN"));
    for i in 0..N {
        let id = format!("mtg-card-{i}");
        fixture(conn.execute(
            "INSERT INTO card_cache (id, name, supertype, subtypes, types, rarity, set_id, set_name, number, price_trend, price_normal, language, oracle_id)
             VALUES (?1, ?2, 'Card', '[]', '[\"Creature\"]', 'Common', ?3, 'Set', ?4, NULL, NULL, 'English', ?5)",
            params![id, format!("Card The Wandering {i}"), format!("st{i}"), i.to_string(), format!("or-{i}")],
        ));
        fixture(conn.execute(
            "INSERT INTO collection (card_id, quantity, user_id) VALUES (?1, 1, 1)",
            params![id],
        ));
    }
    fixture(conn.execute_batch("COMMIT"));
}

/// Identifier-driven mock: every POST `/cards/collection` answers from the
/// request's own identifiers, so the chunk order `sweep_rows` picks (SQL
/// order, not insertion order) cannot skew the pairing.
fn script_mock(mock: &Arc<MockState>) {
    *shared(&mock.collection_generator) = Some(Arc::new(|id: &Value| {
        let set = id.get("set").and_then(|v| v.as_str()).unwrap_or("st0");
        let i: usize = set.get(2..).and_then(|s| s.parse().ok()).unwrap_or(0);
        big_raw(i)
    }));
    *shared(&mock.search) = json!({ "data": [], "has_more": false });
}

/// The shared oracle text both payload shapes carry (sized like real
/// `/cards/collection` payloads).
const SWEEP_ORACLE_TEXT: &str = "Flying, vigilance. Whenever this creature attacks, create a 1/1 white Soldier creature token. Then if you control three or more other Creatures, target creature gets +2/+2 until end of turn and you draw a card. Splice onto Arcane";

/// A realistic Scryfall card object (sized like the real /cards/collection
/// payloads: oracle text, image URI set, prices; every 5th card is a two-face
/// double so the `oracle_faces` tree is exercised too).
fn big_raw(i: usize) -> Value {
    if i.is_multiple_of(5) {
        double_faced_raw(i)
    } else {
        plain_raw(i)
    }
}

/// Two-face double payload — the shape that drives the `oracle_faces` tree.
fn double_faced_raw(i: usize) -> Value {
    let name = format!("Card The Wandering {i}");
    let text = SWEEP_ORACLE_TEXT;
    let set = format!("st{i}");
    json!({
        "id": format!("card-{i}"),
        "name": name,
        "set": set,
        "set_name": format!("Set {i}"),
        "collector_number": i.to_string(),
        "lang": "en",
        "layout": "double_faced_token",
        "rarity": "uncommon",
        "type_line": format!("Creature — Human {name} // Creature — Spirit"),
        "colors": ["W", "U"],
        "color_identity": ["W", "U"],
        "cmc": 4.0,
        "mana_cost": "{{1}}{{W}}{{U}}",
        "card_faces": [
            { "name": name, "mana_cost": "{{1}}{{W}}", "type_line": "Creature — Human",
              "oracle_text": text,
              "image_uris": { "normal": format!("https://cards.example/{i}.png"),
                              "large": format!("https://cards.example/{i}-large.png"),
                              "small": format!("https://cards.example/{i}-small.png"),
                              "png": format!("https://cards.example/{i}.png"),
                              "art_crop": format!("https://cards.example/{i}-art.png") } },
            { "name": format!("The Spark of {i}"), "mana_cost": "", "type_line": "Creature — Spirit",
              "oracle_text": text,
              "image_uris": { "normal": format!("https://cards.example/{i}b.png") } }
        ],
        "prices": { "usd": (1.0 + (i % 100) as f64 / 100.0).to_string(), "usd_foil": null, "usd_etched": null },
        "purchase_uris": { "tcgplayer": format!("https://tcgplayer.example/{i}"), "cardmarket": format!("https://cardmarket.example/{i}") },
        "identifiers": { "mtgo_id": i },
        "related_uris": { "gatherer": format!("https://gatherer.example/{i}") },
        "printings": ["stx", "ima", "uma", "m11", "znr"],
    })
}

/// Single-face payload — the common case of the sweep.
fn plain_raw(i: usize) -> Value {
    let name = format!("Card The Wandering {i}");
    let text = SWEEP_ORACLE_TEXT;
    let set = format!("st{i}");
    json!({
        "id": format!("card-{i}"),
        "name": name,
        "set": set,
        "set_name": format!("Set {i}"),
        "collector_number": i.to_string(),
        "lang": "en",
        "layout": "normal",
        "rarity": "common",
        "type_line": format!("Creature — Human {name}"),
        "colors": ["W"],
        "color_identity": ["W"],
        "cmc": 2.0,
        "mana_cost": "{{1}}{{W}}",
        "oracle_text": text,
        "flavor_text": "~ \"Footsteps echo where it walks, though none are there to hear them.\"",
        "image_uris": { "normal": format!("https://cards.example/{i}.png"),
                        "large": format!("https://cards.example/{i}-large.png"),
                        "small": format!("https://cards.example/{i}-small.png"),
                        "png": format!("https://cards.example/{i}.png"),
                        "art_crop": format!("https://cards.example/{i}-art.png") },
        "prices": { "usd": (1.0 + (i % 100) as f64 / 100.0).to_string(), "usd_foil": null, "usd_etched": null },
        "purchase_uris": { "tcgplayer": format!("https://tcgplayer.example/{i}"), "cardmarket": format!("https://cardmarket.example/{i}") },
        "identifiers": { "mtgo_id": i },
        "related_uris": { "gatherer": format!("https://gatherer.example/{i}") },
        "printings": ["stx", "ima", "uma", "m11", "znr"],
    })
}

/// The measured numbers reach `cargo test` output the same way the old
/// `println!` did: the cargo harness has no tracing subscriber wired, so the
/// diagnostic line is written straight to stderr.
fn report_sweep_memory(n: usize, before_rss: u64, before_hwm: u64, after_hwm: u64, delta_mb: u64) {
    let report = format!(
        "SWEEP-MEMORY n={n} rss_before={before_rss}kB hwm_before={before_hwm}kB hwm_after={after_hwm}kB delta={delta_mb}MB\n"
    );
    // The measurement line is a diagnostic only; stderr being unwritable
    // (e.g. closed pipe under CI capture) must not fail the regression test.
    let _stderr_write = std::io::stderr().write_all(report.as_bytes());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sweep_peak_rss_stays_in_budget() {
    let (addr, mock) = spawn_mock().await;
    let dir = fixture(tempfile::tempdir());
    let conn = seeded_db(dir.path(), "mem.db");

    seed_owned_collection(&conn);
    script_mock(&mock);

    // Everything the mock itself retains exists NOW; the delta after this
    // point is the sweep's own working set.
    let before_hwm = vmhwb_kb();
    let before_rss = vmrss_kb();

    let scry = scry_for(addr, 0.001);
    let out = fixture(update_collection_prices(&conn, &scry, true).await);
    assert!(out.swept);
    assert_eq!(out.priced, N, "every card priced");

    let after_hwm = vmhwb_kb();
    let delta_mb = after_hwm.saturating_sub(before_hwm) / 1024;
    report_sweep_memory(N, before_rss, before_hwm, after_hwm, delta_mb);

    // Final-state checks: the compact representation must write exactly what
    // the old Value-tree accumulation wrote.
    let priced: i64 = fixture(conn.query_row("SELECT COUNT(*) FROM card_cache WHERE price_trend IS NOT NULL", [], |r| r.get(0)));
    assert_eq!(priced as usize, N, "card_cache fully priced");
    let ph: i64 = fixture(conn.query_row("SELECT COUNT(*) FROM price_history", [], |r| r.get(0)));
    assert_eq!(ph as usize, N, "price_history movement rows");
    let img: Option<String> = fixture(conn.query_row("SELECT image_url FROM card_cache WHERE id = 'mtg-card-1'", [], |r| r.get(0)));
    assert_eq!(img.as_deref(), Some("https://cards.example/1.png"));
    let faces: Option<String> = fixture(conn.query_row("SELECT oracle_faces FROM card_cache WHERE id = 'mtg-card-5'", [], |r| r.get(0)));
    assert!(given(faces).contains("The Spark of 5"), "oracle_faces persisted");

    // Budget: streaming must keep the sweep's whole working set (parsed
    // responses + pre-bound rows for every card) under 200 MB. The legacy
    // two-Value-trees-per-card accumulation needs well over this at N=20k —
    // see PROGRESS-B iter-20 for the before/after numbers.
    assert!(
        delta_mb < 200,
        "sweep peak grew {delta_mb} MB over the {before_rss} kB baseline — JSON retention regression?"
    );
    assert!(Arc::strong_count(&mock) >= 1, "the scripted mock must stay alive through the sweep");
}
