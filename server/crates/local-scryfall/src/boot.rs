//! Index boot + router assembly, shared by the standalone `scryfall-api`
//! binary and the in-process engine inside scrybox-server.
//!
//! The file-resolution rules are the sidecar's `main.rs` rules verbatim
//! (same envs, same search order, same log lines); the only addition is
//! [`BootOpts`], so an embedding process can pin the data dir explicitly and
//! switch off the dev-tree fallbacks (a container must never pick up a
//! stray `../default-cards.jsonl.gz`).

use crate::api::{self, AppState, SharedState};
use crate::index::Index;
use crate::prints;
use axum::routing::{get, get_service, post, MethodRouter};
use axum::Router;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;
use tower_http::compression::CompressionLayer;
use tower_http::services::{ServeDir, ServeFile};

/// Where the boot looks for its inputs.
#[derive(Clone, Debug, Default)]
pub struct BootOpts {
    /// `SCRYFALL_DATA_DIR` equivalent (bulk files: default-cards,
    /// oracle-tags, lang map, all-cards, optional sets meta).
    pub data_dir: Option<PathBuf>,
    /// Extra set-metadata dir searched after `SETS_META_DIR` and the data
    /// dir — the vendored `data/` copy (blocks.json, sets-meta.json,
    /// `land_cycles.json`).
    pub vendored_dir: Option<PathBuf>,
    /// Keep the sidecar's dev-tree candidates (`../default-cards.jsonl.gz`,
    /// `/home/brenttime/...`). The standalone bin keeps them; the embedded
    /// engine turns them off.
    pub dev_fallbacks: bool,
    /// Honour the explicit-file envs (`CARDS_JSONL_GZ`,
    /// `ORACLE_TAGS_JSONL_GZ`, `LANG_MAP_JSON_GZ`, `SETS_META_DIR`,
    /// `SCRYFALL_ALL_CARDS_FILE`).
    pub file_envs: bool,
}

impl BootOpts {
    /// The standalone sidecar's behaviour: env-driven, dev fallbacks on.
    pub fn from_env() -> Self {
        Self {
            data_dir: std::env::var("SCRYFALL_DATA_DIR").ok().map(PathBuf::from),
            vendored_dir: None,
            dev_fallbacks: true,
            file_envs: true,
        }
    }
}

/// Emit one boot-progress line to stderr, matching the sidecar's `main.rs`
/// output byte-for-byte. Deliberately not `tracing`: this crate's Cargo.toml
/// sits outside the lane's editable set (an out-of-lane sweep reverted the
/// tracing dep once and broke the build), and the standalone bin has no
/// subscriber anyway, so `tracing::info!` would render nothing there.
fn log_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    // Best-effort: a failed stderr write during boot must not abort startup.
    std::io::stderr()
        .lock()
        .write_all(format!("{args}\n").as_bytes())
        .ok();
}

const DEFAULT_CANDIDATES: [&str; 3] = [
    "../default-cards.jsonl.gz",
    "./default-cards.jsonl.gz",
    "/home/brenttime/projects/local-scryfall/default-cards.jsonl.gz",
];

fn env_file(o: &BootOpts, key: &str) -> Option<PathBuf> {
    if !o.file_envs {
        return None;
    }
    std::env::var(key)
        .ok()
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

/// The default-cards bulk file, or None when nothing is on disk yet.
pub fn resolve_cards_path(o: &BootOpts) -> Option<PathBuf> {
    if let Some(p) = env_file(o, "CARDS_JSONL_GZ") {
        return Some(p);
    }
    if let Some(dir) = &o.data_dir {
        let pb = dir.join("default-cards.jsonl.gz");
        if pb.exists() {
            return Some(pb);
        }
    }
    if o.dev_fallbacks {
        for c in DEFAULT_CANDIDATES {
            let pb = PathBuf::from(c);
            if pb.exists() {
                return Some(pb);
            }
        }
    }
    None
}

pub fn resolve_tags_path(o: &BootOpts, cards_path: &Path) -> PathBuf {
    if let Some(p) = env_file(o, "ORACLE_TAGS_JSONL_GZ") {
        return p;
    }
    // sibling of the cards file first, then SCRYFALL_DATA_DIR, then crate/parent dirs, then absolute
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(dir) = &o.data_dir {
        cands.push(dir.join("oracle-tags.jsonl.gz"));
    }
    if let Some(dir) = cards_path.parent() {
        cands.push(dir.join("oracle-tags.jsonl.gz"));
    }
    if o.dev_fallbacks {
        cands.push(PathBuf::from("../oracle-tags.jsonl.gz"));
        cands.push(PathBuf::from("./oracle-tags.jsonl.gz"));
        cands.push(PathBuf::from(
            "/home/brenttime/projects/local-scryfall/oracle-tags.jsonl.gz",
        ));
    }
    for c in cands {
        if c.exists() {
            return c;
        }
    }
    PathBuf::from("oracle-tags.jsonl.gz") // load_tags() will fail -> otag warns + 0 results
}

pub fn resolve_lang_map_path(o: &BootOpts, cards_path: &Path) -> PathBuf {
    // Wave-5 item 3: bulk language side-table (see index::load_langs and
    // scratch/bulk-langs/README-design.md). Same search shape as the tags
    // file; absence is fine (English-slimmed fallback behavior).
    if let Some(p) = env_file(o, "LANG_MAP_JSON_GZ") {
        return p;
    }
    let mut cands: Vec<PathBuf> = Vec::new();
    if let Some(dir) = &o.data_dir {
        cands.push(dir.join("lang_map_full.json.gz"));
    }
    if let Some(dir) = cards_path.parent() {
        cands.push(dir.join("lang_map_full.json.gz"));
    }
    if o.dev_fallbacks {
        cands.push(PathBuf::from("data/lang_map_full.json.gz"));
        cands.push(PathBuf::from(
            "/home/brenttime/projects/local-scryfall/lang_map_full.json.gz",
        ));
    }
    for c in cands {
        if c.exists() {
            return c;
        }
    }
    PathBuf::from("lang_map_full.json.gz")
}

pub fn resolve_blocks_path(o: &BootOpts) -> (PathBuf, PathBuf) {
    // (blocks.json, sets-meta.json) — vendored Scryfall set metadata, see
    // data/gen_sets_meta.py. Env SETS_META_DIR overrides the search dirs.
    let mut dirs: Vec<PathBuf> = Vec::new();
    if o.file_envs {
        if let Ok(d) = std::env::var("SETS_META_DIR") {
            dirs.push(PathBuf::from(d));
        }
    }
    if let Some(d) = &o.data_dir {
        dirs.push(d.clone());
    }
    if let Some(d) = &o.vendored_dir {
        dirs.push(d.clone());
    }
    if o.dev_fallbacks {
        dirs.push(PathBuf::from("data"));
        dirs.push(PathBuf::from("../data"));
        dirs.push(PathBuf::from(
            "/home/brenttime/projects/local-scryfall/scryfall-api/data",
        ));
    }
    for d in dirs {
        let b = d.join("blocks.json");
        let m = d.join("sets-meta.json");
        if b.exists() && m.exists() {
            return (b, m);
        }
    }
    (
        PathBuf::from("data/blocks.json"),
        PathBuf::from("data/sets-meta.json"),
    )
}

fn resolve_side_src(o: &BootOpts) -> Option<PathBuf> {
    // Explicit disable sentinel (SCRYFALL_ALL_CARDS_FILE=none|off|0) so
    // "absent bulk = exact pre-w6a behaviour" can be exercised without
    // deleting the dev fallback file.
    let env = if o.file_envs {
        std::env::var("SCRYFALL_ALL_CARDS_FILE").ok()
    } else {
        None
    };
    if matches!(env.as_deref(), Some("none" | "off" | "0" | "")) {
        return None;
    }
    [
        env.map(PathBuf::from),
        o.data_dir.as_ref().map(|d| d.join("all-cards.jsonl.gz")),
        o.dev_fallbacks.then(|| {
            PathBuf::from("/home/brenttime/projects/local-scryfall-allprints/all-cards.jsonl.gz")
        }),
    ]
    .into_iter()
    .flatten()
    .find(|p| p.exists())
}

/// Build the full memory-resident index exactly as the sidecar's boot did
/// (default-cards + oracle tags + lang map + set meta + `all_cards` side
/// index), logging the same lines. None = no default-cards file found, or it
/// could not be read (missing, corrupt gzip, truncated): the error is logged
/// and callers keep serving the previous index (in-process) or exit (sidecar).
pub fn load_index(o: &BootOpts) -> Option<Index> {
    let path = resolve_cards_path(o)?;
    let t = Instant::now();
    log_line(format_args!("loading index from {}", path.display()));
    let mut ix = match Index::try_load(&path) {
        Ok(ix) => ix,
        Err(e) => {
            log_line(format_args!(
                "cannot load cards jsonl.gz at {}: {e}",
                path.display()
            ));
            return None;
        }
    };
    let tags_path = resolve_tags_path(o, &path);
    let tags_ok = ix.load_tags(&tags_path);
    let lang_map_path = resolve_lang_map_path(o, &path);
    let langs_ok = ix.load_langs(&lang_map_path);
    let (blocks_path, meta_path) = resolve_blocks_path(o);
    let meta_ok = ix.load_set_meta(&blocks_path, &meta_path);

    // Parity w6a: all_cards per-printing side index (price/cn/artist/rarity/
    // finish predicates quantify over ALL printings, incl. gated/variant/
    // promo/foreign rows default-cards omits). Optional: absent file = exact
    // pre-w6a behaviour, so prod without the bulk is unaffected.
    let side_src = resolve_side_src(o);
    let mut side_ms = 0u128;
    if let Some(src) = &side_src {
        let t = Instant::now();
        let stem = side_index_stem(src);
        let cache = src.with_file_name(format!("{stem}.sideidx"));
        if !prints::load_side_cache(&mut ix, &cache, src) && prints::load_side_gz(&mut ix, src) {
            prints::write_side_cache(&ix, &cache, src);
        }
        side_ms = t.elapsed().as_millis();
    }
    log_side_index(&ix, side_ms);
    let tags_status = if tags_ok {
        format!("{} loaded", ix.otags.len())
    } else {
        "NOT LOADED — otag: will warn + 0 results".to_string()
    };
    let meta_status = if meta_ok {
        "loaded"
    } else {
        "MISSING — block/icon fields disabled"
    };
    let langs_status = if langs_ok {
        "loaded"
    } else {
        "NOT LOADED — lang:/in: fall back to the English-slimmed dump"
    };
    let tags_report = SideTableReport {
        status: tags_status.as_str(),
        path: &tags_path,
    };
    let meta_report = SideTableReport {
        status: meta_status,
        path: &meta_path,
    };
    log_boot_readiness(&ix, t.elapsed().as_millis(), &tags_report, &meta_report);
    log_lang_side_table(&ix, langs_status);
    ix.strings.shrink_to_fit();
    release_free_heap();
    Some(ix)
}

/// Load outcome (status text + source path) for one optional side-table,
/// shared by the boot log lines.
struct SideTableReport<'a> {
    status: &'a str,
    path: &'a Path,
}

/// Cache-file stem for the side index: the bulk file's name, or the default
/// bulk name when the path has none.
fn side_index_stem(src: &Path) -> String {
    src.file_name().map_or_else(
        || "all-cards.jsonl".into(),
        |s| s.to_string_lossy().into_owned(),
    )
}

fn log_side_index(ix: &Index, side_ms: u128) {
    log_line(format_args!(
        "all_cards side index: {} ({} printings, {} ms)",
        if ix.side.loaded {
            "loaded"
        } else {
            "ABSENT — price/cn/artist predicates default-cards-only"
        },
        ix.side.prints.len(),
        side_ms,
    ));
}

fn log_boot_readiness(
    ix: &Index,
    elapsed_ms: u128,
    tags: &SideTableReport<'_>,
    meta: &SideTableReport<'_>,
) {
    log_line(format_args!(
        "ready: {} cards in {} ms (oracle tags: {} from {}; set meta: {} from {})",
        ix.cards.len(),
        elapsed_ms,
        tags.status,
        tags.path.display(),
        meta.status,
        meta.path.display(),
    ));
}

fn log_lang_side_table(ix: &Index, langs_status: &str) {
    let max_oracles = ix
        .oracle_lang_idx
        .values()
        .map(roaring::RoaringBitmap::len)
        .max()
        .unwrap_or(0);
    log_line(format_args!(
        "lang side-table: {} ({} langs, {} oracles mapped)",
        langs_status,
        ix.oracle_lang_idx.len(),
        max_oracles,
    ));
}

/// Hand the build's transient heap (parse intermediates, intern maps) back
/// to the OS. glibc keeps freed chunks of every arena mapped until
/// `malloc_trim`; without this the RSS after a (re)build stays near the
/// build peak. No-op off glibc.
pub fn release_free_heap() {
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    {
        extern "C" {
            fn malloc_trim(pad: usize) -> i32;
        }
        // SAFETY: plain libc call, no pointers.
        unsafe {
            malloc_trim(0);
        }
    }
}

pub fn state(ix: Index) -> SharedState {
    Arc::new(AppState {
        ix,
        started: Instant::now(),
    })
}

/// The full route table + static portal Scrybox serves in-process. Empty
/// search pages answer 200 with an empty list on every search path: the
/// in-app callers (card highlight chunks, catalog set-gap tracking) treat a
/// 200-empty page as "no cards", not as an error.
pub fn router(state: SharedState, static_dir: &str) -> Router {
    routes(state, static_dir, get(api::search))
}

/// The standalone `scryfall-api` server's router: identical to [`router`]
/// except that `/cards/search` answers empty pages like api.scryfall.com
/// (404 `not_found` / 422 `validation_error`), so a client written against
/// Scryfall's documented error codes keeps its control flow.
pub fn scryfall_router(state: SharedState, static_dir: &str) -> Router {
    routes(state, static_dir, get(api::search_scryfall))
}

/// The shared route table; `cards_search` is the `/cards/search` handler.
fn routes(state: SharedState, static_dir: &str, cards_search: MethodRouter<SharedState>) -> Router {
    Router::new()
        .route("/api/search", get(api::search))
        .route("/api/cards/search", get(api::search))
        // Scryfall-compatible API aliases: one baseURL swap in the backend
        // (https://api.scryfall.com → this server) has to make the two paths
        // Scrybox actually calls work verbatim.
        .route("/cards/search", cards_search)
        // ...and the card/collection lookups the backend's price refresh and
        // limited mode use. Static routes win over the {id} wildcard.
        .route("/cards/collection", post(api::collection))
        .route("/cards/{*id}", get(api::card))
        .route("/api/suggest", get(api::suggest))
        .route("/api/sets", get(api::sets))
        .route("/api/set/{code}", get(api::set_detail))
        .route("/api/card/{*id}", get(api::card))
        .route("/api/health", get(api::health))
        .route("/api/healthz", get(api::health))
        // Scryfall-style paths: /sets is content-negotiated — JSON clients get
        // the Scryfall /sets envelope, browsers get the 301 to the SPA page;
        // /sets/{code} → detail SPA
        .route("/sets", get(api::sets_list_scryfall))
        .route(
            "/sets/{code}",
            get_service(ServeFile::new(format!("{static_dir}/set.html"))),
        )
        .fallback_service(ServeDir::new(static_dir))
        .layer(CompressionLayer::new().gzip(true).br(true))
        .with_state(state)
}
