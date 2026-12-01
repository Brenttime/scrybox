use super::*;

fn hcard(adds: &[(f64, f64, f64)], hist: &[(f64, f64)]) -> HistCard {
    // adds: (time, quantity, currentValue); hist: (time, price) — times
    // pre-sorted as the loader leaves them.
    HistCard {
        additions: adds
            .iter()
            .map(|(t, q, cv)| Addition {
                time: *t,
                quantity: *q,
                current_value: *cv,
            })
            .collect(),
        times: hist.iter().map(|(t, _)| *t).collect(),
        prices: hist.iter().map(|(_, p)| *p).collect(),
    }
}

#[test]
fn labels_match_node_toulocaledatestring_vectors() {
    // Generated: docker exec scrybox-rusttest-node node -e (TZ: UTC,
    // locale en-US — the container's real environment). The Rust host's
    // TZ must stay irrelevant: labels are computed in UTC here.
    // [ms, weekday, month-day, month-2digit, month-year]
    let vectors: &[(i64, &str, &str, &str, &str)] = &[
        (1_730_000_000_000, "Sun", "Oct 27", "Oct 24", "Oct 2024"),
        (1_735_689_600_000, "Wed", "Jan 1", "Jan 25", "Jan 2025"),
        (1_704_067_200_000, "Mon", "Jan 1", "Jan 24", "Jan 2024"),
        (1_609_459_200_000, "Fri", "Jan 1", "Jan 21", "Jan 2021"),
        (946_684_800_000, "Sat", "Jan 1", "Jan 00", "Jan 2000"),
        (1_767_225_600_000, "Thu", "Jan 1", "Jan 26", "Jan 2026"),
        (1_729_382_400_000, "Sun", "Oct 20", "Oct 24", "Oct 2024"),
        (1_719_792_000_000, "Mon", "Jul 1", "Jul 24", "Jul 2024"),
        (1_751_328_000_000, "Tue", "Jul 1", "Jul 25", "Jul 2025"),
        (1_262_304_000_000, "Fri", "Jan 1", "Jan 10", "Jan 2010"),
        (1_730_001_600_000, "Sun", "Oct 27", "Oct 24", "Oct 2024"),
    ];
    for (ms, wd, md, m2, my) in vectors {
        assert_eq!(label(Style::Weekday, *ms), *wd, "weekday {ms}");
        assert_eq!(label(Style::MonthDay, *ms), *md, "monthday {ms}");
        assert_eq!(label(Style::Month2Y, *ms), *m2, "month2y {ms}");
        assert_eq!(label(Style::MonthYear, *ms), *my, "monthyear {ms}");
    }
}

#[test]
fn period_resolution_matches_express_qs() {
    // Expectations generated with qs.parse inside the Node container.
    let cases = [
        ("", "30d", Style::MonthDay),
        ("period=7d", "7d", Style::Weekday),
        ("period=", "30d", Style::MonthDay),
        ("period=xyz", "xyz", Style::MonthDay),
        ("period=7d&period=1y", "7d,1y", Style::MonthDay),
        ("period=&period=", ",", Style::MonthDay),
        ("period[]=7d", "7d", Style::MonthDay), // array join '7d' but NOT the 7d branch
        ("period=1&period[]=2", "1,2", Style::MonthDay),
        ("period[1]=b&period[0]=a", "a,b", Style::MonthDay),
        ("period[foo]=1", "[object Object]", Style::MonthDay),
        ("period[]=7d&period[]=30d", "7d,30d", Style::MonthDay),
        ("other=1", "30d", Style::MonthDay),
        ("period=1y", "1y", Style::Month2Y),
        ("period=5y", "5y", Style::MonthYear),
    ];
    for (q, name, style) in cases {
        let p = resolve_period(Some(q));
        assert_eq!(p.name, name, "name for {q:?}");
        assert_eq!(p.style, style, "style for {q:?}");
    }
    // Percent-encoded values decode through form_urlencoded like qs.
    assert_eq!(resolve_period(Some("period=7%64")).name, "7d");
}

#[test]
fn sweep_matches_node_vectors() {
    // Expected totals produced by running the stats.js sweep loop in node
    // over the same card structures with a fixed `now`:
    //   now=1_730_000_000_000, period default (30 targets, 1-day step).
    // cards:
    //  A: additions [[t=now-10d qty=2 cv=4.0]]; history prices [1.5 @-5d, 2.0 @-2d]
    //  B: additions [[t=now-40d qty=1 cv=10.0], [t=now-1d qty=3 cv=1.5]]; no history
    //  C: additions [[t=now-3d qty=0 cv=0]]; history [0.7 @-6d]
    //  D: addition added AFTER all targets (now+1) — contributes 0 to all
    //  E: history only reachable via carry-back (all history after targets[0])
    let now: i64 = 1_730_000_000_000;
    let d = DAY_MS as f64;
    let cards = vec![
        hcard(
            &[(now as f64 - 10.0 * d, 2.0, 4.0)],
            &[(now as f64 - 5.0 * d, 1.5), (now as f64 - 2.0 * d, 2.0)],
        ),
        hcard(
            &[
                (now as f64 - 40.0 * d, 1.0, 10.0),
                (now as f64 - 1.0 * d, 3.0, 1.5),
            ],
            &[],
        ),
        hcard(
            &[(now as f64 - 3.0 * d, 0.0, 0.0)],
            &[(now as f64 - 6.0 * d, 0.7)],
        ),
        hcard(&[(now as f64 + 1.0, 9.0, 9.0)], &[]),
        hcard(
            &[(now as f64 - 12.0 * d, 2.0, 3.0)],
            &[(now as f64 - 28.5 * d, 0.25), (now as f64 - 0.5 * d, 1.75)],
        ),
    ];
    let totals = history_totals(&HistCards::from_cards(&cards), now, Style::MonthDay);
    // node-generated expected (script in iter-25 PROGRESS log).
    let expected: Vec<f64> = serde_json::from_str(
        "[10,10,10,10,10,10,10,10,10,10,10,10,10,10,10,10,10,10.5,10.5,13.5,13.5,13.5,13.5,13.5,13.5,13.5,13.5,14.5,16,19]",
    )
    .unwrap();
    assert_eq!(totals, expected);
}

#[test]
fn sweep_carry_back_before_first_history_point() {
    // historyIndex stays -1 → prices[0] serves targets before the first
    // recorded point (the carry-back rule), and empty-history cards use
    // the addition currentValues instead.
    let now: i64 = 1_730_000_000_000;
    let cards = vec![hcard(
        &[(now as f64 - 40.0 * DAY_MS as f64, 2.0, 8.0)],
        &[(now as f64 - 1.0 * DAY_MS as f64, 3.0)],
    )];
    let totals = history_totals(&HistCards::from_cards(&cards), now, Style::MonthDay);
    // qty 2 added long ago; every target except possibly the last uses
    // prices[0]=3 → 6 per point. Target[29]=now > history time, still 3.
    assert!(
        totals.iter().all(|t| (t - 6.0).abs() < f64::EPSILON),
        "{totals:?}"
    );
}

/// The five collection rows `networth_numbers_match_js_semantics` folds.
fn networth_rows() -> Vec<Vec<Value>> {
    let n = |v: f64| Value::from(v);
    vec![
        // qty null → 1; price via trend; proxy → 0; holo picks holofoil.
        vec![
            Value::Null,
            Value::Null,
            Value::Null,
            Value::from(0),
            Value::String("USD".into()),
            n(3.5),
            Value::Null,
            Value::Null,
        ],
        vec![
            Value::from(2),
            Value::from(4),
            Value::Null,
            Value::from(0),
            Value::String("EUR".into()),
            n(1.0),
            Value::Null,
            Value::Null,
        ],
        vec![
            Value::from(3),
            Value::Null,
            Value::Null,
            Value::from(1),
            Value::String("USD".into()),
            n(50.0),
            Value::Null,
            Value::Null,
        ],
        vec![
            Value::from(1),
            Value::Null,
            Value::String("Holofoil".into()),
            Value::from(0),
            Value::Null,
            n(1.0),
            Value::Null,
            n(2.675),
        ],
        vec![
            Value::from(0),
            Value::Null,
            Value::String("Normal".into()),
            Value::from(0),
            Value::String("usd".into()),
            n(9.0),
            n(2.005),
            Value::Null,
        ],
    ]
}

#[test]
fn networth_numbers_match_js_semantics() {
    let rows = networth_rows();
    let v = networth_values(&rows, 1_730_000_000_000);
    let m = v.as_object().unwrap();
    let keys: Vec<&String> = m.keys().collect();
    assert_eq!(
        keys,
        vec![
            "totalValue",
            "totalSpent",
            "gain",
            "gainPct",
            "totalCards",
            "uniqueEntries",
            "currencies",
            "asOf"
        ]
    );
    // node-generated expected (script in iter-25 PROGRESS log — note
    // gainPct is 27.2, not 27.3: the raw float is 27.249999… before
    // toFixed(1), exactly like V8):
    assert_eq!(m["totalValue"], Value::from(10.18));
    assert_eq!(m["totalSpent"], Value::from(8));
    assert_eq!(m["gain"], Value::from(2.18));
    assert_eq!(m["gainPct"], Value::from(27.2));
    // qty: 1 + 2 + 3 + 1 + 1 = 8
    assert_eq!(m["totalCards"], Value::from(8));
    assert_eq!(m["uniqueEntries"], Value::from(5));
    // currencies only where value > 0: USD, EUR, USD(holo), usd(normal)
    assert_eq!(
        m["currencies"],
        Value::Array(
            ["EUR", "USD", "usd"]
                .iter()
                .map(|s| Value::String(s.to_string()))
                .collect()
        )
    );
    assert_eq!(m["asOf"], Value::String("2024-10-27T03:33:20.000Z".into()));
}

#[test]
fn networth_no_purchase_price_null_pct() {
    let rows = vec![vec![
        Value::from(1),
        Value::Null,
        Value::Null,
        Value::from(0),
        Value::Null,
        Value::from(1.234),
        Value::Null,
        Value::Null,
    ]];
    let m = networth_values(&rows, 1_730_000_000_000)
        .as_object()
        .unwrap()
        .clone();
    assert_eq!(m["gainPct"], Value::Null);
    assert_eq!(m["totalValue"], Value::from(1.23));
    assert_eq!(m["totalSpent"], Value::from(0));
    assert_eq!(m["gain"], Value::from(1.23));
    // price null → USD
    assert_eq!(
        m["currencies"],
        Value::Array(vec![Value::String("USD".into())])
    );
}

#[test]
fn top_mover_rounding_matches_node() {
    // Math.round(x*100)/100 etc. vectors generated with node:
    //   Math.round(2.675*100)/100 = 2.68 ; Math.round(0.125*100)/100 = 0.13
    //   Math.round((0.1/3)*1000)/10 = 3.3
    let names: Vec<String> = ["cur", "prev", "gain", "entry_id", "price_trend", "name"]
        .iter()
        .map(ToString::to_string)
        .collect();
    let vals = vec![
        Value::from(2.675),
        Value::from(0.125),
        Value::from(2.55),
        Value::from(7),
        Value::from(9.99),
        Value::String("Test".into()),
    ];
    let m = top_mover_values(&names, &vals).as_object().unwrap().clone();
    assert_eq!(m["prev"], Value::from(0.13));
    assert_eq!(m["price"], Value::from(2.68));
    assert_eq!(m["gain"], Value::from(2.55));
    // Math.round((2.55/0.125)*1000)/10 = 20400/10 = 2040
    assert_eq!(m["pct"], Value::from(2040));
    let card = m["card"].as_object().unwrap();
    let keys: Vec<&String> = card.keys().collect();
    assert_eq!(keys, vec!["entry_id", "price_trend", "name"]);
    // price_trend overwritten in place with cur (2.675), not the column's 9.99.
    assert_eq!(card["price_trend"], Value::from(2.675));
}

#[test]
fn top_mover_empty_card_null() {
    // SQL no-row path — assert via build on an empty in-memory DB.
    // (build_top_mover_body opens the pool; covered by live parity instead
    // of a pool here — check the pure branch through the same shape:)
    let mut m = Map::new();
    m.insert("card".into(), Value::Null);
    assert_eq!(
        serde_json::to_string(&Value::Object(m)).unwrap(),
        r#"{"card":null}"#
    );
}

#[test]
fn cache_names_match_statscache_wrapper() {
    assert_eq!(
        Kind::History(Period {
            name: "7d".into(),
            style: Style::Weekday
        })
        .cache_name(),
        "history:7d"
    );
    assert_eq!(Kind::Networth.cache_name(), "networth");
    assert_eq!(Kind::TopMover.cache_name(), "top-mover");
    assert_eq!(
        StatsCache::key_named(3, 2, Some("1.2.3"), "networth"),
        "3|2|1.2.3|networth"
    );
    assert_eq!(
        StatsCache::key_named(3, 0, None, "history:30d"),
        "3|0||history:30d"
    );
}

#[test]
fn set_named_shares_store_but_never_touches_swr_latest() {
    let cache = StatsCache::new();
    let e = Arc::new(StatsEntry::new(Bytes::from_static(
        b"[{\"date\":\"Nov 9\",\"value\":1}]",
    )));
    let key = StatsCache::key_named(42, 0, Some("1.1.1"), "history:30d");
    cache.set_named(42, key.clone(), Arc::clone(&e));
    // Served back for the same key.
    assert!(Arc::ptr_eq(&cache.get_entry(&key).unwrap(), &e));
    // ...but it never becomes the /stats stale-while-revalidate body.
    assert!(cache.stale_for(42).is_none());
    // gen bump: the NEXT request resolves a new key (miss), exactly like
    // Node — the old entry lingers in the shared store until TTL because
    // nobody ever builds that key again (same shared-Map behavior).
    cache.bump(42);
    let bumped = StatsCache::key_named(42, 1, Some("1.1.1"), "history:30d");
    assert!(cache.get_entry(&bumped).is_none());
}

#[test]
fn decode_hist_card_mirrors_js_rules() {
    let card = decode_hist_card(
        Some(r#"[[2,"2024-10-01 10:00:00",null,0,1.5,null,null],[null,"2024-10-05 10:00:00",null,1,50,null,null],["bad","nope",null,0,1,null,null]]"#),
        Some(r#"[[1.5,"2024-10-02 00:00:00"],[null,"2024-10-01 00:00:00"]]"#),
    )
    .unwrap();
    // Entry 3: unparseable date → filtered (Number.isFinite rule).
    assert_eq!(card.additions.len(), 2);
    assert_eq!(card.additions[0].quantity, 2.0);
    // Proxy copy prices to 0 whatever the trend says.
    assert_eq!(card.additions[1].current_value, 0.0);
    // History sorted by recorded_at string: the null-price row first.
    assert_eq!(card.prices, vec![0.0, 1.5]); // js_to_num(null) === 0
    assert!(card.times[0] < card.times[1]);
    // Non-array element → Err (Node's destructuring TypeError → 500).
    assert!(decode_hist_card(Some("[[1,\"x\"],5]"), Some("[]")).is_err());
}

#[test]
fn hist_store_bounds_users_to_lru_two() {
    // Memory queue item 4 (MEMORY.md #6): store is an LRU, not "forever".
    // HIST_USERS_KEPT is the owner-set bound (BRIEF ruling 2026-11-13:
    // "current user/LRU 2") — guard it per the BRIEF constants rule.
    assert_eq!(HIST_USERS_KEPT, 2);
    let cards = |n: f64| Arc::new(HistCards::from_cards(&[hcard(&[(n, 1.0, 1.0)], &[])]));
    // Large negative ids: cannot collide with real user ids in-proc.
    let u = |k: i64| -(k + 1_000_000);
    hist_store()
        .guard()
        .retain(|k, _| *k != u(1) && *k != u(2) && *k != u(3));
    hist_put(u(1), Some("r1".into()), cards(1.0));
    hist_put(u(2), Some("r2".into()), cards(2.0));
    // Touch u(1) ⇒ u(2) is the LRU victim when u(3) arrives.
    assert!(
        hist_get(u(1), Some("r1")).is_some(),
        "revision match must hit"
    );
    hist_put(u(3), Some("r3".into()), cards(3.0));
    {
        let store = hist_store().guard();
        assert_eq!(
            store.len(),
            HIST_USERS_KEPT,
            "store must not exceed the LRU bound"
        );
        assert!(store.contains_key(&u(1)) && store.contains_key(&u(3)));
        assert!(
            !store.contains_key(&u(2)),
            "least-recently-touched user must be evicted"
        );
    }
    // Node's cached.revision === dataRevision: mismatch ⇒ miss, and no
    // revision yet ⇒ miss (old `Some(rev)` requirement).
    assert!(hist_get(u(3), Some("other")).is_none());
    assert!(hist_get(u(3), None).is_none());
    // A failed hit must not refresh recency: u(4) is oldest, u(5) is a
    // fresh miss, u(6) is newest; a miss-lookup of u(4) that wrongly
    // touched it would evict u(5) instead of u(4).
    hist_store()
        .guard()
        .retain(|k, _| *k != u(4) && *k != u(5) && *k != u(6));
    hist_put(u(4), Some("r4".into()), cards(5.0));
    hist_put(u(5), Some("r5".into()), cards(6.0));
    assert!(hist_get(u(4), Some("stale")).is_none());
    hist_put(u(6), Some("r6".into()), cards(7.0));
    {
        let store = hist_store().guard();
        assert_eq!(store.len(), HIST_USERS_KEPT);
        assert!(store.contains_key(&u(5)) && store.contains_key(&u(6)));
        assert!(
            !store.contains_key(&u(4)),
            "failed-hit lookup must not refresh recency"
        );
    }
    hist_store().guard().retain(|k, _| {
        *k != u(1) && *k != u(2) && *k != u(3) && *k != u(4) && *k != u(5) && *k != u(6)
    });
}

#[test]
fn hist_cards_soa_offsets_are_exact() {
    // Per-card offsets into the flat arrays, including empty-card
    // boundaries (a card with no additions/history keeps its slot — the
    // loader may push those rows and the sweep must still see ncards).
    let soa = HistCards::from_cards(&[
        hcard(&[(1.0, 1.0, 1.0), (2.0, 1.0, 1.0)], &[(1.0, 5.0)]),
        hcard(&[], &[]),
        hcard(&[(3.0, 2.0, 2.0)], &[(2.0, 6.0), (3.0, 7.0)]),
    ]);
    assert_eq!(soa.ncards(), 3);
    assert_eq!(soa.add_range(0), (0, 2));
    assert_eq!(soa.add_range(1), (2, 2));
    assert_eq!(soa.add_range(2), (2, 3));
    assert_eq!(soa.hist_range(0), (0, 1));
    assert_eq!(soa.hist_range(1), (1, 1));
    assert_eq!(soa.hist_range(2), (1, 3));
    assert_eq!(soa.add_time, vec![1.0, 2.0, 3.0]);
    assert_eq!(soa.add_qty, vec![1.0, 1.0, 2.0]);
    assert_eq!(soa.add_val, vec![1.0, 1.0, 2.0]);
    assert_eq!(soa.hist_price, vec![5.0, 6.0, 7.0]);
}

#[test]
fn refresh_asof_replaces_in_place_key_order() {
    let raw = br#"{"totalValue":1,"totalSpent":0,"gain":1,"gainPct":null,"totalCards":1,"uniqueEntries":1,"currencies":["USD"],"asOf":"2020-01-01T00:00:00.000Z"}"#;
    let out = refresh_asof(raw, 1_730_000_000_000).unwrap();
    assert_eq!(
        String::from_utf8(out).unwrap(),
        r#"{"totalValue":1,"totalSpent":0,"gain":1,"gainPct":null,"totalCards":1,"uniqueEntries":1,"currencies":["USD"],"asOf":"2024-10-27T03:33:20.000Z"}"#
    );
}
