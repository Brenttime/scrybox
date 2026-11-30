//! Port of `GET /api/collection` (server.js:1112) to Rust.
//!
//! Node's handler builds one JSON string per request: full-collection
//! responses are >20 MB, `res.json()` re-stringifies them, and Express
//! recomputes a weak SHA1 ETag over the bytes on every hit while the
//! underlying `collection` rows change only on writes.
//!
//! This port mirrors `collection.js` shape-for-shape rather than
//! "optimising": SQL text, column sets, filter order, the JS Number coercion
//! semantics behind price buckets (NaN vs 0 is observable), the
//! `checked_out_qty` allocation walk and the Express-default ETag are all
//! kept exactly. The differences are deliberately invisible:
//!
//!   - the body bytes are computed once per key and shared (raw + gzip),
//!     which is what Node's in-process cache object was *meant* to do — its
//!     `Map` was just never consulted on the hot path;
//!   - the response carries the *same* ETag Express would have produced
//!     (base64(sha1 digest), weak when the length exceeds the 1 KB threshold
//!     at which Express switches to the weak form), so browsers keep their
//!     cached copies across the port and `If-None-Match` still 304s;
//!   - the Node handler's per-key `inflight` promise map (one shared build
//!     per key, settled via `finally` whether it resolved or rejected) is
//!     mirrored by an `inflight` map of `OnceCell`s whose slot is reclaimed
//!     by a RAII guard even if the compute panics (crate::flight).
//!
//! Module map: [`params`] (query parsing + SQL fragments), [`rowval`] (SQL
//! value -> JSON coercion), [`alloc`] (deck checkout walk), [`build`]
//! (parallel/streamed body construction), [`cache`] (encoded-body store +
//! single-flight), [`refresher`] (background generation refresher, idle
//! trim, allocator tuning), [`etag`] (Express-default ETag + gzip),
//! [`handler`] (the route).

mod alloc;
mod build;
mod cache;
mod etag;
mod handler;
mod params;
mod refresher;
mod rowval;

pub use build::build_body;
pub use build::build_body_parallel;
pub use build::build_body_stream;
pub use build::build_values;
pub use build::StreamedBody;
pub use cache::CollectionCache;
pub use cache::RevPair;
pub use cache::DECK_MISSING;
pub use cache::NO_DECK;
pub use etag::body_etag;
pub use handler::handle;
pub use params::parse_params;
pub use params::CollectionParams;
pub use refresher::spawn_idle_trim_timer;
pub use refresher::spawn_refresher;
pub use refresher::tune_allocator;

pub(crate) use super::util::js_parse_int;
pub(crate) use cache::TRIM_DIRTY_BYTES;
pub(crate) use etag::etag_matches;
pub(crate) use etag::gzip_bytes;
pub(crate) use etag::gunzip_bytes;
pub(crate) use etag::wants_encoding;
pub(crate) use refresher::ARENA_MAX_DEFAULT;
pub(crate) use refresher::ALLOC_MMAP_THRESHOLD_BYTES;
pub(crate) use refresher::PREWARM_MIN_COST_MS_DEFAULT;
pub(crate) use refresher::trim_heap;
pub(crate) use rowval::json_num;
pub(crate) use rowval::parse_array_col;
pub(crate) use rowval::resolve_card_price;
pub(crate) use rowval::sqlite_value;
pub(crate) use rowval::truthy;
