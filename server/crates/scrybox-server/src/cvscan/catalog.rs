//! Catalog and model side: ONNX model singletons, embedding catalogs (npz +
//! per-language `.bin`), the idle unload janitor, and on-disk path helpers.

use serde_json::Value;
use std::collections::HashMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use crate::npz::{self, NpyData};
use crate::poison::LockExt;

pub(super) fn model_dir() -> Option<PathBuf> {
    match std::env::var_os("CV_MODEL_DIR") {
        Some(d) if !d.is_empty() => Some(PathBuf::from(d)),
        // path.join(__dirname, '..', 'data', 'models') — backend/data/models.
        _ => std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|p| p.join("../../../data/models")))
            .filter(|p| p.exists()),
    }
}

/// `catalog.js` / `modelAssets` `MODEL_DIR` twin for the build routes.
pub fn model_dir_pub() -> Option<PathBuf> {
    model_dir()
}

/// catalog.js `suffix(lang)` (display-name form).
pub fn suffix_lang(lang: &str) -> String {
    suffix(if lang.is_empty() { None } else { Some(lang) })
}

fn suffix(lang: Option<&str>) -> String {
    match lang {
        None => String::new(),
        Some(l) if l == "en" || l == "English" || l.is_empty() => String::new(),
        Some(l) => format!("-{}", l.to_lowercase()),
    }
}

fn local_bin(dir: &Path, game: &str, lang: Option<&str>) -> PathBuf {
    dir.join(format!("milo-{game}{}-local.bin", suffix(lang)))
}
fn local_meta(dir: &Path, game: &str, lang: Option<&str>) -> PathBuf {
    dir.join(format!("milo-{game}{}-local.json", suffix(lang)))
}
fn catalog_path(dir: &Path, game: &str) -> PathBuf {
    dir.join(format!("milo-{game}.npz"))
}

fn has_local(dir: &Path, game: &str, lang: Option<&str>) -> bool {
    local_bin(dir, game, lang).exists() && local_meta(dir, game, lang).exists()
}

/// cvScan.isBuilt(game, lang).
pub fn is_built(game: &str, lang: &str) -> bool {
    let Some(dir) = model_dir() else { return false };
    if !dir.join("cornelius.onnx").exists() || !dir.join("milo.onnx").exists() {
        return false;
    }
    let lang_arg = if lang.is_empty() { None } else { Some(lang) };
    if has_local(&dir, game, lang_arg) {
        return true;
    }
    // Node calls hasLocal(game) with NO lang here — suffix(undefined) === ''.
    has_local(&dir, game, None) || catalog_path(&dir, game).exists()
}

/// cvScan.builtLangs(game): the languages with a catalog OF THEIR OWN, with
/// 'English' riding along (front) when only the published .npz exists.
pub fn built_langs(game: &str) -> Vec<String> {
    let Some(dir) = model_dir() else {
        return vec![];
    };
    // INFALLIBLE: compile-time embedded constant JSON (include_str!).
    let v: Vec<Value> = serde_json::from_str(include_str!("../../../../../shared/languages.json"))
        .expect("shared/languages.json");
    let mut out: Vec<String> = v
        .iter()
        .filter_map(|l| l.get("name").and_then(Value::as_str).map(str::to_string))
        .filter(|l| has_local(&dir, game, Some(l)))
        .collect();
    if !out.iter().any(|l| l == "English") && catalog_path(&dir, game).exists() {
        out.insert(0, "English".into());
    }
    out
}

// ---------------------------------------------------------------------------
// Models (load once; reset to allow retry on failure, like models = null)
// ---------------------------------------------------------------------------

pub(super) struct Models {
    // Session::run needs &mut; one Mutex each serialises concurrent scans
    // the way the intra=1 runtime serialises them internally anyway.
    pub(super) corn: Mutex<ort::session::Session>,
    pub(super) milo: Mutex<ort::session::Session>,
}

static ENV: OnceLock<Result<ort::environment::Environment, String>> = OnceLock::new();
static MODELS: Mutex<Option<Result<Arc<Models>, String>>> = Mutex::new(None);

/// Process-wide ONNX runtime, initialised once from `ORT_DYLIB_PATH`; an
/// unset/undloadable dylib is an `Err` the callers map to the Node-parity
/// error (never a panic).
pub(crate) fn ort_env() -> Result<&'static ort::environment::Environment, String> {
    ENV.get_or_init(|| match std::env::var("ORT_DYLIB_PATH") {
        Ok(p) if !p.is_empty() => ort::init_from(&p)
            .map_err(|e| format!("ort load: {e}"))
            .and_then(|b| b.build().map_err(|e| format!("ort init: {e}"))),
        _ => Err("ORT_DYLIB_PATH unset: cvScan forwards to Node".into()),
    })
    .as_ref()
    .map_err(Clone::clone)
}

pub(super) fn load_models() -> Result<Arc<Models>, String> {
    let mut slot = MODELS.guard();
    if let Some(res) = slot.as_ref() {
        return res.clone();
    }
    let dir = model_dir().ok_or("no CV_MODEL_DIR")?;
    let built = (|| -> Result<Arc<Models>, String> {
        let env = ort_env()?;
        // iter-42 memory queue item 1 (owner ruling 2026-11-13 20:25): CPU
        // memory arena + memory-pattern buffers OFF for the two resident scan
        // sessions. Allocator options only — output tensors stay bit-for-bit
        // identical — but the arena retained freed blocks for the whole
        // process life (MEMORY.md scan_match row, +232 HWM). Node's
        // onnxruntime-node keeps the arena on; the parity battery re-verifies
        // the score bytes with it off, as the ruling mandates.
        let eps = [ort::ep::CPU::default().with_arena_allocator(false).build()];
        let build = |file: PathBuf| -> Result<ort::session::Session, String> {
            let mut b = ort::session::Session::builder(env).map_err(|e| e.to_string())?;
            b = b.with_intra_threads(1).map_err(|e| e.to_string())?;
            b = b.with_inter_threads(1).map_err(|e| e.to_string())?;
            b = b
                .with_parallel_execution(false)
                .map_err(|e| e.to_string())?;
            b = b.with_memory_pattern(false).map_err(|e| e.to_string())?;
            b = b
                .with_execution_providers(&eps)
                .map_err(|e| e.to_string())?;
            b.commit_from_file(file).map_err(|e| e.to_string())
        };
        let corn = build(dir.join("cornelius.onnx"))?;
        let milo = build(dir.join("milo.onnx"))?;
        Ok(Arc::new(Models {
            corn: Mutex::new(corn),
            milo: Mutex::new(milo),
        }))
    })();
    if built.is_err() {
        // Node: .catch(err => { models = null; throw err }) — retry on next call.
        let r = built;
        *slot = None;
        return r;
    }
    *slot = Some(built.clone());
    built
}

// ---------------------------------------------------------------------------
// Catalogs
// ---------------------------------------------------------------------------

/// A file-backed f32 slice: the local `<lang>.bin` embedding table is raw
/// little-endian f32 on disk, so mmap it and let the page cache be the copy
/// (`RssFile`, reclaimable under pressure) instead of heap-doubling on load
/// (iter-42 memory queue item 1, owner ruling 2026-11-13 20:25).
pub struct MmapF32 {
    base: *mut libc::c_void,
    bytes: usize,
    // Keep the fd alive until munmap. Field order matters: _file is declared
    // last so Drop(base/munmap) runs before the File closes.
    _file: std::fs::File,
}

// SAFETY: the mapping is read-only, page-aligned, and independent of any
// thread; two readers observe the same immutable bytes for the File's life.
unsafe impl Send for MmapF32 {}
// SAFETY: same as the Send impl — the mapped bytes are immutable and shared
// readers only ever take &self through Deref to &[f32].
unsafe impl Sync for MmapF32 {}

impl MmapF32 {
    fn map(file: std::fs::File, bytes: usize) -> Result<Self, String> {
        use std::os::unix::io::AsRawFd;
        if bytes == 0 || !bytes.is_multiple_of(size_of::<f32>()) {
            return Err(format!("mmap length {bytes} not f32-aligned"));
        }
        // SAFETY: fd is a live read-only file we keep alive in _file;
        // MAP_PRIVATE prevents any write-back; length matches the verified
        // file size; MAP_FAILED is checked before any use of base.
        let base = unsafe {
            libc::mmap(
                std::ptr::null_mut(),
                bytes,
                libc::PROT_READ,
                libc::MAP_PRIVATE,
                file.as_raw_fd(),
                0,
            )
        };
        if base == libc::MAP_FAILED {
            return Err(format!("mmap: {}", std::io::Error::last_os_error()));
        }
        // mmap hands out page-aligned addresses — always f32-aligned; the
        // check is paranoia against a platform surprise, mapped-or-not.
        if !(base as usize).is_multiple_of(size_of::<f32>()) {
            // SAFETY: base/bytes are the exact successful mmap result above, not yet wrapped in MmapF32, so unmapped exactly once.
            unsafe { libc::munmap(base, bytes) };
            return Err("mmap base not f32-aligned".into());
        }
        Ok(MmapF32 {
            base,
            bytes,
            _file: file,
        })
    }
}

impl Drop for MmapF32 {
    fn drop(&mut self) {
        // SAFETY: MmapF32 owns the mapping created by a successful mmap of `bytes`; Drop runs once and no borrow of the slice outlives self.
        unsafe { libc::munmap(self.base, self.bytes) };
    }
}

impl std::ops::Deref for MmapF32 {
    type Target = [f32];
    fn deref(&self) -> &[f32] {
        // SAFETY: map() checked length divisibility, alignment and success.
        unsafe { std::slice::from_raw_parts(self.base as *const f32, self.bytes / 4) }
    }
}

/// Embedding table: heap-owned (npz path — DEFLATE decode forces a heap
/// buffer) or file-mapped (local .bin path — zero-copy). Deref-coerces to
/// &[f32] everywhere Catalog.cat is consumed.
pub enum CatBuf {
    Owned(Vec<f32>),
    Mapped(Arc<MmapF32>),
}

impl std::ops::Deref for CatBuf {
    type Target = [f32];
    fn deref(&self) -> &[f32] {
        match self {
            CatBuf::Owned(v) => v,
            CatBuf::Mapped(m) => m,
        }
    }
}

impl CatBuf {
    /// Local .bin twin of the Node load: exact same byte-length contract and
    /// little-endian f32 values; mmap first, heap fallback if mmap fails.
    fn from_bin_file(file: std::fs::File, len: usize) -> Result<CatBuf, String> {
        if let Ok(m) = MmapF32::map(file.try_clone().map_err(|e| e.to_string())?, len) {
            return Ok(CatBuf::Mapped(Arc::new(m)));
        }
        let mut buf = Vec::with_capacity(len);
        let mut f = file;
        f.read_to_end(&mut buf).map_err(|e| e.to_string())?;
        Ok(CatBuf::Owned(
            buf.as_chunks::<4>()
                .0
                .iter()
                .map(|c| f32::from_le_bytes(*c))
                .collect(),
        ))
    }
}

/// All catalog ids in ONE packed UTF-8 buffer + u32 offsets (Node's
/// `ids: string[]` for ~110k rows costs ~17 MB of per-String heap churn; one
/// buffer + offsets is one allocation).
#[derive(Default)]
pub struct IdStore {
    buf: String,
    /// Byte offsets into `buf`, len == n + 1 (final entry = `buf.len()`).
    offs: Vec<u32>,
}

impl IdStore {
    pub fn from_vec(v: &[String]) -> IdStore {
        let mut s = String::with_capacity(v.iter().map(String::len).sum());
        let mut offs = Vec::with_capacity(v.len() + 1);
        for id in v {
            offs.push(s.len() as u32);
            s.push_str(id);
        }
        offs.push(s.len() as u32);
        IdStore { buf: s, offs }
    }

    pub fn len(&self) -> usize {
        self.offs.len().saturating_sub(1)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn get(&self, i: usize) -> Option<&str> {
        if i >= self.len() {
            return None;
        }
        self.buf
            .get(self.offs[i] as usize..self.offs[i + 1] as usize)
    }

    pub fn iter(&self) -> impl Iterator<Item = &str> + '_ {
        (0..self.len()).map(move |i| self.get(i).unwrap_or_default())
    }
}

/// One embedding catalog: `n` × `dim` row-major f32 rows (L2-normalised at
/// build time) paired index-wise with `ids`, plus the lazily built per-row
/// `set_id` column used for set-scoped search.
// The pub fields are the read API of the whole cvscan sweep; `set_of` is the
// module-internal lazy memo (rowSets), so mixed visibility is deliberate.
#[expect(
    clippy::partial_pub_fields,
    reason = "set_of is a module-internal lazy memo; every consumer-facing field is pub by design"
)]
pub struct Catalog {
    /// Catalog language name as on disk (`English` for the npz build).
    pub lang: String,
    /// Local per-language `.bin` (true) vs the shared English npz (false).
    pub local: bool,
    /// Number of embedding rows.
    pub n: usize,
    /// Embedding dimension (448 for milo).
    pub dim: usize,
    /// Row-major f32 table of exactly `n * dim` values (mmap-backed for
    /// local `.bin`s — see `load_catalog`'s length contracts).
    pub cat: CatBuf,
    /// Row → card id store (single string arena + offsets).
    pub ids: IdStore,
    /// `rowSets()`: per-row lowercased `card_cache.set_id`, built lazily.
    pub(super) set_of: Mutex<Option<Arc<Vec<Option<String>>>>>,
}

static CATALOGS: Mutex<Option<HashMap<String, Arc<Catalog>>>> = Mutex::new(None);

// ---------------------------------------------------------------------------
// Idle unload (iter-42 memory queue item 1, owner ruling 2026-11-13 20:25:
// "unload the session after idle"). The heavy ONNX sessions + embedding
// catalog used to be retained forever in MODELS/CATALOGS — ~230 MB of VmHWM
// with zero scan traffic after the first scan (review/MEMORY.md scan_match
// row). Every scan stamps LAST_SCAN_MS; a 60s janitor drops the statics once
// no scan has arrived for CV_SCAN_IDLE_SECS (default 900 = 15 min; 0
// disables). The next scan lazy-loads everything again — same bytes, ~1-2 s
// first hit. Divergence from Node (which caches for process life) is the
// owner directive, and TTL-untouchable within a battery pass.
// ---------------------------------------------------------------------------

static LAST_SCAN_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static JANITOR: OnceLock<()> = OnceLock::new();

/// Default idle TTL before the janitor unloads the sessions + catalogs
/// (15 min; the owner ruling lives in the block comment above).
const IDLE_TTL_DEFAULT_SECS: u64 = 900;

fn idle_ttl_ms() -> u64 {
    match std::env::var("CV_SCAN_IDLE_SECS") {
        Ok(v) if !v.is_empty() => v
            .parse::<u64>()
            .unwrap_or(IDLE_TTL_DEFAULT_SECS)
            .saturating_mul(1000),
        _ => IDLE_TTL_DEFAULT_SECS.saturating_mul(1000),
    }
}

/// Called on every real scan use: stamps the activity clock and arms the
/// process-lifetime janitor task (only when a tokio runtime exists — plain
/// bins/tests just never unload, matching the pre-iter-42 behaviour).
pub(super) fn touch_scan_use() {
    LAST_SCAN_MS.store(
        crate::util::now_ms_u64(),
        std::sync::atomic::Ordering::Relaxed,
    );
    JANITOR.get_or_init(|| {
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async {
                loop {
                    tokio::time::sleep(std::time::Duration::from_secs(60)).await;
                    janitor_sweep(crate::util::now_ms_u64(), idle_ttl_ms());
                }
            });
        }
    });
}

/// One janitor tick: drop the cached sessions + catalogs if the last scan is
/// older than the TTL. Pure over the statics + (now, ttl) for testability.
/// Returns true when anything was actually released. In-flight scans hold
/// their Arc clones, so clearing the statics can never pull a buffer out
/// from under a running sweep.
fn janitor_sweep(now: u64, ttl_ms: u64) -> bool {
    if ttl_ms == 0 {
        return false;
    }
    let last = LAST_SCAN_MS.load(std::sync::atomic::Ordering::Relaxed);
    if now.saturating_sub(last) < ttl_ms {
        return false;
    }
    let had_models = {
        let mut m = MODELS.guard();
        let had = m.is_some();
        *m = None;
        had
    };
    let had_catalogs = {
        let mut c = CATALOGS.guard();
        let had = c.is_some();
        *c = None;
        had
    };
    if had_models || had_catalogs {
        tracing::info!(
            "cvscan idle-unload: sessions+catalogs released after {}ms without scan traffic",
            now.saturating_sub(last)
        );
    }
    had_models || had_catalogs
}

fn catalog_key(game: &str, use_lang: Option<&str>) -> String {
    format!("{game}{}", suffix(use_lang))
}

fn load_catalog(game: &str, lang: Option<&str>) -> Result<Arc<Catalog>, String> {
    // load(): fall back to English when the language has no local catalog.
    let dir = model_dir().ok_or("no CV_MODEL_DIR")?;
    let use_lang: Option<String> = match lang {
        Some(l) if has_local(&dir, game, Some(l)) => Some(l.to_string()),
        _ => None,
    };
    let key = catalog_key(game, use_lang.as_deref());
    {
        let map = CATALOGS.guard();
        if let Some(c) = map.as_ref().and_then(|m| m.get(&key)) {
            return Ok(Arc::clone(c));
        }
    }
    let _models = load_models()?;
    let cat: Catalog = match use_lang.as_deref() {
        Some(l) if has_local(&dir, game, Some(l)) => load_local_catalog(&dir, game, l)?,
        _ => load_npz_catalog(&dir, game)?,
    };
    let arc = Arc::new(cat);
    {
        let mut map = CATALOGS.guard();
        let m = map.get_or_insert_with(HashMap::new);
        m.insert(key, Arc::clone(&arc));
    }
    Ok(arc)
}

/// The per-language `.bin` + `.json` local build (mmap-backed zero-copy f32,
/// iter-42; heap parse only if mmap fails).
fn load_local_catalog(dir: &Path, game: &str, lang: &str) -> Result<Catalog, String> {
    let meta_raw =
        std::fs::read_to_string(local_meta(dir, game, Some(lang))).map_err(|e| e.to_string())?;
    let meta: Value = serde_json::from_str(&meta_raw).map_err(|e| e.to_string())?;
    let dim = meta.get("dim").and_then(Value::as_u64).ok_or("meta.dim")? as usize;
    let ids: Vec<String> = meta
        .get("ids")
        .and_then(Value::as_array)
        .ok_or("meta.ids")?
        .iter()
        .map(|v| v.as_str().unwrap_or_default().to_string())
        .collect();
    let n = ids.len();
    let bin = local_bin(dir, game, Some(lang));
    let file = std::fs::File::open(&bin).map_err(|e| e.to_string())?;
    let len = file.metadata().map_err(|e| e.to_string())?.len() as usize;
    if len != n * dim * 4 {
        return Err(format!(
            "local {game} catalog is {len} bytes, expected {}",
            n * dim * 4
        ));
    }
    // mmap-backed zero-copy f32 (iter-42); heap parse only if mmap fails.
    let cat = CatBuf::from_bin_file(file, len)?;
    let ids = IdStore::from_vec(&ids);
    Ok(Catalog {
        lang: lang.to_string(),
        local: true,
        n,
        dim,
        cat,
        ids,
        set_of: Mutex::new(None),
    })
}

/// The shared English `.npz` build.
fn load_npz_catalog(dir: &Path, game: &str) -> Result<Catalog, String> {
    // Streaming member extraction (iter-42): only the two arrays this
    // branch reads are decoded, straight off disk — no whole-56-MB-file
    // buffer, no oracle_ids/source/spec parses, and the members are MOVED
    // out of the map (the old v.clone() of the 56 MB f32 table plus the
    // retained map was the measured VmHWM hotspot).
    let mut members = npz::load_npz_members(
        &catalog_path(dir, game).to_string_lossy(),
        &["embeddings", "card_ids"],
    )?;
    let emb = members.remove("embeddings").ok_or("npz: no embeddings")??;
    let f32s = match emb.data {
        NpyData::F32(v) => CatBuf::Owned(v),
        _ => return Err("npz embeddings not f4".into()),
    };
    if emb.shape.len() != 2 {
        return Err("npz embeddings shape".into());
    }
    let n = emb.shape[0];
    let dim = emb.shape[1];
    // Mirror the local branch's byte-length contract: a truncated member
    // would otherwise panic later while indexing `cat` (off = i*dim,
    // i < n) in search_top_k / score_cards.
    if f32s.len() != n.checked_mul(dim).ok_or("npz embeddings shape overflow")? {
        return Err(format!("npz embeddings len {} != {n}*{dim}", f32s.len()));
    }
    let ids_member = members.remove("card_ids").ok_or("npz: no card_ids")??;
    let ids = match ids_member.data {
        NpyData::Str(v) => IdStore::from_vec(&v),
        _ => return Err("npz card_ids not <U".into()),
    };
    drop(members);
    Ok(Catalog {
        lang: "English".into(),
        local: false,
        n,
        dim,
        cat: f32s,
        ids,
        set_of: Mutex::new(None),
    })
}

/// loadAll(game, lang): native catalog first, English appended when the
/// native one is a different language.
pub(super) fn load_all(game: &str, lang: Option<&str>) -> Result<Vec<Arc<Catalog>>, String> {
    let native = load_catalog(game, lang)?;
    if native.lang == "English" {
        return Ok(vec![native]);
    }
    match load_catalog(game, None) {
        Ok(en) => Ok(vec![native, en]),
        Err(_) => Ok(vec![native]),
    }
}

/// `rowSets()`: one pass over `card_cache` mapping catalog rows to lowercased
/// set ids; unknown rows → None ("not in your sets").
pub(super) fn row_sets(
    c: &Arc<Catalog>,
    game: &str,
    pool: &crate::db::DbPool,
) -> Result<Arc<Vec<Option<String>>>, String> {
    {
        let g = c.set_of.guard();
        if let Some(v) = g.as_ref() {
            return Ok(Arc::clone(v));
        }
    }
    let conn = pool.get().map_err(|e| e.to_string())?;
    let mut by_id: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = conn
            .prepare("SELECT id, set_id FROM card_cache")
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map([], |r| {
                let id: String = r.get(0)?;
                let set: Option<String> = r.get(1)?;
                Ok((id, set.unwrap_or_default().to_lowercase()))
            })
            .map_err(|e| e.to_string())?;
        for r in rows {
            let (id, set) = r.map_err(|e| e.to_string())?;
            by_id.insert(id, set);
        }
    }
    let set_of: Vec<Option<String>> = c
        .ids
        .iter()
        .map(|raw| {
            let id = raw.strip_suffix("_back").unwrap_or(raw);
            let key = if c.local {
                id.to_string()
            } else {
                format!("{game}-{id}")
            };
            by_id.get(&key).filter(|s| !s.is_empty()).cloned()
        })
        .collect();
    let arc = Arc::new(set_of);
    *c.set_of.guard() = Some(Arc::clone(&arc));
    Ok(arc)
}

/// cvScan.reload(game, lang) — drop the key the catalog would have been
/// cached under AND the bare game key (a build can create one from nothing).
pub fn reload(game: &str, lang: &str) {
    let Some(dir) = model_dir() else { return };
    let lang_opt = if lang.is_empty() { None } else { Some(lang) };
    let use_lang = if has_local(&dir, game, lang_opt) {
        lang_opt
    } else {
        None
    };
    let mut map = CATALOGS.guard();
    if let Some(m) = map.as_mut() {
        m.remove(&catalog_key(game, use_lang));
        m.remove(game);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn id_store_packed_roundtrip_matches_string_vec() {
        let src: Vec<String> = ["mtg-1234", "mtg-9_back", "", "ünïcödé-é"]
            .iter()
            .copied()
            .map(str::to_string)
            .collect();
        let store = IdStore::from_vec(&src);
        assert_eq!(store.len(), 4);
        for (i, want) in src.iter().enumerate() {
            assert_eq!(store.get(i), Some(want.as_str()), "row {i}");
        }
        assert_eq!(store.get(4), None);
        assert_eq!(store.get(9999), None);
        let collected: Vec<&str> = store.iter().collect();
        assert_eq!(collected, vec!["mtg-1234", "mtg-9_back", "", "ünïcödé-é"]);
        // The row_sets strip_suffix pattern must behave identically on the
        // packed store as it did on Vec<String>.
        assert_eq!(store.get(1).unwrap().strip_suffix("_back"), Some("mtg-9"));
        assert_eq!(store.get(0).unwrap().strip_suffix("_back"), None);
        // Empty store (n=0): offs = [0] only.
        let empty = IdStore::from_vec(&[]);
        assert_eq!(empty.len(), 0);
        assert_eq!(empty.get(0), None);
        assert_eq!(empty.iter().count(), 0);
    }

    #[test]
    fn cat_buf_mmap_equals_heap_parse() {
        let vals: Vec<f32> = vec![1.5, -2.25, 0.0, f32::MIN, 3.402_823_5e38, 0.1];
        let mut raw = Vec::new();
        for v in &vals {
            raw.extend_from_slice(&v.to_le_bytes());
        }
        let path = std::env::temp_dir().join(format!("scrybox-catbuf-{}.bin", std::process::id()));
        std::fs::write(&path, &raw).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let len = file.metadata().unwrap().len() as usize;
        assert_eq!(len, vals.len() * 4);
        let mapped = CatBuf::from_bin_file(file.try_clone().unwrap(), len).unwrap();
        assert_eq!(&mapped[..], &vals[..], "mmap read-back must equal LE parse");
        // Length not f32-aligned => mmap arm refuses, heap fallback still
        // parses the whole 4-byte groups exactly like the old read path.
        let mut odd = raw.clone();
        odd.extend_from_slice(&[1, 2, 3]);
        std::fs::write(&path, &odd).unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let fallback = CatBuf::from_bin_file(file, odd.len()).unwrap();
        assert_eq!(&fallback[..], &vals[..], "heap fallback chunks_exact(4)");
        // Zero-length file: mmap arm refuses, fallback parses zero groups.
        std::fs::write(&path, b"").unwrap();
        let file = std::fs::File::open(&path).unwrap();
        let zero = CatBuf::from_bin_file(file, 0).unwrap();
        assert_eq!(zero.len(), 0);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn janitor_sweep_releases_only_after_ttl() {
        // LAST_SCAN_MS / CATALOGS are process statics; only this test touches
        // them (no scan traffic in the unit suite), and MODELS stays empty —
        // the sweep must tolerate that too.
        let dummy = |n: u32| {
            Arc::new(Catalog {
                lang: "English".into(),
                local: false,
                n: n as usize,
                dim: 2,
                cat: CatBuf::Owned(vec![0.0; n as usize * 2]),
                ids: IdStore::from_vec(&(0..n).map(|i| format!("id-{i}")).collect::<Vec<String>>()),
                set_of: Mutex::new(None),
            })
        };
        {
            let mut m = CATALOGS.guard();
            *m = Some(HashMap::from([("mtg".to_string(), dummy(3))]));
        }
        // TTL not yet elapsed: keep everything.
        LAST_SCAN_MS.store(1_000_000, std::sync::atomic::Ordering::Relaxed);
        assert!(
            !janitor_sweep(1_000_000 + 5_000, 900_000),
            "inside TTL must not unload"
        );
        assert!(CATALOGS.guard().is_some());
        // TTL elapsed: release, and report that something was freed.
        assert!(
            janitor_sweep(1_000_000 + 900_001, 900_000),
            "past TTL must unload"
        );
        assert!(CATALOGS.guard().is_none());
        // Idempotent second sweep: nothing left, reports false, stays clear.
        assert!(!janitor_sweep(1_000_000 + 2_000_000, 900_000));
        // TTL 0 disables entirely even with a loaded catalog present.
        {
            let mut m = CATALOGS.guard();
            *m = Some(HashMap::from([("mtg".to_string(), dummy(1))]));
        }
        assert!(!janitor_sweep(u64::MAX, 0), "TTL=0 disables");
        assert!(CATALOGS.guard().is_some());
        // Clean up + touch_scan_use re-arms the clock (no tokio runtime in
        // tests => no janitor task armed, matching the pre-iter-42 bin).
        {
            let mut m = CATALOGS.guard();
            *m = None;
        }
        let before = crate::util::now_ms_u64();
        touch_scan_use();
        let after = crate::util::now_ms_u64();
        let stamped = LAST_SCAN_MS.load(std::sync::atomic::Ordering::Relaxed);
        assert!(
            stamped >= before && stamped <= after,
            "stamp is now_ms, not a unit slip"
        );
    }
}
