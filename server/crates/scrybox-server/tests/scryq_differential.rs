//! Differential test: `local-scryfall`'s parser + `scryq`'s AST transforms against
//! NODE's own parser + SQL compiler (shared/scryfallQuery.js,
//! backend/src/utils/rawQuerySql.js). Expectations come from running Node
//! over the same fixture DB (`node tests/fixtures/scryq_gen.js`); this test
//! needs no Node at runtime.
//!
//! Per query: syntax-error verdict, `analyze()` mode/printing, the oracle-tag
//! local-leg gate, `toScryfall` (full + directive-stripped walk base), and —
//! for every query a SQL leg can answer — the exact owned rows (entry ids,
//! in order) + COUNT of `compileCollectionQuery` for two users × `eligibleOnly`,
//! a LIMIT/OFFSET window, and `compileRawQuery`'s card ids for two languages.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy; clippy allow-*-in-tests does not reach helpers)"
)]

use rusqlite::{params_from_iter, Connection};
use scrybox_server::scryq;
use serde_json::Value;

fn db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(include_str!("fixtures/scryq_fixture.sql"))
        .unwrap();
    conn
}

fn ids(conn: &Connection, sql: &str, binds: &[rusqlite::types::Value]) -> Vec<Value> {
    let mut stmt = conn.prepare(sql).unwrap();
    let mut rows = stmt.query(params_from_iter(binds.iter())).unwrap();
    let mut out = Vec::new();
    while let Some(row) = rows.next().unwrap() {
        let cell: rusqlite::types::Value = row.get(0).unwrap();
        out.push(match cell {
            rusqlite::types::Value::Integer(i) => Value::from(i),
            rusqlite::types::Value::Text(s) => Value::from(s),
            other => panic!("unexpected id {other:?}"),
        });
    }
    out
}

fn count(conn: &Connection, sql: &str, binds: &[rusqlite::types::Value]) -> i64 {
    conn.query_row(sql, params_from_iter(binds.iter()), |row| row.get(0))
        .unwrap()
}

/// Collects per-query divergence lines in the Node-comparison format
/// `"<query>: <what>: rust=<got> node=<want>"`.
struct Recorder<'a> {
    query: &'a str,
    failures: &'a mut Vec<String>,
}

impl Recorder<'_> {
    /// Records a divergence. Callers that compare on a non-string type
    /// pre-compare and only call this on mismatch (preserving the original
    /// `&str == Value` / `bool == bool` semantics).
    fn fail(&mut self, what: &str, got: &str, want: &str) {
        self.failures
            .push(format!("{:?}: {what}: rust={got} node={want}", self.query));
    }

    /// Records a divergence when the rendered values differ.
    fn check(&mut self, what: &str, got: &str, want: &str) {
        if got != want {
            self.fail(what, got, want);
        }
    }
}

#[test]
fn scryq_matches_node_on_corpus() {
    let corpus: Vec<Value> =
        serde_json::from_str(include_str!("fixtures/scryq_expected.json")).unwrap();
    assert!(corpus.len() >= 150, "corpus too small: {}", corpus.len());
    let conn = db();
    let mut failures: Vec<String> = Vec::new();
    let mut sql_checked = 0;
    for record in &corpus {
        sql_checked += check_query(&conn, record, &mut failures);
    }
    assert!(
        sql_checked >= 150,
        "too few SQL-checked queries: {sql_checked}"
    );
    assert!(
        failures.is_empty(),
        "{} divergences:\n{}",
        failures.len(),
        failures.join("\n")
    );
}

/// Runs one corpus record through the parse verdict, the analyze-shape
/// checks, and every SQL leg. Returns 1 when a collection leg was checked
/// (the corpus-wide SQL floor counts those records).
fn check_query(conn: &Connection, record: &Value, failures: &mut Vec<String>) -> usize {
    let query = record["q"].as_str().unwrap();
    let mut log = Recorder { query, failures };
    let parsed = scryq::analyze(query);
    let want_err = record["error"].as_bool().unwrap();
    if parsed.is_err() != want_err {
        log.fail(
            "syntax error",
            &format!("{:?}", parsed.as_ref().err()),
            &want_err.to_string(),
        );
        return 0;
    }
    let Ok(analysis) = parsed else { return 0 };
    check_shape(record, &analysis, &mut log);
    let Some(coll) = record.get("collection") else {
        return 0;
    };
    check_collection_legs(conn, &analysis, coll, &mut log);
    check_window_leg(conn, &analysis, &record["window"], &mut log);
    check_raw_legs(conn, &analysis, &record["raw"], &mut log);
    1
}

/// `analyze()` verdicts: mode/printing, the local-leg gate, and both
/// toScryfall walks.
fn check_shape(record: &Value, analysis: &scryq::Analysis, log: &mut Recorder<'_>) {
    let mode = if analysis.local { "local" } else { "catalog" };
    if mode != record["mode"] {
        log.fail("mode", mode, &record["mode"].to_string());
    }
    log.check(
        "printing",
        &analysis.printing.to_string(),
        &record["printing"].to_string(),
    );
    let supports_local = scryq::supports_local_collection_query(analysis);
    log.check(
        "supportsLocal",
        &supports_local.to_string(),
        &record["supportsLocal"].to_string(),
    );
    let to_scryfall = scryq::to_scryfall(&analysis.ast);
    if to_scryfall != record["toScryfall"] {
        log.fail(
            "toScryfall",
            &to_scryfall,
            &record["toScryfall"].to_string(),
        );
    }
    let walk_base = scryq::strip_directives(&analysis.ast).map(|node| scryq::to_scryfall(&node));
    let want_walk_base = record["walkBase"].as_str().map(ToString::to_string);
    log.check(
        "walkBase",
        &format!("{walk_base:?}"),
        &format!("{want_walk_base:?}"),
    );
}

/// compileCollectionQuery rows + COUNT for two users × eligibleOnly.
fn check_collection_legs(
    conn: &Connection,
    analysis: &scryq::Analysis,
    coll: &Value,
    log: &mut Recorder<'_>,
) {
    for user_id in [1i64, 2] {
        for eligible_only in [false, true] {
            let key = format!("{user_id}:{}", i32::from(eligible_only));
            let (sql, binds, count_sql, count_binds) =
                scryq::compile_collection_query(&analysis.ast, user_id, None, eligible_only)
                    .unwrap();
            let rows = ids(conn, &sql, &binds);
            let row_count = count(conn, &count_sql, &count_binds);
            if Value::from(rows.clone()) != coll[&key]["rows"] {
                log.fail(
                    &format!("collection rows {key}"),
                    &format!("{rows:?}"),
                    &coll[&key]["rows"].to_string(),
                );
            }
            if row_count != coll[&key]["n"].as_i64().unwrap() {
                log.fail(
                    &format!("collection count {key}"),
                    &row_count.to_string(),
                    &coll[&key]["n"].to_string(),
                );
            }
        }
    }
}

/// The LIMIT/OFFSET window leg (user 1, offset 3, limit 2, unfiltered).
fn check_window_leg(
    conn: &Connection,
    analysis: &scryq::Analysis,
    want: &Value,
    log: &mut Recorder<'_>,
) {
    let (sql, binds, _, _) =
        scryq::compile_collection_query(&analysis.ast, 1, Some((3, 2)), false).unwrap();
    let window = ids(conn, &sql, &binds);
    if Value::from(window.clone()) != *want {
        log.fail("window", &format!("{window:?}"), &want.to_string());
    }
}

/// compileRawQuery card ids + COUNT for two languages.
fn check_raw_legs(
    conn: &Connection,
    analysis: &scryq::Analysis,
    raw: &Value,
    log: &mut Recorder<'_>,
) {
    for lang in ["English", "Japanese"] {
        let (sql, binds, count_sql, count_binds) =
            scryq::compile_raw_query(&analysis.ast, lang, 1000, 0).unwrap();
        let rows = ids(conn, &sql, &binds);
        let row_count = count(conn, &count_sql, &count_binds);
        if Value::from(rows.clone()) != raw[lang]["rows"] {
            log.fail(
                &format!("raw rows {lang}"),
                &format!("{rows:?}"),
                &raw[lang]["rows"].to_string(),
            );
        }
        if row_count != raw[lang]["n"].as_i64().unwrap() {
            log.fail(
                &format!("raw count {lang}"),
                &row_count.to_string(),
                &raw[lang]["n"].to_string(),
            );
        }
    }
}
