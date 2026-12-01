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

/// Highly compressible JSON-shaped filler so gzip wins big.
fn compressible(len: usize) -> Vec<u8> {
    let unit = br#"{"card_id":"00000000-0000-0000-0000-000000000000","qty":1,"notes":""},"#;
    let mut v = Vec::with_capacity(len);
    while v.len() < len {
        v.extend_from_slice(unit);
    }
    v.truncate(len);
    v
}

#[test]
fn large_bodies_store_gz_only() {
    let cache = CollectionCache::new();
    cache.single_enc_min.store(1 << 20, Ordering::Relaxed);
    let body = compressible(5 << 20); // 5 MiB -> multi-member gzip path
    let entry = cache.put(
        &params(0).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert!(
        entry.raw.is_none(),
        "M4: the raw copy must not be retained once gz exists"
    );
    let gz = entry
        .gz
        .get()
        .expect("M4: gz must be stored at put time for large shapes");
    assert!(
        (gz.len() as u64) < (body.len() / 4) as u64,
        "gzip should dominate JSON: gz={} raw={}",
        gz.len(),
        body.len()
    );
    assert_eq!(
        entry.bytes(),
        gz.len() as u64,
        "stored bytes count the ONE encoding"
    );
    assert_eq!(
        entry.raw_len,
        body.len(),
        "raw_len survives the dropped copy"
    );
    assert_eq!(
        entry.etag,
        body_etag(&body),
        "ETag is computed over RAW regardless"
    );
    // Multi-member round-trip: gunzip must reassemble every member.
    assert_eq!(
        gunzip_bytes(gz).unwrap(),
        body,
        "identity re-inflate is byte-exact"
    );
}

#[test]
fn incompressible_large_bodies_keep_raw() {
    let cache = CollectionCache::new();
    cache.single_enc_min.store(1024, Ordering::Relaxed);
    // Pseudo-random bytes defeat gzip: gz must NOT be stored (no store growth).
    // (A multiplicative counter is NOT random: odd multipliers just permute
    // 0..255 with period 256 — compressible.)
    let mut s: u64 = 0x2545_F491_4F6C_DD1D;
    let body: Vec<u8> = (0..4096)
        .map(|_| {
            s ^= s << 13;
            s ^= s >> 7;
            s ^= s << 17;
            s as u8
        })
        .collect();
    let entry = cache.put(
        &params(0).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert!(
        entry.raw.is_some(),
        "a losing gzip copy must not replace raw"
    );
    assert!(
        entry.gz.get().is_none(),
        "no gz stored when compression does not win >= 2x"
    );
    assert_eq!(entry.bytes(), body.len() as u64);
}

#[test]
fn small_bodies_keep_raw_and_lazy_gz() {
    let cache = CollectionCache::new();
    let body = compressible(1000);
    let entry = cache.put(
        &params(0).cache_key(),
        1,
        body,
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    assert!(
        entry.raw.is_some(),
        "below the threshold the serve-latency trade stands"
    );
    assert!(entry.gz.get().is_none(), "gz stays lazy for small shapes");
}

#[tokio::test]
async fn both_encodings_serve_byte_identical_bodies() {
    let cache = CollectionCache::new();
    cache.single_enc_min.store(1 << 20, Ordering::Relaxed);
    let body = compressible(5 << 20);
    let entry = cache.put(
        &params(0).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    // gzip client: the stored copy, no re-compression (pointer-stable).
    let gz1 = entry.gz_body().await.unwrap();
    let gz2 = entry.gz_body().await.unwrap();
    assert!(
        gz1.as_ptr() == gz2.as_ptr() && gz1.len() == gz2.len(),
        "one shared stored gz copy per entry"
    );
    let decoded = gunzip_bytes(&gz1).unwrap();
    assert_eq!(decoded, body, "gzip client body decodes to the exact raw");
    // identity client: re-inflated on demand, byte-identical to Node's raw.
    let raw = entry.raw_body().await.unwrap();
    assert_eq!(&raw[..], &body[..], "identity body must be byte-identical");
    assert_eq!(
        entry.bytes(),
        gz1.len() as u64,
        "re-inflation must not store a second copy"
    );
}

#[tokio::test]
async fn small_entry_gz_fills_lazily_and_stays_shared() {
    let cache = CollectionCache::new();
    let body = compressible(2000);
    let entry = cache.put(
        &params(0).cache_key(),
        1,
        body.clone(),
        StoreMeta {
            total: None,
            cost: Duration::from_millis(50),
        },
    );
    let (a, b) = tokio::join!(entry.gz_body(), entry.gz_body());
    let (a, b) = (a.unwrap(), b.unwrap());
    assert!(
        a.as_ptr() == b.as_ptr() && a.len() == b.len(),
        "concurrent first gzip hits coalesce on the OnceCell"
    );
    assert_eq!(gunzip_bytes(&a).unwrap(), body);
}
