use std::sync::{atomic::Ordering, Arc};

use axum::{http::StatusCode, response::Response};
use bytes::Bytes;

use crate::db::DbPool;
use crate::poison::LockExt;

use super::cache::{
    search_store_max_bytes, CatalogMeta, SearchCache, SearchEntry, SEARCH_STORE_MAX_BYTES_DEFAULT,
};
use super::handler::{probe_revision, respond_entry};
#[cfg(test)]
mod cache_budget_tests {
    use super::*;

    fn entry(rev: i64, body: &str) -> SearchEntry {
        let raw = Bytes::from(body.as_bytes().to_vec());
        SearchEntry {
            rev,
            raw,
            gz: Bytes::from(Vec::new()),
            etag: String::new(),
            total: None,
            source: "cache",
            x_source: true,
            catalog: None,
            stale: Arc::new(Vec::new()),
        }
    }

    fn budget_cache(max_bytes: u64) -> SearchCache {
        let c = SearchCache::new();
        c.max_bytes.store(max_bytes, Ordering::Relaxed);
        c
    }

    #[test]
    fn byte_budget_evicts_least_recently_served() {
        // Three ~1 KiB entries under a 2.5 KiB budget: the two oldest are
        // gone unless a serve refreshed them.
        let c = budget_cache(2560);
        let body = "x".repeat(1024);
        c.insert("a".into(), entry(1, &body));
        c.insert("b".into(), entry(1, &body));
        assert!(c.get("a", 1).is_some()); // refresh a -> b is now the LRU
        c.insert("c".into(), entry(1, &body));
        assert!(
            c.get("a", 1).is_some(),
            "recently-served entry must survive"
        );
        assert!(c.get("b", 1).is_none(), "LRU victim must be evicted");
        assert!(c.get("c", 1).is_some());
        let e = c.inner.guard();
        assert!(e.total_bytes <= 2560, "stored bytes must fit the budget");
        assert_eq!(e.bytes.values().sum::<u64>(), e.total_bytes);
    }

    #[test]
    fn superseded_generation_entries_are_pruned() {
        let c = budget_cache(u64::MAX);
        c.insert("a".into(), entry(1, "old generation"));
        c.insert("b".into(), entry(2, "new generation"));
        // get filters by exact rev even pre-pruning; post-pruning the dead
        // body must not count against the store at all.
        assert!(c.get("a", 1).is_none());
        let e = c.inner.guard();
        assert!(
            !e.entries.contains_key("a"),
            "dead-rev entry must be dropped"
        );
        assert!(
            !e.bytes.contains_key("a"),
            "dead-rev bytes must be uncounted"
        );
    }

    #[test]
    fn count_cap_still_clears_and_resets_counters() {
        let c = budget_cache(u64::MAX);
        for i in 0..66 {
            c.insert(format!("k{i}"), entry(1, "x"));
        }
        let e = c.inner.guard();
        assert_eq!(e.entries.len(), 1);
        assert_eq!(e.total_bytes, 1); // the single "x" body, counters reset on clear
    }

    #[test]
    fn default_budget_is_32_mib() {
        // Memory queue item 7 (MEMORY.md #10): pin the lowered budget —
        // `env_overrides_default_budget` only compares against the constant,
        // so it alone cannot catch a re-raise.
        assert_eq!(SEARCH_STORE_MAX_BYTES_DEFAULT, 32 << 20);
    }

    #[test]
    fn env_overrides_default_budget() {
        std::env::set_var("SCRYBOX_SEARCH_CACHE_MAX_MB", "7");
        assert_eq!(search_store_max_bytes(), 7 << 20);
        std::env::set_var("SCRYBOX_SEARCH_CACHE_MAX_MB", "garbage");
        assert_eq!(search_store_max_bytes(), SEARCH_STORE_MAX_BYTES_DEFAULT);
        std::env::remove_var("SCRYBOX_SEARCH_CACHE_MAX_MB");
    }

    fn trim_cache(threshold: u64) -> SearchCache {
        let c = SearchCache::new();
        c.trim_dirty_bytes.store(threshold, Ordering::Relaxed);
        c
    }

    #[test]
    fn big_eviction_arms_trim_small_ones_do_not() {
        // Budget eviction freeing >= the threshold arms the deferred trim;
        // eviction below it stays silent (allocator reuse is enough).
        let c = trim_cache(2000);
        let body = "x".repeat(1024);
        c.insert("a".into(), entry(1, &body));
        assert!(!c.take_trim(), "first insert frees nothing");
        c.insert("b".into(), entry(1, &body)); // fits the default budget, frees 0
        assert!(!c.take_trim(), "plain inserts free nothing");
        let c2 = trim_cache(2000);
        c2.max_bytes.store(1500, Ordering::Relaxed);
        c2.insert("a".into(), entry(1, &body));
        c2.insert("b".into(), entry(1, &body)); // evicts a (1024 freed < 2000)
        assert!(!c2.take_trim(), "small eviction must not arm trim");
        // Now cross the threshold: two 2 KiB entries, budget 3 KiB, and one
        // 4 KiB insert evicting both.
        let big = "y".repeat(2048);
        let c3 = trim_cache(2000);
        c3.max_bytes.store(3072, Ordering::Relaxed);
        c3.insert("a".into(), entry(1, &big));
        c3.insert("b".into(), entry(1, &big));
        assert!(c3.take_trim(), "two 2 KiB frees (4096) cross the threshold");
        assert!(!c3.take_trim(), "take_trim swaps the flag off");
    }

    #[test]
    fn generation_prune_arms_trim() {
        let c = trim_cache(2000);
        c.insert("a".into(), entry(1, &"x".repeat(4096)));
        assert!(!c.take_trim());
        c.insert("b".into(), entry(2, "new generation")); // prunes 4096 bytes
        assert!(c.take_trim(), "dead-generation prune >= threshold must arm");
    }

    #[test]
    fn count_cap_clear_arms_trim() {
        let c = trim_cache(2000);
        let body = "x".repeat(1024);
        for i in 0..65 {
            c.insert(format!("k{i}"), entry(1, &body));
        }
        assert!(!c.take_trim(), "no big drop while under the count cap");
        c.insert("cap".into(), entry(1, &body)); // 66th sees len>64 -> clears the store
        assert!(
            c.take_trim(),
            "count-cap clear frees the store -> arms trim"
        );
    }
}

#[cfg(test)]
mod poison_m2 {
    //! REVIEW-errors-maint M2 (lane-A remainder): search-store lock sites go
    //! through `crate::poison::LockExt` — one panic under the guard must not
    //! poison every later get/insert (see poison.rs module docs).
    use super::*;
    use std::panic::{catch_unwind, AssertUnwindSafe};

    fn entry(rev: i64, body: &str) -> SearchEntry {
        SearchEntry {
            rev,
            raw: Bytes::from(body.as_bytes().to_vec()),
            gz: Bytes::from(Vec::new()),
            etag: String::new(),
            total: None,
            source: "cache",
            x_source: true,
            catalog: None,
            stale: Arc::new(Vec::new()),
        }
    }

    #[test]
    fn poisoned_store_still_serves_and_stores() {
        let c = SearchCache::new();
        c.insert("a".into(), entry(1, "body-A"));
        let poisoned = catch_unwind(AssertUnwindSafe(|| {
            std::thread::scope(|s| {
                s.spawn(|| {
                    let _g = c.inner.lock().unwrap();
                    panic!("simulated panic under the search store guard");
                });
            });
        }));
        assert!(
            poisoned.is_err(),
            "precondition: the poisoning thread must panic"
        );
        // Pre-fix (`.lock().unwrap()`) BOTH of these panicked with "mutex is poisoned".
        assert!(
            c.get("a", 1).is_some(),
            "reads must survive a poisoned store"
        );
        c.insert("b".into(), entry(1, "body-B"));
        assert!(
            c.get("b", 1).is_some(),
            "writes must survive a poisoned store"
        );
    }
}

#[cfg(test)]
mod headers_l2 {
    //! REVIEW-errors-maint L2 (lane-A): `respond_entry` binds the four
    //! catalog-derived header values through `HeaderValue::from_str(..).ok()`.
    //! Pre-fix these were `.unwrap()` — a control character in any of them
    //! panicked the search hot path. Red before the fix (the poisoning
    //! values panic the handler); green after (header skipped, response
    //! intact). Valid values must still produce the full header set — the
    //! parity-relevant control.
    use super::*;

    fn entry_with_catalog(
        snapshot: &str,
        total: Option<&str>,
        upstream: Option<&str>,
    ) -> SearchEntry {
        SearchEntry {
            rev: 1,
            raw: Bytes::from_static(br#"{"cards":[]}"#),
            gz: Bytes::from_static(br""),
            etag: "W/\"l2\"".to_string(),
            total: None,
            source: "sidecar",
            x_source: true,
            catalog: Some(CatalogMeta {
                total: total.map(str::to_string),
                complete: true,
                upstream_total: upstream.map(str::to_string),
                status: "hit",
                snapshot: snapshot.to_string(),
            }),
            stale: Arc::new(Vec::new()),
        }
    }

    fn serve(e: SearchEntry) -> Response {
        respond_entry(&Arc::new(e), None, None, None)
    }

    #[test]
    fn valid_catalog_values_serve_the_full_header_set() {
        let r = serve(entry_with_catalog(
            "snap-2026-11-13",
            Some("123"),
            Some("456"),
        ));
        assert_eq!(r.status(), StatusCode::OK);
        let h = r.headers();
        assert_eq!(
            h.get("x-catalog-snapshot").and_then(|v| v.to_str().ok()),
            Some("snap-2026-11-13")
        );
        assert_eq!(
            h.get("x-total-count").and_then(|v| v.to_str().ok()),
            Some("123")
        );
        assert_eq!(
            h.get("x-catalog-upstream-total")
                .and_then(|v| v.to_str().ok()),
            Some("456")
        );
        assert_eq!(
            h.get("x-source").and_then(|v| v.to_str().ok()),
            Some("sidecar")
        );
        assert_eq!(
            h.get("x-catalog-cache").and_then(|v| v.to_str().ok()),
            Some("hit")
        );
    }

    #[test]
    fn control_char_in_snapshot_skips_the_header_instead_of_panicking() {
        let r = serve(entry_with_catalog("snap\nX-Evil: 1", None, None));
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            r.headers().get("x-catalog-snapshot").is_none(),
            "invalid snapshot must skip the header, not panic"
        );
        // The rest of the contract survives.
        assert_eq!(
            r.headers()
                .get("x-catalog-cache")
                .and_then(|v| v.to_str().ok()),
            Some("hit")
        );
    }

    #[test]
    fn control_char_in_total_and_upstream_skips_only_their_headers() {
        let r = serve(entry_with_catalog("ok", Some("1 2\n"), Some("x\r\n")));
        assert_eq!(r.status(), StatusCode::OK);
        let h = r.headers();
        assert!(
            h.get("x-total-count").is_none(),
            "invalid c.total must skip the header"
        );
        assert!(
            h.get("x-catalog-upstream-total").is_none(),
            "invalid upstream_total must skip the header"
        );
        assert_eq!(
            h.get("x-catalog-snapshot").and_then(|v| v.to_str().ok()),
            Some("ok")
        );
    }

    #[test]
    fn control_char_in_source_skips_x_source_only() {
        let mut e = entry_with_catalog("ok", None, None);
        e.source = "bad\nvalue";
        let r = serve(e);
        assert_eq!(r.status(), StatusCode::OK);
        assert!(
            r.headers().get("x-source").is_none(),
            "invalid source must skip x-source, not panic"
        );
        assert_eq!(
            r.headers()
                .get("x-catalog-snapshot")
                .and_then(|v| v.to_str().ok()),
            Some("ok")
        );
    }
}

/// M5 (iter-13 bench-freeze forensics): the per-request revision reads of
/// `handle`/`serve_owned`/`serve_collq`/post-write stamps used to be an
/// inline `pool.get()` on the runtime worker. The POOLDIAG capture from the
/// frozen `ALL_mixed` run shows exactly that stack (`search::handle` parked
/// at `live=8/live_max=8` on the live-cap Condvar). This pin reproduces the
/// shape: one live slot, already held, single runtime worker.
#[cfg(test)]
mod revision_probe_park_tests {
    use super::*;
    use crate::db::PoolConfig;
    use rusqlite::Connection;
    use std::sync::Arc;

    #[test]
    fn probe_revision_never_parks_a_runtime_worker() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("probe-rev.db");
        // DbPool opens READ_WRITE without CREATE — the file must exist.
        Connection::open(&path).unwrap();
        let pool = Arc::new(
            DbPool::open_with(
                &path,
                PoolConfig {
                    max: 1,
                    cache_kb: 2048,
                    mmap_kb: 0,
                    live_max: 1,
                },
            )
            .unwrap(),
        );
        {
            let c = pool.get().unwrap();
            c.execute_batch(
                "CREATE TABLE collection_read_revision (id INTEGER PRIMARY KEY, revision INTEGER);
                 INSERT INTO collection_read_revision VALUES (1, 7);",
            )
            .unwrap();
        }
        // Occupy the only live slot: idle empty, live == live_max. Any
        // further get() parks its calling thread on the live-cap Condvar.
        let held = pool.get_owned().unwrap();
        std::thread::spawn(move || {
            // Release at 1.2 s so a RED run FAILS (the parked worker wakes,
            // the runtime joins) instead of deadlocking the test binary.
            std::thread::sleep(std::time::Duration::from_millis(1200));
            drop(held);
        });

        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let p1 = Arc::clone(&pool);
        let probe = rt.spawn(async move { probe_revision(&p1).await });
        let beat = rt.spawn(async {
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
        });
        // Drive from a NON-worker thread: if the probe parked the sole
        // worker, the 150 ms heartbeat can never fire. (Build the timeout
        // futures INSIDE block_on — tokio::time::timeout registers its
        // timer at construction and panics outside the runtime context.)
        rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_millis(400), beat)
                .await
                .expect("probe_revision parked the runtime worker (heartbeat starved)")
                .expect("heartbeat task failed to join");
        });
        let rev = rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), probe)
                .await
                .expect("probe_revision never completed after the cap released")
                .unwrap()
        });
        assert_eq!(
            rev,
            Some(7),
            "revision must read through the async checkout"
        );
    }
}
