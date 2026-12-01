//! REVIEW-errors-maint M2 (lane-A remainder): every path through the
//! collection store's std Mutex locks via `crate::poison::LockExt`, so
//! a panic unwinding under the guard recovers the data instead of
//! turning one bug into a permanent cache outage (the pre-conversion
//! `inner.lock().unwrap()` panicked for EVERY later get/put).
use super::*;
use std::panic::{catch_unwind, AssertUnwindSafe};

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
fn poisoned_store_still_serves_and_stores() {
    let cache = CollectionCache::new();
    let key = params(0).cache_key();
    cache.put(
        &key,
        1,
        vec![7u8; 64],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    // Poison the store WHILE HELD, without mutating: the panic unwinds
    // through the guard and the mutex is poisoned from then on.
    let poisoned = catch_unwind(AssertUnwindSafe(|| {
        std::thread::scope(|s| {
            s.spawn(|| {
                let _g = cache.inner.lock().unwrap();
                panic!("simulated panic under the collection store guard");
            });
        });
    }));
    assert!(
        poisoned.is_err(),
        "precondition: the poisoning thread must panic"
    );
    // Pre-fix (`.lock().unwrap()`) BOTH of these panicked with "mutex is poisoned".
    assert!(
        cache.get(&key, 1).is_some(),
        "reads must survive a poisoned store"
    );
    let k2 = params(100).cache_key();
    cache.put(
        &k2,
        1,
        vec![8u8; 64],
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert!(
        cache.inner.guard().entries.contains_key(&k2),
        "writes must survive a poisoned store"
    );
}
