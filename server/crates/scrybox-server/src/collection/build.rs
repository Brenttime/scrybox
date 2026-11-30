//! Query + shape + serialize: the sequential oracle (`build_body`), the
//! parallel fast path (`build_body_parallel`) and the streaming build
//! (`build_body_stream`) that feeds the group buffers straight into the
//! incremental SHA1 and the rolling member-gzip encoder.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use bytes::Bytes;
use rusqlite::Row;
use serde_json::{Map, Value};

use crate::db::DbPool;
use crate::poison::LockExt;

use super::alloc::checked_out_allocation;
use super::etag::etag_from_digest;
use super::params::filter_clause;
use super::params::ALL_COLS;
use super::params::CollectionParams;
use super::params::SELECT_BODY;
use super::rowval::json_num;
use super::rowval::parse_array_col;
use super::rowval::resolve_card_price;
use super::rowval::sqlite_value;
use super::rowval::truthy;

/// Best-effort readable text for a `std::thread::JoinHandle::join` panic
/// payload (`Box<dyn Any + Send>` has no `Display` impl).
fn panic_reason(payload: &(dyn std::any::Any + Send)) -> String {
    payload
        .downcast_ref::<&str>()
        .map(|s| (*s).to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic payload".to_string())
}

/// Run the full query + shaping for one cache miss. Errors surface as the
/// route's 500 body, matching Node's catch block.
///
/// Sequential reference implementation — the parallel fast path
/// (`build_body_parallel`) must stay byte-identical to this; that identity is
/// what the collection test suite pins.
pub fn build_body(
    pool: &DbPool,
    p: &CollectionParams,
) -> Result<(Vec<u8>, Option<u64>), String> {
    let (values, total) = build_values(pool, p)?;
    let body = serde_json::to_vec(&values).map_err(|e| e.to_string())?;
    Ok((body, total))
}

/// Query + parity-critical row shaping only (no serialization) — split out of
/// `build_body` so the perf probe can time the stages independently.
pub fn build_values(
    pool: &DbPool,
    p: &CollectionParams,
) -> Result<(Vec<Value>, Option<u64>), String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (filter_sql, params) = filter_clause(p);
    let total = count_total(&conn, p, &filter_sql, &params)?;
    let alloc = if !p.paginated || p.alloc {
        Some(checked_out_allocation(&conn, p.user_id).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let raw = collect_raw_rows(&conn, p, &filter_sql, &params)?;
    let out = (0..raw.len())
        .map(|i| shape_row(raw.row(i), alloc.as_ref()))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((out, total))
}

/// The parallel fast path used by the handler on cache miss.
///
/// The SQLite cursor stays on one connection (one consistent snapshot) for
/// row collection; `checked_out_allocation` overlaps on a second pool
/// connection; shaping + per-row serialization run on scoped worker threads.
/// Each worker serializes its contiguous row range into ONE pooled chunk
/// buffer (iter-18 chunk arena) and the groups are stitched by hand —
/// byte-identical to `serde_json::to_vec` over the whole `Vec<Value>`
/// (`to_writer` shares the element formatter; comma joining is the same code
/// path), pinned by a test against the sequential oracle.
///
/// Kept for the byte-identity oracle, the incompressible-body fallback and
/// the perf probes; the route itself uses `build_body_stream` (memory queue
/// item 3) which never materializes the whole raw body.
pub fn build_body_parallel(
    pool: &Arc<DbPool>,
    p: &CollectionParams,
) -> Result<(Vec<u8>, Option<u64>), String> {
    let BuildInputs { raw_rows, alloc, total } = query_build_inputs(pool, p)?;
    let groups = serialize_groups(&raw_rows, alloc.as_ref())?;
    // RowStore released before stitching (queue item 3, second half): the
    // shaped group buffers are all that's needed from here on.
    drop(raw_rows);
    drop(alloc);
    Ok(shape_and_concat_parallel(groups, total))
}

/// Query stage shared by `build_body_parallel` and `build_body_stream`:
/// count + (overlapped) allocation + raw column collection on ONE connection.
struct BuildInputs {
    raw_rows: RowStore,
    alloc: Option<HashMap<i64, f64>>,
    total: Option<u64>,
}

fn query_build_inputs(pool: &Arc<DbPool>, p: &CollectionParams) -> Result<BuildInputs, String> {
    let conn = pool.get().map_err(|e| e.to_string())?;
    let (filter_sql, params) = filter_clause(p);
    let total = count_total(&conn, p, &filter_sql, &params)?;
    let need_alloc = !p.paginated || p.alloc;

    // Overlap the allocation queries with row collection: second connection,
    // same WAL snapshot semantics as running them sequentially (they were
    // already separate autocommit read statements).
    let alloc_pool = Arc::clone(pool);
    let user_id = p.user_id;
    let (raw_rows, alloc) = if need_alloc {
        std::thread::scope(|s| -> Result<(RowStore, Option<HashMap<i64, f64>>), String> {
            let alloc_handle = s.spawn(move || -> Result<HashMap<i64, f64>, String> {
                let conn = alloc_pool.get().map_err(|e| e.to_string())?;
                checked_out_allocation(&conn, user_id).map_err(|e| e.to_string())
            });
            let raw = collect_raw_rows(&conn, p, &filter_sql, &params)?;
            let a = alloc_handle
                .join()
                .map_err(|e| format!("alloc thread panicked: {}", panic_reason(&e)))??;
            Ok::<_, String>((raw, Some(a)))
        })?
    } else {
        (collect_raw_rows(&conn, p, &filter_sql, &params)?, None)
    };
    Ok(BuildInputs { raw_rows, alloc, total })
}

/// Shape + serialize one contiguous row range `[lo, hi)` into a single
/// pooled chunk buffer (`row,row,...`, no brackets). Shared by the
/// single-threaded and the scoped-worker paths of `serialize_groups`, which
/// keeps both byte-identical to the sequential oracle.
fn serialize_row_range(
    store: &RowStore,
    alloc: Option<&HashMap<i64, f64>>,
    lo: usize,
    hi: usize,
) -> Result<Vec<u8>, String> {
    let mut buf = take_chunk((hi - lo) * CHUNK_ROW_EST_BYTES + 64);
    for r in lo..hi {
        if r > lo {
            buf.push(b',');
        }
        let v = match shape_row(store.row(r), alloc) {
            Ok(v) => v,
            Err(e) => {
                give_chunk(buf);
                return Err(e);
            }
        };
        if let Err(e) = serde_json::to_writer(&mut buf, &v) {
            give_chunk(buf);
            return Err(format!("serialize row {r}: {e}"));
        }
    }
    Ok(buf)
}

/// Shape + serialize stage shared by both builders: worker threads each
/// serialize one contiguous row range into a single pooled chunk buffer.
fn serialize_groups(
    raw_rows: &RowStore,
    alloc: Option<&HashMap<i64, f64>>,
) -> Result<Vec<Vec<u8>>, String> {
    let nthreads = std::thread::available_parallelism()
        .map_or(4, |n| n.get())
        .clamp(1, 4);
    let n = raw_rows.len();
    // Each group buffer holds `row,row,...` for one contiguous row range.
    if n < 4000 || nthreads == 1 {
        return Ok(vec![serialize_row_range(raw_rows, alloc, 0, n)?]);
    }
    let step = n.div_ceil(nthreads);
    let results = std::thread::scope(|s| {
        let handles: Vec<_> = (0..nthreads)
            .map(|t| {
                let lo = t * step;
                let hi = (lo + step).min(n);
                s.spawn(move || serialize_row_range(raw_rows, alloc, lo, hi))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| h.join().map_err(|e| format!("shape thread panicked: {}", panic_reason(&e)))?)
            .collect::<Vec<Result<Vec<u8>, String>>>()
    });
    let mut groups: Vec<Vec<u8>> = Vec::with_capacity(results.len());
    for g in results {
        match g {
            Ok(g) => groups.push(g),
            Err(e) => {
                for done in groups {
                    give_chunk(done);
                }
                return Err(e);
            }
        }
    }
    Ok(groups)
}

/// Concatenate the group buffers into the whole-array serialization and
/// return every buffer to the arena. `serde_json` writes elements back-to-back
/// separated by ',' inside the brackets, so concatenating the group buffers
/// (with ',' between non-empty groups) reproduces the whole-array
/// serialization byte for byte.
fn shape_and_concat_parallel(groups: Vec<Vec<u8>>, total: Option<u64>) -> (Vec<u8>, Option<u64>) {
    let mut body = Vec::with_capacity(groups.iter().map(|g| g.len() + 1).sum::<usize>() + 2);
    body.push(b'[');
    let mut first = true;
    for g in &groups {
        if g.is_empty() {
            continue;
        }
        if !first {
            body.push(b',');
        }
        body.extend_from_slice(g);
        first = false;
    }
    body.push(b']');
    for g in groups {
        give_chunk(g);
    }
    (body, total)
}

/// Outcome of the streaming build (BRIEF memory queue item 3, owner ruling
/// 2026-11-14): the full-collection body is never materialized.
pub enum StreamedBody {
    /// Body stayed under the single-encoding threshold: store raw + lazy gz
    /// exactly like the classic `put` path.
    Small { raw: Vec<u8>, total: Option<u64> },
    /// Body reached the threshold: the multi-member gzip and the Express
    /// body ETag were produced straight from the group stream (no raw body,
    /// no materialized members, no concat).
    Encoded { gz: Vec<u8>, etag: String, raw_len: usize, members: usize, total: Option<u64> },
}

/// Streaming full-body build: query + parallel serialize (identical buffers
/// to `build_body_parallel`, so identical bytes), then the group buffers are
/// consumed one at a time — each slice goes to the incremental SHA1 (the
/// Express-default ETag, same code path as `body_etag`) and to a rolling
/// 4 `MiB-member` gzip encoder (same flate2 write encoder and level 6 as
/// `gzip_at`, so single-member output is byte-identical to a one-shot
/// compression), and the buffer returns to the arena immediately. Peak
/// transient is one full set of group buffers + the retained gz output; the
/// old path also materialized the raw concat and the member copies.
pub fn build_body_stream(
    pool: &Arc<DbPool>,
    p: &CollectionParams,
    single_enc_min: u64,
) -> Result<StreamedBody, String> {
    let BuildInputs { raw_rows, alloc, total } = query_build_inputs(pool, p)?;
    // Cheap estimate of the serialized size (rows × ~1.1 KB) picks the
    // stream path; a shape that ends up under the threshold after all just
    // yields its buffered raw bytes — behaviour is threshold-exact either
    // way, this only avoids compressing bodies `put` would not pre-encode.
    let est = (raw_rows.len() as u64).saturating_mul(CHUNK_ROW_EST_BYTES as u64);
    let groups = serialize_groups(&raw_rows, alloc.as_ref())?;
    // Drop the raw column store before consuming the groups (queue item 3
    // "drop RowStore before stitching"): every worker Arc is joined here, so
    // this frees the whole Value store while the stitcher still has work.
    drop(raw_rows);
    drop(alloc);
    if est < single_enc_min {
        let (body, total) = shape_and_concat_parallel(groups, total);
        return Ok(StreamedBody::Small { raw: body, total });
    }
    Ok(stream_feed(groups, single_enc_min, total))
}

/// Size of one gzip member in the streamed multi-member encoding. Same as
/// `gzip_members`: each member is an independent flate2 gzip stream, so the
/// concatenation gunzips to the raw body and one-member output is
/// byte-identical to a one-shot `gzip_at`.
const MEMBER: usize = 4 << 20;

/// Incremental raw-body sink for `stream_feed`: every fed slice goes to the
/// incremental SHA1 (the Express-default ETag, same code path as `body_etag`)
/// and to a rolling 4 `MiB-member` gzip encoder (same flate2 write encoder and
/// level 6 as `gzip_at`), while the raw bytes stay buffered only as long as
/// the body could still land under the single-encoding threshold.
///
/// Encapsulates the hash/compress/threshold state machine so `stream_feed`
/// itself stays a simple group walk.
struct BodyStitcher {
    total: Option<u64>,
    threshold: usize,
    hasher: sha1::Sha1,
    raw_len: usize,
    /// Buffered raw bytes while the body could still land under `threshold`
    /// (the classic raw + lazy-gz storage shape); dropped once exceeded.
    small: Option<Vec<u8>>,
    gz: Vec<u8>,
    enc: Option<flate2::write::GzEncoder<Vec<u8>>>,
    member_bytes: usize,
    members: usize,
}

impl BodyStitcher {
    fn new(threshold: u64, total: Option<u64>) -> Self {
        use flate2::write::GzEncoder;
        Self {
            total,
            threshold: threshold as usize,
            hasher: <sha1::Sha1 as sha1::Digest>::new(),
            raw_len: 0,
            small: Some(Vec::new()),
            gz: Vec::new(),
            enc: Some(GzEncoder::new(Vec::new(), flate2::Compression::new(6))),
            member_bytes: 0,
            members: 0,
        }
    }

    /// Feed one slice of the logical raw body to hash + compress + small.
    fn feed(&mut self, slice: &[u8]) {
        use sha1::Digest;
        use std::io::Write;
        self.hasher.update(slice);
        let new_len = self.raw_len + slice.len();
        if let Some(s) = self.small.as_mut() {
            if new_len < self.threshold {
                s.extend_from_slice(slice);
            } else {
                self.small = None;
            }
        }
        let mut off = 0usize;
        while off < slice.len() {
            self.ensure_encoder();
            // INFALLIBLE: ensure_encoder guarantees an encoder right above
            let e = self.enc.as_mut().expect("encoder started above");
            let take = (MEMBER - self.member_bytes).min(slice.len() - off);
            // INFALLIBLE: writing into an in-memory Vec<u8> cannot fail
            e.write_all(&slice[off..off + take]).expect("vec write");
            self.member_bytes += take;
            off += take;
            if self.member_bytes == MEMBER {
                self.close_member();
            }
        }
        self.raw_len = new_len;
    }

    fn ensure_encoder(&mut self) {
        use flate2::write::GzEncoder;
        if self.enc.is_none() {
            self.enc = Some(GzEncoder::new(Vec::new(), flate2::Compression::new(6)));
            self.member_bytes = 0;
        }
    }

    fn close_member(&mut self) {
        // INFALLIBLE: a member is only closed while its encoder is open
        let done = self.enc.take().expect("encoder open");
        // INFALLIBLE: GzEncoder over Vec<u8> cannot hit an IO error
        self.gz.extend(done.finish().expect("gzip"));
        self.members += 1;
    }

    /// Finish the stream and classify: `Small` while under threshold, else
    /// `Encoded` with the body ETag computed from the incremental hash.
    fn finish(mut self) -> StreamedBody {
        if let Some(e) = self.enc.take() {
            // Final partial member; none is emitted after an exact MEMBER
            // boundary (matches `raw.chunks(MEMBER)` — no trailing empty chunk).
            // INFALLIBLE: GzEncoder over Vec<u8> cannot hit an IO error
            self.gz.extend(e.finish().expect("gzip"));
            self.members += 1;
        }
        if self.raw_len < self.threshold {
            // INFALLIBLE: small is only dropped once raw_len reaches threshold
            let raw = self.small.expect("raw_len < threshold ⇒ buffer never dropped");
            StreamedBody::Small { raw, total: self.total }
        } else {
            StreamedBody::Encoded {
                gz: self.gz,
                etag: etag_from_digest(self.raw_len, <sha1::Sha1 as sha1::Digest>::finalize(self.hasher)),
                raw_len: self.raw_len,
                members: self.members,
                total: self.total,
            }
        }
    }
}

/// Stitch groups straight into (etag, gzip) — see `build_body_stream`.
fn stream_feed(groups: Vec<Vec<u8>>, threshold: u64, total: Option<u64>) -> StreamedBody {
    let mut stitcher = BodyStitcher::new(threshold, total);
    stitcher.feed(b"[");
    let mut first = true;
    for g in &groups {
        if g.is_empty() {
            continue;
        }
        if !first {
            stitcher.feed(b",");
        }
        stitcher.feed(g.as_slice());
        first = false;
    }
    stitcher.feed(b"]");
    for g in groups {
        give_chunk(g);
    }
    stitcher.finish()
}

/// COUNT(*) companion for paginated shapes (same SQL as Node's count query).
fn count_total(
    conn: &rusqlite::Connection,
    p: &CollectionParams,
    filter_sql: &str,
    params: &[rusqlite::types::Value],
) -> Result<Option<u64>, String> {
    if !p.paginated || p.count_zero {
        return Ok(None);
    }
    let sql = format!(
        "SELECT COUNT(*) AS count
         FROM collection c
         JOIN card_cache cc ON c.card_id = cc.id
         {filter_sql}"
    );
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let n: i64 = stmt
        .query_row(rusqlite::params_from_iter(params.iter()), |r| r.get(0))
        .map_err(|e| e.to_string())?;
    Ok(Some(n as u64))
}

// ---------------------------------------------------------------------------
// Row store + chunk arena (iter 18)
// ---------------------------------------------------------------------------

/// Row-major strided store of the raw (unshaped) column values, one row of
/// `ALL_COLS.len()` values per stride. The old `Vec<Vec<Value>>` cost one
/// heap block per row (~27k blocks per full-collection build, all freed back
/// to glibc on every invalidation); the stride makes it one. `Arc` keeps the
/// shared-build `Clone` cheap.
#[derive(Clone)]
struct RowStore {
    vals: Arc<Vec<Value>>,
    width: usize,
}

impl RowStore {
    fn len(&self) -> usize {
        self.vals.len() / self.width
    }
    fn row(&self, r: usize) -> &[Value] {
        let off = r * self.width;
        &self.vals[off..off + self.width]
    }
}

/// Chunk arena (iter 18): a full-collection build serializes ~27k rows. It
/// used to allocate one `Vec<u8>` per row part; instead each worker
/// serializes its whole row range into ONE buffer borrowed from this pool,
/// which survives across builds. That kills the ~54k short-lived allocations
/// per invalidation behind the `collection_full` write-mix p99 tail (656–977 ms
/// at iter 17) and feeds the RSS ratchet (iter 15/16) far less: only the
/// final stitched body the cache keeps is a fresh allocation.
const CHUNK_KEEP_MAX_CAP: usize = 32 << 20;
// Memory queue item 3 (BRIEF, owner ruling 2026-11-14): the arena holds at
// most ONE full-build set (4 workers × a full-collection body spread across
// them, ≈28 MB) — with one build in flight there is no second build to feed,
// and hoarding two sets was pure retained ratchet.
const CHUNK_POOL_MAX_BUFFERS: usize = 4;
const CHUNK_POOL_MAX_BYTES: u64 = 32 << 20;
/// Per-row serialization-size estimate used to pre-size buffers (full
/// collection runs ≈1 KB/row).
const CHUNK_ROW_EST_BYTES: usize = 1152;

static CHUNK_POOL: Mutex<Vec<Vec<u8>>> = Mutex::new(Vec::new());
static CHUNK_POOL_BYTES: AtomicU64 = AtomicU64::new(0);

/// Borrow a serialize buffer with at least `desired` capacity, preferring the
/// smallest pooled buffer that fits (best fit) so the big full-build buffers
/// stay reserved for full-build shapes.
fn take_chunk(desired: usize) -> Vec<u8> {
    let mut pool = CHUNK_POOL.guard();
    let mut best: Option<usize> = None;
    for (i, b) in pool.iter().enumerate() {
        if b.capacity() >= desired && !best.is_some_and(|j| b.capacity() >= pool[j].capacity()) {
            best = Some(i);
        }
    }
    match best {
        Some(i) => {
            let mut b = pool.swap_remove(i);
            CHUNK_POOL_BYTES.fetch_sub(b.capacity() as u64, Ordering::Relaxed);
            b.clear();
            b
        }
        None => Vec::with_capacity(desired),
    }
}

/// Return a serialize buffer for a later build to reuse. Oversized buffers
/// and retention beyond the pool budget are dropped to the allocator instead
/// of being hoarded.
fn give_chunk(mut buf: Vec<u8>) {
    let cap = buf.capacity();
    if cap == 0 || cap > CHUNK_KEEP_MAX_CAP {
        return;
    }
    if CHUNK_POOL_BYTES.fetch_add(cap as u64, Ordering::Relaxed) + cap as u64 > CHUNK_POOL_MAX_BYTES {
        CHUNK_POOL_BYTES.fetch_sub(cap as u64, Ordering::Relaxed);
        return;
    }
    buf.clear();
    let mut pool = CHUNK_POOL.guard();
    if pool.len() >= CHUNK_POOL_MAX_BUFFERS {
        drop(pool);
        CHUNK_POOL_BYTES.fetch_sub(cap as u64, Ordering::Relaxed);
        return;
    }
    pool.push(buf);
}

#[cfg(test)]
fn chunk_pool_len() -> usize {
    CHUNK_POOL.guard().len()
}

/// Step the main SELECT, returning the raw (unshaped) column values per row.
fn collect_raw_rows(
    conn: &rusqlite::Connection,
    p: &CollectionParams,
    filter_sql: &str,
    params: &[rusqlite::types::Value],
) -> Result<RowStore, String> {
    let mut sql = format!("{SELECT_BODY}\n      {filter_sql}\n      ORDER BY c.added_at DESC, c.id DESC");
    let mut params: Vec<rusqlite::types::Value> = params.to_vec();
    if p.paginated {
        sql.push_str("\n      LIMIT ? OFFSET ?");
        params.push(rusqlite::types::Value::Integer(p.limit));
        params.push(rusqlite::types::Value::Integer(p.offset));
    }
    let mut stmt = conn.prepare_cached(&sql).map_err(|e| e.to_string())?;
    let mut rows = stmt.query(rusqlite::params_from_iter(params.iter())).map_err(|e| e.to_string())?;
    let mut vals: Vec<Value> = Vec::with_capacity(ALL_COLS.len() * 512);
    while let Some(row) = rows.next().map_err(|e| e.to_string())? {
        for i in 0..ALL_COLS.len() {
            vals.push(sqlite_value(row, i).map_err(|e| e.to_string())?);
        }
    }
    Ok(RowStore { vals: Arc::new(vals), width: ALL_COLS.len() })
}

/// Parity-critical single-row shaping (`parseCardRow` + `applyProxyRarity` +
/// `resolveCardPrice` + `checkedOutAllocation`). Shared by the sequential and
/// parallel paths so the shaping logic lives in exactly one place.
fn shape_row(raw: &[Value], alloc: Option<&HashMap<i64, f64>>) -> Result<Value, String> {
    // INFALLIBLE: names are literals drawn from ALL_COLS, so they always hit.
    let idx = |name: &str| ALL_COLS.iter().position(|c| *c == name).expect("column in ALL_COLS");
    let is_proxy = &raw[idx("is_proxy")];
    let printing = &raw[idx("printing")];
    let rarity_raw = &raw[idx("rarity")];

    let mut obj = Map::with_capacity(ALL_COLS.len() + 2);
    for (i, name) in ALL_COLS.iter().enumerate() {
        let v = match *name {
            "is_proxy" => Value::from(i64::from(truthy(is_proxy))),
            "rarity" => {
                if truthy(is_proxy) {
                    Value::String("Proxy".into())
                } else {
                    rarity_raw.clone()
                }
            }
            "subtypes" | "types" | "color_identity" => parse_array_col(&raw[i])?,
            "price_trend" => resolve_card_price(
                is_proxy,
                printing,
                &raw[idx("price_trend")],
                &raw[idx("price_normal")],
                &raw[idx("price_holofoil")],
            ),
            _ => raw[i].clone(),
        };
        obj.insert((*name).to_string(), v);
    }
    // applyProxyRarity appends base_rarity as a brand-new key (the SELECT
    // has no base_rarity column), landing it after the row keys.
    obj.insert("base_rarity".to_string(), rarity_raw.clone());
    if let Some(alloc) = &alloc {
        obj.insert(
            "checked_out_qty".to_string(),
            alloc
                .get(&raw[idx("entry_id")].as_i64().unwrap_or(-1))
                .map_or(Value::from(0), |q| json_num(*q)),
        );
    }
    Ok(Value::Object(obj))
}

#[cfg(test)]
mod perf_probe {
    //! Ignored stage-timing probe for the full (unpaginated) collection build
    //! against the real DB copy: `SCRYBOX_DB_PATH=... cargo test --lib --
    //! --ignored --nocapture perf_probe`. Not part of `cargo test` default run.
    use super::*;
    use std::time::Instant;

    #[test]
    #[ignore = "perf probe: needs SCRYBOX_DB_PATH pointing at the prod DB copy"]
    fn full_build_stage_timings() {
        let Ok(path) = std::env::var("SCRYBOX_DB_PATH") else {
            eprintln!("skip: SCRYBOX_DB_PATH unset");
            return;
        };
        let pool = DbPool::open(&path, 4).expect("open pool");
        let user_id = std::env::var("SCRYBOX_PROBE_USER").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let p = CollectionParams {
            user_id,
            is_trade: None,
            card_id: None,
            paginated: false,
            limit: 100,
            offset: 0,
            alloc: false,
            count_zero: false,
            qs: String::new(),
        };
        for round in 0..3 {
            let t0 = Instant::now();
            let (vals, _total) = build_values(&pool, &p).unwrap();
            let t1 = Instant::now();
            let body = serde_json::to_vec(&vals).unwrap();
            let t2 = Instant::now();
            let _etag = body_etag(&body);
            let t3 = Instant::now();
            let gz6 = gzip_at(&body, 6);
            let t4 = Instant::now();
            let gz3 = gzip_at(&body, 3);
            let t5 = Instant::now();
            let gz1 = gzip_at(&body, 1);
            let t6 = Instant::now();
            let par = {
                let pool = Arc::new(DbPool::open(&path, 4).unwrap());
                let (b, _t) = build_body_parallel(&pool, &p).unwrap();
                assert_eq!(b, body, "parallel build must be byte-identical");
                b.len()
            };
            let t7 = Instant::now();
            println!(
                "round {round}: rows={} raw={}MB | values={:?} to_vec={:?} etag={:?} gz6={:?}({}MB) gz3={:?}({}MB) gz1={:?}({}MB) total={:?} | parallel_build={:?}",
                vals.len(),
                body.len() / 1_048_576,
                t1 - t0,
                t2 - t1,
                t3 - t2,
                t4 - t3,
                gz6.len() / 1_048_576,
                t5 - t4,
                gz3.len() / 1_048_576,
                t6 - t5,
                gz1.len() / 1_048_576,
                t6 - t0,
                t7 - t6,
            );
            let _ = par;
        }
    }

    #[test]
    #[ignore = "perf probe: needs SCRYBOX_DB_PATH pointing at the prod DB copy"]
    fn full_build_substage_timings() {
        let Ok(path) = std::env::var("SCRYBOX_DB_PATH") else { eprintln!("skip"); return };
        let pool = DbPool::open(&path, 8).expect("open pool");
        let user_id = std::env::var("SCRYBOX_PROBE_USER").ok().and_then(|v| v.parse().ok()).unwrap_or(1);
        let p = CollectionParams { user_id, is_trade: None, card_id: None, paginated: false,
            limit: 100, offset: 0, alloc: false, count_zero: false, qs: String::new() };
        for round in 0..3 {
            let t0 = Instant::now();
            let (filter_sql, params) = filter_clause(&p);
            let conn = pool.get().unwrap();
            let mut sql = format!("{SELECT_BODY}\n      {filter_sql}\n      ORDER BY c.added_at DESC, c.id DESC");
            if p.paginated { sql.push_str("\n      LIMIT ? OFFSET ?"); }
            let mut stmt = conn.prepare_cached(&sql).unwrap();
            let mut raw_rows: Vec<Vec<Value>> = Vec::new();
            {
                let mut rows = stmt.query(rusqlite::params_from_iter(params.iter())).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    let mut raw = Vec::with_capacity(ALL_COLS.len());
                    for i in 0..ALL_COLS.len() { raw.push(sqlite_value(row, i).unwrap()); }
                    raw_rows.push(raw);
                }
            }
            drop(stmt);
            let t1 = Instant::now();
            let _alloc = checked_out_allocation(&conn, p.user_id).unwrap();
            let t2 = Instant::now();
            // shape sequentially (copy of build_values loop)
            let idx = |name: &str| ALL_COLS.iter().position(|c| *c == name).unwrap();
            let shape_row = |raw: &Vec<Value>| -> Value {
                let is_proxy = &raw[idx("is_proxy")];
                let printing = &raw[idx("printing")];
                let rarity_raw = &raw[idx("rarity")];
                let mut obj = Map::with_capacity(ALL_COLS.len() + 2);
                for (i, name) in ALL_COLS.iter().enumerate() {
                    let v = match *name {
                        "is_proxy" => Value::from(if truthy(is_proxy) { 1 } else { 0 }),
                        "rarity" => if truthy(is_proxy) { Value::String("Proxy".into()) } else { rarity_raw.clone() },
                        "subtypes" | "types" | "color_identity" => parse_array_col(&raw[i]).unwrap(),
                        "price_trend" => resolve_card_price(is_proxy, printing, &raw[idx("price_trend")], &raw[idx("price_normal")], &raw[idx("price_holofoil")]),
                        _ => raw[i].clone(),
                    };
                    obj.insert((*name).to_string(), v);
                }
                obj.insert("base_rarity".to_string(), rarity_raw.clone());
                Value::Object(obj)
            };
            let vals: Vec<Value> = raw_rows.iter().map(shape_row).collect();
            let t3 = Instant::now();
            // parallel shape+serialize via thread::scope chunks
            let nthreads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4).min(4);
            let chunk = raw_rows.len().div_ceil(nthreads);
            let parts: Vec<Vec<u8>> = std::thread::scope(|s| {
                let handles: Vec<_> = raw_rows.chunks(chunk).map(|chunk_rows| {
                    s.spawn(move || chunk_rows.iter().map(shape_row).map(|v| serde_json::to_vec(&v).unwrap()).collect::<Vec<_>>())
                }).collect();
                handles.into_iter().map(|h| h.join().unwrap()).flatten().collect()
            });
            let t4 = Instant::now();
            let mut par_body = Vec::new();
            par_body.push(b'[');
            for (i, part) in parts.iter().enumerate() {
                if i > 0 { par_body.push(b','); }
                par_body.extend_from_slice(part);
            }
            par_body.push(b']');
            let par_bytes = par_body;
            let seq_body = serde_json::to_vec(&vals).unwrap();
            let t5 = Instant::now();
            // parallel gzip members over seq_body
            let gz_par = {
                let chunk = seq_body.len().div_ceil(nthreads);
                let members: Vec<Vec<u8>> = std::thread::scope(|s| {
                    let handles: Vec<_> = seq_body.chunks(chunk).map(|c| s.spawn(move || gzip_at(c, 6))).collect();
                    handles.into_iter().map(|h| h.join().unwrap()).collect()
                });
                members.concat()
            };
            let t6 = Instant::now();
            assert_eq!(seq_body, par_bytes, "parallel body must be byte-identical");
            println!(
                "round {round}: raw_rows={:?} alloc={:?} shape_seq={:?} par_shape_tovec={:?} stitch_ser={:?} gzmulti={:?} (gz {}MB -> {}MB)",
                t1 - t0, t2 - t1, t3 - t2, t4 - t3, t5 - t4, t6 - t5,
                seq_body.len() / 1_048_576, gz_par.len() / 1_048_576,
            );
        }
    }
}

#[cfg(test)]
mod chunk_arena {
    //! Iter-18 chunk arena: pooled serialize buffers for `build_body_parallel`.

    use super::*;

    #[test]
    fn pooled_buffers_are_reused_empty_and_capped() {
        // The arena relies on `to_writer(&mut Vec<u8>)` producing the exact
        // bytes `to_vec` produces (the sequential oracle uses `to_vec`).
        let vs = vec![
            serde_json::json!(1.5),
            serde_json::json!(-0.125),
            serde_json::json!(1234.5678),
            serde_json::json!({"a": [1, null, true], "b": 0.0, "c": -0.0}),
            serde_json::json!("Ünïcode & \"quoted\" <c> — 東京"),
        ];
        for v in &vs {
            let mut buf = Vec::new();
            serde_json::to_writer(&mut buf, v).unwrap();
            assert_eq!(buf, serde_json::to_vec(v).unwrap(), "to_writer bytes must match to_vec");
        }
        // Returned buffers come back cleared with capacity intact (reuse),
        // best-fit preferring the smallest sufficient buffer.
        let big = take_chunk(1 << 20);
        let cap = big.capacity();
        let mut big = big;
        big.extend_from_slice(b"dirt-dirt-dirt");
        give_chunk(big);
        let reused = take_chunk(1024);
        assert!(reused.is_empty(), "returned buffers arrive cleared");
        assert!(reused.capacity() >= cap, "best-fit must hand back the pooled capacity");
        give_chunk(reused);
        // Retention stops at the buffer cap; extras drop to the allocator.
        for _ in 0..(CHUNK_POOL_MAX_BUFFERS + 4) {
            give_chunk(Vec::with_capacity(64));
        }
        assert!(
            chunk_pool_len() <= CHUNK_POOL_MAX_BUFFERS,
            "pool must stop at the buffer cap: {} > {}",
            chunk_pool_len(),
            CHUNK_POOL_MAX_BUFFERS
        );
    }
}

#[cfg(test)]
mod stream_build {
    //! Memory queue item 3 (BRIEF, owner ruling 2026-11-14): the streaming
    //! stitcher feeds the group buffers straight into the incremental SHA1
    //! (Express body ETag) and the rolling 4 `MiB-member` gzip encoder — the
    //! whole raw body, the member copies and the gz concat never exist.

    use super::*;
    use std::io::Write;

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
            StreamedBody::Encoded { gz, etag, raw_len, members, total } => {
                assert_eq!(raw_len, oracle.len());
                assert_eq!(total, Some(3));
                assert_eq!(members, 1);
                assert_eq!(gunzip_bytes(&gz).unwrap(), oracle, "streamed gz must inflate to the oracle bytes");
                assert_eq!(etag, body_etag(oracle), "streamed etag must equal body_etag(oracle)");
            }
            StreamedBody::Small { .. } => panic!("threshold 1 must yield the encoded arm"),
        }
    }

    #[test]
    fn threshold_edge_selects_small_vs_encoded_exactly() {
        // raw = "[ab,cd]" → 7 bytes.
        let mk = || groups_of(&[b"ab", b"cd"]);
        match stream_feed(mk(), 7, None) {
            StreamedBody::Encoded { raw_len, .. } => assert_eq!(raw_len, 7, "raw_len == threshold ⇒ encoded (matches put's >=)"),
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
        let chunks: Vec<String> = (0..500).map(|i| format!("{{\"n\":{i},\"s\":\"{:0>40}\"}}", i * 7)).collect();
        let joined: Vec<&[u8]> = chunks.iter().map(|c| c.as_bytes()).collect();
        let oracle_str = format!("[{}]", chunks.join(","));
        let oracle = oracle_str.as_bytes();
        match stream_feed(groups_of(&joined), 1, None) {
            StreamedBody::Encoded { gz, .. } => assert_eq!(gz, one_shot_gzip(oracle), "single member must be byte-identical to one-shot gzip_at"),
            StreamedBody::Small { .. } => panic!(),
        }
    }

    #[test]
    fn members_split_at_4mib_boundaries_with_no_trailing_empty() {
        const M: usize = 4 << 20;
        // raw = "[" + a*(M-2) + "]" → exactly 4 MiB ⇒ ONE member (no trailing
        // empty member after an exact boundary, matching raw.chunks(MEMBER)).
        match stream_feed(groups_of(&[vec![b'a'; M - 2].as_slice()]), 1, None) {
            StreamedBody::Encoded { gz, members, raw_len, .. } => {
                assert_eq!(raw_len, M);
                assert_eq!(members, 1, "exact member multiple must not emit a trailing empty member");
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
            StreamedBody::Encoded { gz, members, raw_len, .. } => {
                assert_eq!(raw_len, oracle.len());
                assert_eq!(members, oracle.len().div_ceil(M), "members must split at exact 4 MiB raw boundaries");
                assert_eq!(gunzip_bytes(&gz).unwrap(), oracle, "multi-member concat must inflate to the exact raw bytes");
            }
            StreamedBody::Small { .. } => panic!(),
        }
    }

    #[test]
    fn empty_and_single_group_shapes() {
        match stream_feed(Vec::new(), 1, None) {
            StreamedBody::Encoded { gz, etag, raw_len, members, .. } => {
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
            "k1".to_string(),
            5i64,
            EncodedBody { gz: gz.clone(), etag: etag.clone(), raw_len: raw.len() },
            StoreMeta { total: Some(9), cost: Duration::from_millis(10) },
        );
        assert!(e.raw.is_none(), "streamed large entry must not keep raw");
        assert_eq!(e.raw_len, raw.len());
        assert_eq!(e.etag, etag);
        assert_eq!(e.bytes(), gz.len() as u64, "budget counts only the stored encoding");
        assert_eq!(gunzip_bytes(&gz).unwrap(), raw);
        // Identity client path inflates deterministically to the raw bytes.
        assert_eq!(&e.raw_body().await.unwrap()[..], &raw[..]);
        assert_eq!(cache.computes(), 1, "put_encoded counts as one computed body");
        // LRU budget accounting sees the gz bytes: budget for exactly one
        // entry ⇒ the second evicts the first.
        cache.max_bytes.store(gz.len() as u64 + 64, Ordering::Relaxed);
        let _e2 = cache.put_encoded(
            "k2".to_string(),
            5i64,
            EncodedBody { gz: gz.clone(), etag: etag.clone(), raw_len: raw.len() },
            StoreMeta { total: None, cost: Duration::from_millis(10) },
        );
        let inner = cache.inner.guard();
        assert!(!inner.entries.contains_key("k1"), "gz bytes must count toward eviction");
        assert!(inner.entries.contains_key("k2"));
    }

    #[test]
    fn owner_bounds_guards() {
        // BRIEF memory queue item 3 (owner ruling 2026-11-14): one full
        // build at a time; the arena holds at most one full-build set.
        assert_eq!(CollectionCache::new().builds.available_permits(), 1, "one concurrent full build");
        assert!(CHUNK_POOL_MAX_BYTES <= 32 << 20, "chunk pool must stay ≤ one full set (32 MiB), got {}", CHUNK_POOL_MAX_BYTES);
        assert!(CHUNK_POOL_MAX_BUFFERS <= 4, "chunk pool must hold ≤ one 4-worker build set, got {}", CHUNK_POOL_MAX_BUFFERS);
        assert!(CHUNK_KEEP_MAX_CAP <= 32 << 20);
    }
}

