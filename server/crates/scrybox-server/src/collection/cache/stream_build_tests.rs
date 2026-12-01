//! Memory queue item 3 (BRIEF, owner ruling 2026-11-14): the streaming
//! stitcher feeds the group buffers straight into the incremental SHA1
//! (Express body `ETag`) and the rolling 4 `MiB-member` gzip encoder — the
//! whole raw body, the member copies and the gz concat never exist.

use super::super::build::stream_feed;
use super::super::build::CHUNK_KEEP_MAX_CAP;
use super::super::build::CHUNK_POOL_MAX_BUFFERS;
use super::super::build::CHUNK_POOL_MAX_BYTES;
use super::*;
use std::io::Write;
use std::time::Duration;

fn one_shot_gzip(raw: &[u8]) -> Vec<u8> {
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::new(6));
    e.write_all(raw).unwrap();
    e.finish().unwrap()
}

fn groups_of(chunks: &[&[u8]]) -> Vec<Vec<u8>> {
    chunks.iter().map(|c| c.to_vec()).collect()
}

#[test]
fn stitch_produces_oracle_bytes_etag_and_gz() {
    // Groups hold `row,row,...`; the stitcher adds [ ] and the commas
    // between non-empty groups (empty groups are skipped entirely).
    let groups = groups_of(&[br#"{"a":1}"#, b"", br#"{"b":2},{"c":3}"#]);
    let oracle = br#"[{"a":1},{"b":2},{"c":3}]"#;
    let s = stream_feed(groups, 1, Some(3));
    match s {
        StreamedBody::Encoded {
            gz,
            etag,
            raw_len,
            members,
            total,
        } => {
            assert_eq!(raw_len, oracle.len());
            assert_eq!(total, Some(3));
            assert_eq!(members, 1);
            assert_eq!(
                gunzip_bytes(&gz).unwrap(),
                oracle,
                "streamed gz must inflate to the oracle bytes"
            );
            assert_eq!(
                etag,
                body_etag(oracle),
                "streamed etag must equal body_etag(oracle)"
            );
        }
        StreamedBody::Small { .. } => panic!("threshold 1 must yield the encoded arm"),
    }
}

#[test]
fn threshold_edge_selects_small_vs_encoded_exactly() {
    // raw = "[ab,cd]" → 7 bytes.
    let mk = || groups_of(&[b"ab", b"cd"]);
    match stream_feed(mk(), 7, None) {
        StreamedBody::Encoded { raw_len, .. } => assert_eq!(
            raw_len, 7,
            "raw_len == threshold ⇒ encoded (matches put's >=)"
        ),
        StreamedBody::Small { .. } => panic!("raw_len == threshold must take the encoded arm"),
    }
    match stream_feed(mk(), 8, None) {
        StreamedBody::Small { raw, total } => {
            assert_eq!(raw, b"[ab,cd]");
            assert_eq!(total, None);
        }
        StreamedBody::Encoded { .. } => panic!("raw_len < threshold must keep raw"),
    }
}

#[test]
fn single_member_is_byte_identical_to_one_shot_gzip() {
    // Same flate2 write encoder + level ⇒ identical bytes whether the
    // member is fed slice-by-slice (stream) or in one write (gzip_at).
    let chunks: Vec<String> = (0..500)
        .map(|i| format!("{{\"n\":{i},\"s\":\"{:0>40}\"}}", i * 7))
        .collect();
    let joined: Vec<&[u8]> = chunks.iter().map(String::as_bytes).collect();
    let oracle_str = format!("[{}]", chunks.join(","));
    let oracle = oracle_str.as_bytes();
    match stream_feed(groups_of(&joined), 1, None) {
        StreamedBody::Encoded { gz, .. } => assert_eq!(
            gz,
            one_shot_gzip(oracle),
            "single member must be byte-identical to one-shot gzip_at"
        ),
        StreamedBody::Small { .. } => panic!(),
    }
}

#[test]
fn members_split_at_4mib_boundaries_with_no_trailing_empty() {
    const M: usize = 4 << 20;
    // raw = "[" + a*(M-2) + "]" → exactly 4 MiB ⇒ ONE member (no trailing
    // empty member after an exact boundary, matching raw.chunks(MEMBER)).
    match stream_feed(groups_of(&[vec![b'a'; M - 2].as_slice()]), 1, None) {
        StreamedBody::Encoded {
            gz,
            members,
            raw_len,
            ..
        } => {
            assert_eq!(raw_len, M);
            assert_eq!(
                members, 1,
                "exact member multiple must not emit a trailing empty member"
            );
            assert_eq!(gunzip_bytes(&gz).unwrap().len(), M);
        }
        StreamedBody::Small { .. } => panic!(),
    }
    // Two groups straddling the boundary: raw = 2M + 7 bytes ⇒ 3 members.
    let big = vec![b'a'; M - 1];
    let bigger = vec![b'b'; M + 5];
    let mut oracle = Vec::new();
    oracle.push(b'[');
    oracle.extend_from_slice(&big);
    oracle.push(b',');
    oracle.extend_from_slice(&bigger);
    oracle.push(b']');
    match stream_feed(vec![big, bigger], 1, None) {
        StreamedBody::Encoded {
            gz,
            members,
            raw_len,
            ..
        } => {
            assert_eq!(raw_len, oracle.len());
            assert_eq!(
                members,
                oracle.len().div_ceil(M),
                "members must split at exact 4 MiB raw boundaries"
            );
            assert_eq!(
                gunzip_bytes(&gz).unwrap(),
                oracle,
                "multi-member concat must inflate to the exact raw bytes"
            );
        }
        StreamedBody::Small { .. } => panic!(),
    }
}

#[test]
fn empty_and_single_group_shapes() {
    match stream_feed(Vec::new(), 1, None) {
        StreamedBody::Encoded {
            gz,
            etag,
            raw_len,
            members,
            ..
        } => {
            assert_eq!(raw_len, 2);
            assert_eq!(members, 1);
            assert_eq!(gunzip_bytes(&gz).unwrap(), b"[]");
            assert_eq!(etag, body_etag(b"[]"));
        }
        StreamedBody::Small { .. } => panic!(),
    }
    // Empty groups with a generous threshold buffer the raw body (the
    // classic raw + lazy-gz storage shape).
    match stream_feed(vec![Vec::new()], 1 << 30, None) {
        StreamedBody::Small { raw, .. } => assert_eq!(raw, b"[]"),
        StreamedBody::Encoded { .. } => panic!(),
    }
}

#[tokio::test]
async fn put_encoded_stores_gz_only_entry_with_identity_inflate() {
    let cache = CollectionCache::new();
    let unit = br#"{"card_id":"00000000-0000-0000-0000-000000000000","qty":1},"#;
    let mut raw = Vec::from(&b"["[..]);
    while raw.len() < 100_000 {
        raw.extend_from_slice(unit);
    }
    raw.pop(); // drop the trailing comma for valid JSON
    raw.push(b']');
    let gz = one_shot_gzip(&raw);
    let etag = body_etag(&raw);
    let e = cache.put_encoded(
        "k1",
        5i64,
        EncodedBody {
            gz: gz.clone(),
            etag: etag.clone(),
            raw_len: raw.len(),
        },
        StoreMeta {
            total: Some(9),
            cost: Duration::from_millis(10),
        },
    );
    assert!(e.raw.is_none(), "streamed large entry must not keep raw");
    assert_eq!(e.raw_len, raw.len());
    assert_eq!(e.etag, etag);
    assert_eq!(
        e.bytes(),
        gz.len() as u64,
        "budget counts only the stored encoding"
    );
    assert_eq!(gunzip_bytes(&gz).unwrap(), raw);
    // Identity client path inflates deterministically to the raw bytes.
    assert_eq!(&e.raw_body().await.unwrap()[..], &raw[..]);
    assert_eq!(
        cache.computes(),
        1,
        "put_encoded counts as one computed body"
    );
    // LRU budget accounting sees the gz bytes: budget for exactly one
    // entry ⇒ the second evicts the first.
    cache
        .max_bytes
        .store(gz.len() as u64 + 64, Ordering::Relaxed);
    let _e2 = cache.put_encoded(
        "k2",
        5i64,
        EncodedBody {
            gz: gz.clone(),
            etag: etag.clone(),
            raw_len: raw.len(),
        },
        StoreMeta {
            total: None,
            cost: Duration::from_millis(10),
        },
    );
    let inner = cache.inner.guard();
    assert!(
        !inner.entries.contains_key("k1"),
        "gz bytes must count toward eviction"
    );
    assert!(inner.entries.contains_key("k2"));
}

#[test]
#[expect(
    clippy::assertions_on_constants,
    reason = "owner-bound guards: these asserts must fire when a memory-queue constant drifts past its pinned ceiling"
)]
fn owner_bounds_guards() {
    // BRIEF memory queue item 3 (owner ruling 2026-11-14): one full
    // build at a time; the arena holds at most one full-build set.
    assert_eq!(
        CollectionCache::new().builds.available_permits(),
        1,
        "one concurrent full build"
    );
    assert!(
        CHUNK_POOL_MAX_BYTES <= 32 << 20,
        "chunk pool must stay ≤ one full set (32 MiB), got {CHUNK_POOL_MAX_BYTES}"
    );
    assert!(
        CHUNK_POOL_MAX_BUFFERS <= 4,
        "chunk pool must hold ≤ one 4-worker build set, got {CHUNK_POOL_MAX_BUFFERS}"
    );
    assert!(CHUNK_KEEP_MAX_CAP <= 32 << 20);
}
