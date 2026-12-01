//! Iter-15 cost gate + per-generation budget for the refresher fan-out
//! (unbudgeted fan-out of cheap shapes starved the request path).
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

fn seed(cache: &CollectionCache, p: &CollectionParams, cost_ms: u64) {
    cache.touch(p);
    let _entry = cache.put(
        &p.cache_key(),
        1,
        b"{}".to_vec(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(cost_ms),
        },
    );
}

#[test]
fn cheap_and_never_built_shapes_never_fan_out() {
    let cache = CollectionCache::new();
    seed(&cache, &params(0), 2); // below the 40 ms gate
    cache.touch(&params(100)); // touched but never built
    let keys = cache.prewarm_keys(
        REFRESH_ACTIVE,
        PREWARM_MIN_COST_MS_DEFAULT,
        PREWARM_GEN_BUDGET_MS,
    );
    assert!(
        keys.is_empty(),
        "cheap or never-built shapes must not fan out: {keys:?}"
    );
}

#[test]
fn expensive_shapes_fan_out_mru_first_until_budget_exhausts() {
    let cache = CollectionCache::new();
    // 2000 ms budget vs three 900 ms shapes: the third must not fit.
    seed(&cache, &params(0), 900);
    seed(&cache, &params(100), 900);
    seed(&cache, &params(200), 900);
    seed(&cache, &params(300), 5); // cheapest but freshest: must be skipped
    let keys = cache.prewarm_keys(
        REFRESH_ACTIVE,
        PREWARM_MIN_COST_MS_DEFAULT,
        PREWARM_GEN_BUDGET_MS,
    );
    assert_eq!(
        keys.len(),
        2,
        "budget must cut the third 900 ms shape: {keys:?}"
    );
    assert_eq!(keys[0].1.offset, 200, "fan-out must be MRU-first");
    assert_eq!(keys[1].1.offset, 100);
}
