//! Iter-16 store RSS hygiene: superseded-generation bodies are dropped
//! on the next put, stored bytes are held under a byte budget by
//! least-recently-served eviction, and a big drop arms the deferred
//! `malloc_trim` for the refresher tick.

use super::*;

fn params(offset: i64) -> CollectionParams {
    CollectionParams {
        user_id: 1,
        is_trade: None,
        card_id: None,
        paginated: true,
        limit: 100,
        offset,
        alloc: false,
        count_zero: false,
        qs: String::new(),
    }
}

#[test]
fn default_budget_is_64_mib_and_env_tunable() {
    // Memory queue item 7 (MEMORY.md #10): the 256 MiB default was a
    // runaway stop, not a target — Gate D attribution never used more
    // than a fraction of it while it doubled the worst-case retained
    // store. Pin the lowered value so a silent re-raise is a test
    // failure, not a slow ratchet.
    assert_eq!(STORE_MAX_BYTES_DEFAULT, 64 << 20);
    std::env::set_var("SCRYBOX_COLLECTION_CACHE_MAX_MB", "5");
    assert_eq!(store_max_bytes(), 5 << 20);
    std::env::set_var("SCRYBOX_COLLECTION_CACHE_MAX_MB", "garbage");
    assert_eq!(store_max_bytes(), STORE_MAX_BYTES_DEFAULT);
    std::env::remove_var("SCRYBOX_COLLECTION_CACHE_MAX_MB");
}

#[test]
fn superseded_generation_bodies_are_dropped() {
    let cache = CollectionCache::new();
    // Two bodies from generation 1.
    cache.put(
        &params(0).cache_key(),
        1,
        vec![1u8; 1000],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    cache.put(
        &params(100).cache_key(),
        1,
        vec![2u8; 1000],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert_eq!(cache.inner.guard().entries.len(), 2);
    // A generation-2 body lands: the generation-1 bodies are dead weight
    // (get filters by exact rev) and must be dropped, not just shadowed.
    cache.put(
        &params(200).cache_key(),
        2,
        vec![3u8; 32],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    let inner = cache.inner.guard();
    assert_eq!(
        inner.entries.len(),
        1,
        "superseded-generation bodies must be dropped"
    );
    assert_eq!(inner.entries.values().next().unwrap().rev, 2);
}

#[test]
fn late_stale_put_does_not_resurrect_old_generation() {
    let cache = CollectionCache::new();
    cache.put(
        &params(0).cache_key(),
        2,
        vec![1u8; 64],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    // A slow generation-1 build lands after generation 2 settled: its
    // body is served to its own requester (returned Arc) but never
    // stored.
    let stale = cache.put(
        &params(100).cache_key(),
        1,
        vec![2u8; 1000],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert_eq!(stale.rev, 1, "the caller still gets its own body");
    let inner = cache.inner.guard();
    assert_eq!(inner.entries.len(), 1);
    assert_eq!(inner.entries.values().next().unwrap().rev, 2);
}

#[test]
fn byte_budget_evicts_least_recently_served_first() {
    let cache = CollectionCache::new();
    // Budget fits exactly three 1000-byte bodies; the fourth forces one
    // eviction and the LRU clock picks the victim.
    cache.max_bytes.store(3000, Ordering::Relaxed);
    let body = vec![9u8; 1000];
    cache.put(
        &params(0).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    cache.put(
        &params(100).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    cache.put(
        &params(200).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    // Serving refreshes the LRU clock, so offset-0 must survive eviction
    // even though it was inserted first.
    assert!(cache.get(&params(0).cache_key(), 1).is_some());
    cache.put(
        &params(300).cache_key(),
        1,
        body,
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    let inner = cache.inner.guard();
    let stored: usize = inner
        .entries
        .values()
        .map(|e| e.raw.as_ref().map_or(0, Bytes::len))
        .sum();
    assert!(stored <= 3000, "stored bytes must fit the budget: {stored}");
    assert!(
        inner.entries.contains_key(&params(0).cache_key()),
        "recently served survives"
    );
    assert!(
        inner.entries.contains_key(&params(300).cache_key()),
        "the new entry survives"
    );
    assert!(
        !inner.entries.contains_key(&params(100).cache_key()),
        "oldest serve (unrefreshed) is the victim"
    );
}

#[test]
fn big_evictions_arm_the_deferred_heap_trim() {
    let cache = CollectionCache::new();
    cache.max_bytes.store(2500, Ordering::Relaxed);
    cache.trim_dirty_bytes.store(1000, Ordering::Relaxed);
    let body = vec![7u8; 1000];
    cache.put(
        &params(0).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    cache.put(
        &params(100).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert!(!cache.take_trim(), "no big drop yet");
    // Third body forces one eviction (>= trim_dirty_bytes freed).
    cache.put(
        &params(200).cache_key(),
        1,
        body,
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert!(
        cache.take_trim(),
        "evicting >= trim_dirty_bytes must arm the trim"
    );
    assert!(!cache.take_trim(), "take_trim swaps the flag off");
}

#[test]
fn count_cap_evicts_lru_instead_of_wiping_hot_entries() {
    // Review cj L5: crossing the 64-shape cap must NOT wipe the whole
    // map (that flushed hot entries and set rebuild stampedes); it must
    // evict least-recently-served shapes down to the cap.
    let cache = CollectionCache::new();
    let body = vec![5u8; 1000];
    for i in 0..64 {
        cache.put(
            &params(i * 100).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
    }
    // Serve the FIRST shape so its LRU clock is fresher than every other
    // stored shape. (Under the old unconditional clear() this get is the
    // green half only; the breach below wipes everything.)
    assert!(
        cache.get(&params(0).cache_key(), 1).is_some(),
        "at-cap shapes all survive"
    );
    for i in 64..71 {
        cache.put(
            &params(i * 100).cache_key(),
            1,
            body.clone(),
            StoreMeta {
                total: None,
                cost: Duration::from_millis(50),
            },
        );
    }
    let inner = cache.inner.guard();
    assert!(
        inner.entries.contains_key(&params(0).cache_key()),
        "recently served survives the cap"
    );
    assert!(
        inner.entries.contains_key(&params(7000).cache_key()),
        "the new entry survives"
    );
    assert!(
        inner.entries.len() <= 64,
        "count cap holds: {}",
        inner.entries.len()
    );
    assert!(
        !inner.entries.contains_key(&params(100).cache_key()),
        "oldest serve (unrefreshed) is the victim"
    );
}

#[test]
fn lazily_built_gz_copy_counts_toward_budget() {
    let cache = CollectionCache::new();
    cache.max_bytes.store(2500, Ordering::Relaxed);
    let a = cache.put(
        &params(0).cache_key(),
        1,
        vec![1u8; 1000],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    cache.put(
        &params(100).cache_key(),
        1,
        vec![2u8; 1000],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    // gz for offset-0 lands after put (as in the serve path): 2000 + 800 > 2500.
    a.gz.set(Bytes::from(vec![0u8; 800])).unwrap();
    cache.account_encoded();
    let inner = cache.inner.guard();
    let stored: u64 = inner.entries.values().map(|e| e.bytes()).sum();
    assert!(stored <= 2500, "raw+gz must fit the budget: {stored}");
}

#[test]
fn single_oversized_entry_is_never_self_evicted() {
    let cache = CollectionCache::new();
    cache.max_bytes.store(500, Ordering::Relaxed);
    cache.put(
        &params(0).cache_key(),
        1,
        vec![3u8; 4000],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    let inner = cache.inner.guard();
    assert!(
        inner.entries.contains_key(&params(0).cache_key()),
        "the only entry survives even over budget (hot full shape)"
    );
}

// --- review 2026-11-13 C1: deck counter keys allocation shapes only -----

#[test]
fn rev_pair_keys_deck_counter_only_for_alloc_shapes() {
    // Alloc shape: EITHER counter moving changes the validity key.
    let a = CollectionParams {
        alloc: true,
        ..params(0)
    };
    assert_ne!(
        RevPair::for_shape(&a, Some(1), Some(1)),
        RevPair::for_shape(&a, Some(1), Some(2)),
        "deck edit must invalidate allocation shapes (C1)"
    );
    assert_ne!(
        RevPair::for_shape(&a, Some(1), Some(1)),
        RevPair::for_shape(&a, Some(2), Some(1)),
    );
    // Missing deck counter is distinct from every real revision.
    assert_ne!(
        RevPair::for_shape(&a, Some(1), None),
        RevPair::for_shape(&a, Some(1), Some(0)),
    );
    // Plain paginated shape: deck counter ignored entirely.
    let page = params(0); // paginated=true, alloc=false
    assert_eq!(
        RevPair::for_shape(&page, Some(1), Some(1)),
        RevPair::for_shape(&page, Some(1), Some(999)),
        "deck edits must not invalidate plain pages"
    );
    // Full (unpaginated) shape needs alloc keying even without the flag.
    let full = CollectionParams {
        paginated: false,
        ..params(0)
    };
    assert_ne!(
        RevPair::for_shape(&full, Some(1), Some(1)),
        RevPair::for_shape(&full, Some(1), Some(2)),
    );
}

#[test]
fn deck_revision_bump_misses_alloc_entries_only() {
    let cache = CollectionCache::new();
    let ka = CollectionParams {
        alloc: true,
        ..params(0)
    }
    .cache_key();
    let page = params(0);
    let kp = page.cache_key();
    cache.put(
        &ka,
        RevPair { coll: 1, deck: 1 },
        b"a".to_vec(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    // Stored exactly the way the handler stores a plain page: NO_DECK.
    cache.put(
        &kp,
        RevPair::for_shape(&page, Some(1), Some(1)),
        b"p".to_vec(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    let a = CollectionParams {
        alloc: true,
        ..params(0)
    };
    assert!(
        cache
            .get(&ka, RevPair::for_shape(&a, Some(1), Some(2)))
            .is_none(),
        "stale allocation body must not survive a deck edit"
    );
    assert!(
        cache
            .get(&kp, RevPair::for_shape(&page, Some(1), Some(2)))
            .is_some(),
        "plain page survives deck traffic"
    );
    // Unmoved counter still hits.
    assert!(cache
        .get(&ka, RevPair::for_shape(&a, Some(1), Some(1)))
        .is_some());
}

// --- review 2026-11-13 H1: single-flight slots keyed by revision --------

#[test]
fn in_flight_slot_is_keyed_by_revision() {
    let cache = CollectionCache::new();
    let p = params(0);
    let key = p.cache_key();
    let rp1 = RevPair::for_shape(&p, Some(1), Some(7));
    let rp2 = RevPair::for_shape(&p, Some(2), Some(7));
    let old_build = cache.slot(&slot_key(&key, rp1));
    // The refresher's guard: a build in flight for a DIFFERENT revision
    // must not mask this revision (checked before slot() creates the cell).
    assert!(
        !cache.inflight_contains(&slot_key(&key, rp2)),
        "old-revision in-flight must not mask a new-revision build (H1)"
    );
    assert!(cache.inflight_contains(&slot_key(&key, rp1)));
    // A write bumped coll 1->2 while the R1 build owns the coalescing
    // cell: the new-revision probe must NOT be handed the R1 cell by
    // get_or_try_init (that serves the R1 body under the R2 ETag).
    let fresh = cache.slot(&slot_key(&key, rp2));
    assert!(
        !Arc::ptr_eq(&old_build, &fresh),
        "stale-revision in-flight must not be shared with a new-revision request (H1)"
    );
    // Same revision still coalesces onto one cell.
    let same = cache.slot(&slot_key(&key, rp1));
    assert!(
        Arc::ptr_eq(&old_build, &same),
        "same-revision misses must coalesce"
    );
}
