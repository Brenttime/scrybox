//! Express-default `ETag` computation and the gzip codecs the cache stores.

use std::sync::OnceLock;
use std::time::{SystemTime, UNIX_EPOCH};

use bytes::Bytes;

/// Process boot id, formatted the way Node's `Date.now().toString(36)`.
fn boot_id() -> &'static str {
    static BOOT: OnceLock<String> = OnceLock::new();
    BOOT.get_or_init(|| {
        let ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        to_base36(ms)
    })
}

fn to_base36(mut n: u64) -> String {
    const DIGITS: &[u8; 36] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    if n == 0 {
        return "0".into();
    }
    let mut out = Vec::new();
    while n > 0 {
        out.push(DIGITS[(n % 36) as usize]);
        n /= 36;
    }
    out.reverse();
    // INFALLIBLE: bytes come only from the ASCII DIGITS table
    String::from_utf8(out).expect("base36 digits are ASCII")
}

/// W/"col-{boot}-{rev}-{user}-{qh}" — same shape as
/// `utils/collectionEtag.js`. `qh_input` is what Node hashes: the
/// `originalUrl` sliced after the first
/// '?' (the whole URL when there is no '?').
pub(crate) fn collection_etag(rev: i64, user_id: i64, qh_input: &str) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(qh_input.as_bytes());
    let enc = base64::Engine::encode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        h.finalize(),
    );
    let qh = &enc[..16.min(enc.len())];
    format!("W/\"col-{}-{rev}-{user_id}-{qh}\"", boot_id())
}

/// Express's *default* `ETag`, what `res.json()` stamps on every response
/// the route does not tag itself (the etag npm package, weak form):
/// `W/"{byteLength:hex}-{base64(sha1(body))[0..27]}"`. Reproduced exactly so a
/// conditional GET on an untagged path (notably the ~27 MB unpaginated read)
/// can be answered 304 from the cache instead of shipping the body.
pub fn body_etag(raw: &[u8]) -> String {
    use sha1::{Digest, Sha1};
    let mut h = Sha1::new();
    h.update(raw);
    etag_from_digest(raw.len(), h.finalize())
}

/// `body_etag` shared tail: base64(sha1 digest) → `W/"{len:x}-{27 chars}"`.
/// The streaming build (memory queue item 3) hashes incrementally and must
/// format the tag through this exact code path.
pub(crate) fn etag_from_digest(len: usize, digest: impl AsRef<[u8]>) -> String {
    let digest =
        base64::Engine::encode(&base64::engine::general_purpose::STANDARD, digest.as_ref());
    format!("W/\"{:x}-{}\"", len, &digest[..27.min(digest.len())])
}

/// Node: `inm.split(',').some(t => t.trim() === tag || t.trim() === '*')`.
pub(crate) fn etag_matches(inm: Option<&str>, tag: &str) -> bool {
    let Some(inm) = inm else { return false };
    inm.split(',').any(|t| {
        let t = t.trim();
        t == tag || t == "*"
    })
}

/// Inflate a (possibly multi-member) gzip body back to the exact raw bytes.
/// Multi-member matters: [`gzip_members`] concatenates independently
/// compressed members, and a plain `GzDecoder` would stop after the first.
pub(crate) fn gunzip_bytes(gz: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::Read;
    let mut out = Vec::new();
    flate2::bufread::MultiGzDecoder::new(gz).read_to_end(&mut out)?;
    Ok(out)
}

pub(crate) fn gzip_bytes(raw: &[u8]) -> Bytes {
    Bytes::from(gzip_at(raw, 6))
}

pub(crate) fn gzip_at(raw: &[u8], level: u32) -> Vec<u8> {
    use flate2::write::GzEncoder;
    use flate2::Compression;
    use std::io::Write;
    let mut enc = GzEncoder::new(Vec::new(), Compression::new(level));
    // INFALLIBLE: the writer is an in-memory Vec<u8>, writes cannot fail
    enc.write_all(raw).expect("vec write");
    // INFALLIBLE: GzEncoder over Vec<u8> cannot hit an IO error
    enc.finish().expect("gzip")
}

/// Multi-member gzip (the pigz technique): independently compressed
/// members concatenated. Any conformant gunzip (browsers, curl, undici)
/// transparently decompresses the concatenation, and the members compress
/// in parallel — 26 MB of full-collection JSON drops from ~310 ms to ~150 ms
/// on 4 cores while keeping the same deflate level (6) as Node's zlib default.
pub(crate) fn gzip_members(raw: &[u8], level: u32) -> Vec<u8> {
    const MEMBER: usize = 4 << 20; // 4 MB per member
    if raw.len() <= MEMBER {
        return gzip_at(raw, level);
    }
    let nthreads = std::thread::available_parallelism()
        .map_or(4, std::num::NonZeroUsize::get)
        .min(8);
    let chunks: Vec<&[u8]> = if raw.len() / nthreads >= MEMBER {
        raw.chunks(MEMBER).collect()
    } else {
        raw.chunks(raw.len().div_ceil(nthreads)).collect()
    };
    let members: Vec<Vec<u8>> = std::thread::scope(|s| {
        let handles: Vec<_> = chunks
            .iter()
            .map(|c| s.spawn(move || gzip_at(c, level)))
            .collect();
        // INFALLIBLE: member threads run only `gzip_at`, whose fallible steps
        // are already-justified infallible writes into in-memory Vecs; a join
        // error would mean OOM-killed workers, a no-recoverable-path state.
        handles
            .into_iter()
            .map(|h| h.join().expect("gzip member thread"))
            .collect()
    });
    let total: usize = members.iter().map(Vec::len).sum();
    let mut out = Vec::with_capacity(total);
    for m in members {
        out.extend_from_slice(&m);
    }
    out
}

/// compression@1.x behaviour: gzip when Accept-Encoding offers it and the
/// body clears the 1 KB threshold.
pub(crate) fn wants_encoding(ae: Option<&str>, needle: &str, len: usize) -> bool {
    len >= 1024 && ae.is_some_and(|a| a.to_ascii_lowercase().contains(needle))
}
