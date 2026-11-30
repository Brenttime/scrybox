//! Memory attribution for the local-scryfall index.
//!
//! Counting global allocator: reports live heap bytes and peak during the
//! load, then frees each `Index` field one at a time (`mem::take`) and
//! writes the live-byte delta — an exact per-field attribution.
//!
//!   `SCRYFALL_DATA_DIR`=... cargo run --release --example memreport
use local_scryfall::boot::{self, BootOpts};
use std::alloc::{GlobalAlloc, Layout, System};
use std::cmp::Reverse;
use std::ffi::{c_char, c_int, c_void};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::Relaxed;

/// One mebibyte, for the MB columns.
const MIB: f64 = 1_048_576.0;
/// Docs touched by the JSON-store micro-benchmarks.
const BENCH_DOCS: usize = 20_000;
/// Coprime step that spreads benchmark probes across the store.
const BENCH_STRIDE: usize = 7_919;

struct Counting;
static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

// SAFETY: every method forwards to `System` with the caller's arguments
// unchanged; the atomics only add bookkeeping and never touch the memory.
unsafe impl GlobalAlloc for Counting {
    // SAFETY: caller upholds GlobalAlloc::alloc's contract, forwarded to System.
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        let ptr = System.alloc(layout);
        if !ptr.is_null() {
            let now_live = LIVE.fetch_add(layout.size(), Relaxed) + layout.size();
            PEAK.fetch_max(now_live, Relaxed);
        }
        ptr
    }
    // SAFETY: ptr/layout came from this allocator (hence System), per the GlobalAlloc contract.
    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        System.dealloc(ptr, layout);
        LIVE.fetch_sub(layout.size(), Relaxed);
    }
    // SAFETY: ptr/layout came from this allocator (hence System); new_size is a
    // valid size per the GlobalAlloc contract.
    unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, new_size: usize) -> *mut u8 {
        let moved = System.realloc(ptr, layout, new_size);
        if !moved.is_null() {
            if new_size >= layout.size() {
                let grew = new_size - layout.size();
                let now_live = LIVE.fetch_add(grew, Relaxed) + grew;
                PEAK.fetch_max(now_live, Relaxed);
            } else {
                LIVE.fetch_sub(layout.size() - new_size, Relaxed);
            }
        }
        moved
    }
}
#[global_allocator]
static ALLOCATOR: Counting = Counting;

extern "C" {
    fn malloc_trim(pad: usize) -> i32;
}

/// One newline-terminated line to stdout. These probes report *through*
/// writing, so the macros SB012 bans (`println!` etc.) are replaced by one
/// `writeln!` site; the newline that `println!` used to add is explicit here.
/// A failed write (e.g. broken pipe when piping to `head`) is surfaced by
/// `main` as a non-zero exit.
fn report_line(args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
    use std::io::Write;
    writeln!(std::io::stdout(), "{args}")
}

/// Preformatted fatal diagnostic to stderr, then exit non-zero.
fn report_error_and_exit(args: std::fmt::Arguments<'_>) -> ! {
    use std::io::Write;
    // The diagnostic may legitimately be lost (closed stderr, broken pipe);
    // there is no channel left to report that through, so the non-zero exit
    // code is the only remaining signal and is emitted regardless.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "deliberately discarding the stderr write result: no channel left to report a lost diagnostic"
    )]
    #[expect(
        let_underscore_drop,
        reason = "same: the discarded IoResult has a destructor but is intentionally unobserved"
    )]
    let _ = writeln!(std::io::stderr(), "error: {args}");
    std::process::exit(1);
}

fn mb(bytes: usize) -> f64 {
    // Exact for sizes below 2^53 bytes (~9 PB), far beyond any heap this
    // probe measures; the old u32 clamp silently capped values at 4 GiB.
    #[expect(clippy::cast_precision_loss, reason = "exact below 2^53 bytes")]
    let bytes_f64 = bytes as f64;
    bytes_f64 / MIB
}

fn us_per_doc(elapsed: std::time::Duration) -> f64 {
    // BENCH_DOCS is a small constant; the cast is exact.
    #[expect(clippy::cast_precision_loss, reason = "BENCH_DOCS is a small constant")]
    let docs = BENCH_DOCS as f64;
    elapsed.as_secs_f64() * 1e6 / docs
}

fn rss() -> String {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("VmRSS") || line.starts_with("VmHWM"))
        .map(|line| {
            line.split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Free each listed `Index` field via `mem::take` and measure the LIVE delta.
macro_rules! take_fields {
    ($ix:expr; $($field:ident),*) => {{
        let ix = $ix;
        let mut rows: Vec<(&str, usize)> = Vec::new();
        $({
            let before = LIVE.load(Relaxed);
            let taken = std::mem::take(&mut ix.$field);
            drop(taken);
            rows.push((stringify!($field), before - LIVE.load(Relaxed)));
        })*
        rows
    }};
}

/// Bytes of arena strings referenced through a numeric card field.
macro_rules! count_card_field_strings {
    ($ix:expr, $seen:expr, $rep:expr; $($field:ident),*) => {{
        let ix = $ix;
        let seen = $seen;
        let rep = $rep;
        $({
            let mut bytes = 0usize;
            for card in &ix.cards {
                let offset = card.$field as usize;
                if offset < ix.strings.len() && seen.insert(offset) {
                    bytes += ix.strings[offset].len();
                }
            }
            rep.push((stringify!($field), bytes));
        })*
    }};
}

/// Bytes of arena strings referenced through a numeric index-level field.
macro_rules! count_vec_field_strings {
    ($ix:expr, $seen:expr, $rep:expr; $($field:ident),*) => {{
        let ix = $ix;
        let seen = $seen;
        let rep = $rep;
        $({
            let mut bytes = 0usize;
            for &stored in &ix.$field {
                let offset = stored as usize;
                if offset < ix.strings.len() && seen.insert(offset) {
                    bytes += ix.strings[offset].len();
                }
            }
            rep.push((stringify!($field), bytes));
        })*
    }};
}

fn report_load(base_live: usize) -> std::io::Result<()> {
    let live = LIVE.load(Relaxed) - base_live;
    report_line(format_args!(
        "LOAD live={:.1}MB peak={:.1}MB {}",
        mb(live),
        mb(PEAK.load(Relaxed)),
        rss()
    ))
}

fn report_after_trim() -> std::io::Result<()> {
    // SAFETY: glibc malloc_trim has no preconditions.
    unsafe { malloc_trim(0) };
    report_line(format_args!("TRIM {}", rss()))
}

/// NUL-terminated "w" mode string for `fdopen`.
static MODE_WRITE: &std::ffi::CStr = c"w";

/// Optional deep dive: `MI=1` dumps glibc malloc stats to stderr via `malloc_info`.
fn report_malloc_info_if_requested() {
    if std::env::var("MI").is_err() {
        return;
    }
    dump_malloc_info();
}

fn dump_malloc_info() {
    extern "C" {
        fn malloc_info(options: c_int, stream: *mut c_void) -> c_int;
        fn fdopen(fd: c_int, mode: *const c_char) -> *mut c_void;
        fn fflush(stream: *mut c_void) -> c_int;
    }
    // SAFETY: fd 2 (stderr) is open and the mode is a NUL-terminated literal;
    // the FILE* is only handed to the two calls below.
    let stream = unsafe { fdopen(2, MODE_WRITE.as_ptr().cast::<c_char>()) };
    // SAFETY: glibc malloc_info accepts options=0 and a valid FILE* from fdopen.
    unsafe { malloc_info(0, stream) };
    // SAFETY: same valid FILE* from fdopen; we intentionally do not fclose it,
    // the process is about to exit.
    unsafe { fflush(stream) };
}

// The two counting macros expand to ~30 per-field scan loops; the reported
// complexity is macro fan-out, not hand-written branching.
#[expect(clippy::cognitive_complexity, reason = "per-field scan macros fan out")]
fn report_string_arena(ix: &local_scryfall::index::Index) -> std::io::Result<()> {
    let mut seen = std::collections::HashSet::new();
    let mut rep: Vec<(&str, usize)> = Vec::new();
    count_card_field_strings!(
        ix,
        &mut seen,
        &mut rep;
        id,
        oracle_id,
        name,
        set,
        set_name,
        set_type,
        collector_number,
        cn_key,
        type_line,
        mana_cost,
        oracle_text,
        artist,
        keywords,
        layout,
        image_small,
        lang,
        flavor,
        watermark,
        illustration,
        ptypes
    );
    count_vec_field_strings!(
        ix,
        &mut seen,
        &mut rep;
        name_lc,
        name_text,
        type_lc,
        oracle_lc,
        otext_lc,
        cost_all,
        artist_lc,
        set_name_lc,
        mana_norm
    );
    let total: usize = ix.strings.iter().map(str::len).sum();
    let claimed: usize = rep.iter().map(|row| row.1).sum();
    rep.push(("(unclaimed)", total - claimed));
    rep.sort_by_key(|row| Reverse(row.1));
    report_line(format_args!(
        "STRINGS total {:.1} MB in {} strings",
        mb(total),
        ix.strings.len()
    ))?;
    for (name, bytes) in rep {
        if bytes > 512 * 1024 {
            report_line(format_args!("   str {:>7.1} MB  {}", mb(bytes), name))?;
        }
    }
    Ok(())
}

fn run_json_benchmarks(ix: &local_scryfall::index::Index) -> std::io::Result<()> {
    let doc_count = ix.jsons.len();
    let started = std::time::Instant::now();
    let mut total_bytes = 0usize;
    for probe in 0..BENCH_DOCS {
        total_bytes += ix.jsons.get((probe * BENCH_STRIDE) % doc_count).len();
    }
    report_line(format_args!(
        "BENCH get(): {:.2} us/doc ({} bytes)",
        us_per_doc(started.elapsed()),
        total_bytes
    ))?;
    let started = std::time::Instant::now();
    let mut reader = ix.jsons.reader();
    let mut buffer = String::new();
    for probe in 0..BENCH_DOCS {
        buffer.clear();
        reader.append_to((probe * BENCH_STRIDE) % doc_count, &mut buffer);
    }
    report_line(format_args!(
        "BENCH reader reuse: {:.2} us/doc",
        us_per_doc(started.elapsed())
    ))
}

fn report_field_footprint(
    mut ix: local_scryfall::index::Index,
    base_live: usize,
) -> std::io::Result<()> {
    let mut rows = take_fields!(
        &mut ix;
        jsons, strings, id_map, cards, name_lc, name_text, type_lc, oracle_lc, otext_lc, cost_all,
        artist_lc, set_name_lc, mana_norm, pip, name_tokens, type_tokens, text_tokens,
        otext_tokens, keyword_tokens, keyword_phrase, kw_enum, prefix, color_bits, color_incl,
        ci_bits, subsets, exacts, ci_subsets, ci_exacts, rarity_idx, set_idx, layout_idx,
        name_tok_list, name_tok_buckets, type_tok_list, type_tok_buckets, oracle_stats,
        oracle_prints, in_sets, in_set_types, in_games, in_langs, oracle_lang_idx, in_rarities,
        settype_idx, border_idx, frame_idx, games_idx, stamp_idx, ffx_idx, ptype_idx, lang_idx,
        block_idx, block_setname, group_idx, land_cycles, card_oracle, oracle_id_off, oracle_vis,
        oracle_ci, oracle_id_vis, id_vis_bits, oracle_intern, side, otags, otag_slug, otag_alias,
        sets, set_detail_json, universe
    );
    let rest = LIVE.load(Relaxed) - base_live;
    drop(ix);
    rows.push(("(other fields)", rest - (LIVE.load(Relaxed) - base_live)));
    rows.sort_by_key(|row| Reverse(row.1));
    for (name, bytes) in rows {
        if bytes > 256 * 1024 {
            report_line(format_args!("{:>8.1} MB  {}", mb(bytes), name))?;
        }
    }
    Ok(())
}

fn main() -> std::io::Result<()> {
    let base_live = LIVE.load(Relaxed);
    let Some(ix) = boot::load_index(&BootOpts::from_env()) else {
        report_error_and_exit(format_args!("card data not found — set SCRYFALL_DATA_DIR"));
    };
    report_load(base_live)?;
    report_after_trim()?;
    report_malloc_info_if_requested();
    report_string_arena(&ix)?;
    run_json_benchmarks(&ix)?;
    report_field_footprint(ix, base_live)
}
