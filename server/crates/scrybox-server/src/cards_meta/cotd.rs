// ---------------------------------------------------------------------------
// GET /api/stats/commander-of-the-day
// ---------------------------------------------------------------------------

use std::collections::{HashMap, VecDeque};
use std::sync::{Mutex, OnceLock};

use axum::{
    extract::{Request, State},
    http::{Method, StatusCode},
    response::Response,
};
use serde_json::{Map, Value};

use crate::lists_reads::{qs_get, QsVal};
use crate::mfx_payload::js_truthy;
use crate::poison::LockExt;
use crate::util::now_ms;
use crate::AppState;

use super::{
    err_json, fetch_window, gate_core, js_number_truthy, js_str, local_base, obj, replay_get,
    res_json, WindowRequest,
};

const COTD_QUERY: &str = "is:commander legal:commander game:paper -is:digital";
/// Node's cotd cache cap (Map > 7 → delete oldest).
const COTD_CACHE_MAX: usize = 7;

/// Day-keyed answer cache plus its FIFO key list.
type CotdCache = Mutex<(HashMap<String, Value>, VecDeque<String>)>;

fn cotd_cache() -> &'static CotdCache {
    static C: OnceLock<CotdCache> = OnceLock::new();
    C.get_or_init(|| Mutex::new((HashMap::new(), VecDeque::new())))
}

/// dayHash (stats.js:766) — FNV-1a over UTF-16 code units, >>> 0.
pub fn day_hash(s: &str) -> u32 {
    let mut h: u32 = 2_166_136_261;
    for u in s.encode_utf16() {
        h ^= u32::from(u);
        h = h.wrapping_mul(16_777_619);
    }
    h
}

/// Howard Hinnant civil-calendar helpers (proleptic Gregorian).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// Ordinal epoch-day of the nth `weekday` (0=Sun) of month/year.
/// 1970-01-01 (epoch day 0) was a Thursday ⇒ dow = (z + 4) mod 7.
fn nth_weekday(year: i64, month: i64, weekday: i64, n: i64) -> i64 {
    let first = days_from_civil(year, month, 1);
    let w1 = (first + 4).rem_euclid(7);
    first + ((weekday - w1 + 7) % 7) + (n - 1) * 7
}

/// `Intl.DateTimeFormat('en-CA', {timeZone:'America/New_York', 2-digit})`.
/// US Eastern DST since 2007: 2nd Sunday of March 02:00 local (07:00Z)
/// → 1st Sunday of November 02:00 local (06:00Z).
pub fn eastern_day(now_ms: i64) -> String {
    let y = civil_from_days(now_ms.div_euclid(86_400_000)).0;
    let dst_start = nth_weekday(y, 3, 0, 2) * 86_400_000 + 7 * 3_600_000;
    let dst_end = nth_weekday(y, 11, 0, 1) * 86_400_000 + 6 * 3_600_000;
    let offset_ms = if now_ms >= dst_start && now_ms < dst_end {
        -4 * 3_600_000
    } else {
        -5 * 3_600_000
    };
    let (yy, mo, d) = civil_from_days((now_ms + offset_ms).div_euclid(86_400_000));
    format!("{yy:04}-{mo:02}-{d:02}")
}

/// edhrecSlug (stats.js:771): first face, lowercase, NFD, strip
/// \p{Diacritic}, drop ['’,.], collapse non-alphanumerics to '-', trim '-'.
/// JS order is `toLowerCase()` *before* `normalize('NFD')` (`edhrecSynergy.js:10-12`
/// semantics via stats.js `edhrecSlug`) — mirrored here: `to_lowercase` first,
/// then the generated NFD table (keyed by lowercase codepoint), then the
/// generated \p{Diacritic} strip.
pub fn edhrec_slug(n: &str) -> String {
    let first = n.split(" // ").next().unwrap_or("");
    let decomposed: String = first
        .chars()
        .flat_map(char::to_lowercase)
        .flat_map(nfd_decompose)
        .filter(|c| !is_diacritic(*c))
        .collect();
    let lowered = decomposed;
    let mut out = String::new();
    let mut pending_dash = false;
    for c in lowered.chars() {
        if c.is_ascii_alphanumeric() {
            if pending_dash && !out.is_empty() {
                out.push('-');
            }
            pending_dash = false;
            out.push(c);
        } else if c != '\'' && c != '’' {
            // Node drops ONLY ['’] outright (edhrecSynergy.js:12), then every
            // other non-[a-z0-9\s] run — commas and dots included — becomes a
            // single separator ('C.A.M.P.' → 'c-a-m-p').
            pending_dash = !out.is_empty();
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    out
}

/// Canonical NFD for the slug twin, GENERATED from the Node runtime that
/// answers :3312 (Unicode 17.0): every codepoint whose
/// String(c).toLowerCase().normalize('NFD') keeps an ASCII [a-z0-9] base
/// after the \p{Diacritic} strip — the only codepoints that can change a
/// slug; anything else passes through unchanged and hits the [^a-z0-9]
/// collapse, exactly like Node leaving an un-decomposing character
/// ('Æ' → 'thersprens', 'Tıbir Tamı' → 't-bir-tam' — ı/Đđ/Ħħ/Łł/Ŋŋ/Ŧŧ have
/// NO canonical decomposition and are not \p{Diacritic}, so they become
/// separators; the old hand table's fake stroke decompositions mapped them
/// to base letters and built the wrong EDHREC URLs). Keys are LOWERCASE
/// codepoints: `edhrec_slug` lowercases first, JS-style, and the only
/// multi-char lowercase with a decomposition (U+0130 → i + U+0307) is
/// reproduced identically by `char::to_lowercase` before the lookup.
/// Regenerate with the node snippet in PROGRESS-B (iter-11) if the pin set
/// changes; do not hand-edit.
const NFD_DECOMPOSITIONS: &[(u32, &[u32])] = &[
    (0xe0, &[0x61, 0x300]),
    (0xe1, &[0x61, 0x301]),
    (0xe2, &[0x61, 0x302]),
    (0xe3, &[0x61, 0x303]),
    (0xe4, &[0x61, 0x308]),
    (0xe5, &[0x61, 0x30a]),
    (0xe7, &[0x63, 0x327]),
    (0xe8, &[0x65, 0x300]),
    (0xe9, &[0x65, 0x301]),
    (0xea, &[0x65, 0x302]),
    (0xeb, &[0x65, 0x308]),
    (0xec, &[0x69, 0x300]),
    (0xed, &[0x69, 0x301]),
    (0xee, &[0x69, 0x302]),
    (0xef, &[0x69, 0x308]),
    (0xf1, &[0x6e, 0x303]),
    (0xf2, &[0x6f, 0x300]),
    (0xf3, &[0x6f, 0x301]),
    (0xf4, &[0x6f, 0x302]),
    (0xf5, &[0x6f, 0x303]),
    (0xf6, &[0x6f, 0x308]),
    (0xf9, &[0x75, 0x300]),
    (0xfa, &[0x75, 0x301]),
    (0xfb, &[0x75, 0x302]),
    (0xfc, &[0x75, 0x308]),
    (0xfd, &[0x79, 0x301]),
    (0xff, &[0x79, 0x308]),
    (0x101, &[0x61, 0x304]),
    (0x103, &[0x61, 0x306]),
    (0x105, &[0x61, 0x328]),
    (0x107, &[0x63, 0x301]),
    (0x109, &[0x63, 0x302]),
    (0x10b, &[0x63, 0x307]),
    (0x10d, &[0x63, 0x30c]),
    (0x10f, &[0x64, 0x30c]),
    (0x113, &[0x65, 0x304]),
    (0x115, &[0x65, 0x306]),
    (0x117, &[0x65, 0x307]),
    (0x119, &[0x65, 0x328]),
    (0x11b, &[0x65, 0x30c]),
    (0x11d, &[0x67, 0x302]),
    (0x11f, &[0x67, 0x306]),
    (0x121, &[0x67, 0x307]),
    (0x123, &[0x67, 0x327]),
    (0x125, &[0x68, 0x302]),
    (0x129, &[0x69, 0x303]),
    (0x12b, &[0x69, 0x304]),
    (0x12d, &[0x69, 0x306]),
    (0x12f, &[0x69, 0x328]),
    (0x135, &[0x6a, 0x302]),
    (0x137, &[0x6b, 0x327]),
    (0x13a, &[0x6c, 0x301]),
    (0x13c, &[0x6c, 0x327]),
    (0x13e, &[0x6c, 0x30c]),
    (0x144, &[0x6e, 0x301]),
    (0x146, &[0x6e, 0x327]),
    (0x148, &[0x6e, 0x30c]),
    (0x14d, &[0x6f, 0x304]),
    (0x14f, &[0x6f, 0x306]),
    (0x151, &[0x6f, 0x30b]),
    (0x155, &[0x72, 0x301]),
    (0x157, &[0x72, 0x327]),
    (0x159, &[0x72, 0x30c]),
    (0x15b, &[0x73, 0x301]),
    (0x15d, &[0x73, 0x302]),
    (0x15f, &[0x73, 0x327]),
    (0x161, &[0x73, 0x30c]),
    (0x163, &[0x74, 0x327]),
    (0x165, &[0x74, 0x30c]),
    (0x169, &[0x75, 0x303]),
    (0x16b, &[0x75, 0x304]),
    (0x16d, &[0x75, 0x306]),
    (0x16f, &[0x75, 0x30a]),
    (0x171, &[0x75, 0x30b]),
    (0x173, &[0x75, 0x328]),
    (0x175, &[0x77, 0x302]),
    (0x177, &[0x79, 0x302]),
    (0x17a, &[0x7a, 0x301]),
    (0x17c, &[0x7a, 0x307]),
    (0x17e, &[0x7a, 0x30c]),
    (0x1a1, &[0x6f, 0x31b]),
    (0x1b0, &[0x75, 0x31b]),
    (0x1ce, &[0x61, 0x30c]),
    (0x1d0, &[0x69, 0x30c]),
    (0x1d2, &[0x6f, 0x30c]),
    (0x1d4, &[0x75, 0x30c]),
    (0x1d6, &[0x75, 0x308, 0x304]),
    (0x1d8, &[0x75, 0x308, 0x301]),
    (0x1da, &[0x75, 0x308, 0x30c]),
    (0x1dc, &[0x75, 0x308, 0x300]),
    (0x1df, &[0x61, 0x308, 0x304]),
    (0x1e1, &[0x61, 0x307, 0x304]),
    (0x1e7, &[0x67, 0x30c]),
    (0x1e9, &[0x6b, 0x30c]),
    (0x1eb, &[0x6f, 0x328]),
    (0x1ed, &[0x6f, 0x328, 0x304]),
    (0x1f0, &[0x6a, 0x30c]),
    (0x1f5, &[0x67, 0x301]),
    (0x1f9, &[0x6e, 0x300]),
    (0x1fb, &[0x61, 0x30a, 0x301]),
    (0x201, &[0x61, 0x30f]),
    (0x203, &[0x61, 0x311]),
    (0x205, &[0x65, 0x30f]),
    (0x207, &[0x65, 0x311]),
    (0x209, &[0x69, 0x30f]),
    (0x20b, &[0x69, 0x311]),
    (0x20d, &[0x6f, 0x30f]),
    (0x20f, &[0x6f, 0x311]),
    (0x211, &[0x72, 0x30f]),
    (0x213, &[0x72, 0x311]),
    (0x215, &[0x75, 0x30f]),
    (0x217, &[0x75, 0x311]),
    (0x219, &[0x73, 0x326]),
    (0x21b, &[0x74, 0x326]),
    (0x21f, &[0x68, 0x30c]),
    (0x227, &[0x61, 0x307]),
    (0x229, &[0x65, 0x327]),
    (0x22b, &[0x6f, 0x308, 0x304]),
    (0x22d, &[0x6f, 0x303, 0x304]),
    (0x22f, &[0x6f, 0x307]),
    (0x231, &[0x6f, 0x307, 0x304]),
    (0x233, &[0x79, 0x304]),
    (0x1e01, &[0x61, 0x325]),
    (0x1e03, &[0x62, 0x307]),
    (0x1e05, &[0x62, 0x323]),
    (0x1e07, &[0x62, 0x331]),
    (0x1e09, &[0x63, 0x327, 0x301]),
    (0x1e0b, &[0x64, 0x307]),
    (0x1e0d, &[0x64, 0x323]),
    (0x1e0f, &[0x64, 0x331]),
    (0x1e11, &[0x64, 0x327]),
    (0x1e13, &[0x64, 0x32d]),
    (0x1e15, &[0x65, 0x304, 0x300]),
    (0x1e17, &[0x65, 0x304, 0x301]),
    (0x1e19, &[0x65, 0x32d]),
    (0x1e1b, &[0x65, 0x330]),
    (0x1e1d, &[0x65, 0x327, 0x306]),
    (0x1e1f, &[0x66, 0x307]),
    (0x1e21, &[0x67, 0x304]),
    (0x1e23, &[0x68, 0x307]),
    (0x1e25, &[0x68, 0x323]),
    (0x1e27, &[0x68, 0x308]),
    (0x1e29, &[0x68, 0x327]),
    (0x1e2b, &[0x68, 0x32e]),
    (0x1e2d, &[0x69, 0x330]),
    (0x1e2f, &[0x69, 0x308, 0x301]),
    (0x1e31, &[0x6b, 0x301]),
    (0x1e33, &[0x6b, 0x323]),
    (0x1e35, &[0x6b, 0x331]),
    (0x1e37, &[0x6c, 0x323]),
    (0x1e39, &[0x6c, 0x323, 0x304]),
    (0x1e3b, &[0x6c, 0x331]),
    (0x1e3d, &[0x6c, 0x32d]),
    (0x1e3f, &[0x6d, 0x301]),
    (0x1e41, &[0x6d, 0x307]),
    (0x1e43, &[0x6d, 0x323]),
    (0x1e45, &[0x6e, 0x307]),
    (0x1e47, &[0x6e, 0x323]),
    (0x1e49, &[0x6e, 0x331]),
    (0x1e4b, &[0x6e, 0x32d]),
    (0x1e4d, &[0x6f, 0x303, 0x301]),
    (0x1e4f, &[0x6f, 0x303, 0x308]),
    (0x1e51, &[0x6f, 0x304, 0x300]),
    (0x1e53, &[0x6f, 0x304, 0x301]),
    (0x1e55, &[0x70, 0x301]),
    (0x1e57, &[0x70, 0x307]),
    (0x1e59, &[0x72, 0x307]),
    (0x1e5b, &[0x72, 0x323]),
    (0x1e5d, &[0x72, 0x323, 0x304]),
    (0x1e5f, &[0x72, 0x331]),
    (0x1e61, &[0x73, 0x307]),
    (0x1e63, &[0x73, 0x323]),
    (0x1e65, &[0x73, 0x301, 0x307]),
    (0x1e67, &[0x73, 0x30c, 0x307]),
    (0x1e69, &[0x73, 0x323, 0x307]),
    (0x1e6b, &[0x74, 0x307]),
    (0x1e6d, &[0x74, 0x323]),
    (0x1e6f, &[0x74, 0x331]),
    (0x1e71, &[0x74, 0x32d]),
    (0x1e73, &[0x75, 0x324]),
    (0x1e75, &[0x75, 0x330]),
    (0x1e77, &[0x75, 0x32d]),
    (0x1e79, &[0x75, 0x303, 0x301]),
    (0x1e7b, &[0x75, 0x304, 0x308]),
    (0x1e7d, &[0x76, 0x303]),
    (0x1e7f, &[0x76, 0x323]),
    (0x1e81, &[0x77, 0x300]),
    (0x1e83, &[0x77, 0x301]),
    (0x1e85, &[0x77, 0x308]),
    (0x1e87, &[0x77, 0x307]),
    (0x1e89, &[0x77, 0x323]),
    (0x1e8b, &[0x78, 0x307]),
    (0x1e8d, &[0x78, 0x308]),
    (0x1e8f, &[0x79, 0x307]),
    (0x1e91, &[0x7a, 0x302]),
    (0x1e93, &[0x7a, 0x323]),
    (0x1e95, &[0x7a, 0x331]),
    (0x1e96, &[0x68, 0x331]),
    (0x1e97, &[0x74, 0x308]),
    (0x1e98, &[0x77, 0x30a]),
    (0x1e99, &[0x79, 0x30a]),
    (0x1ea1, &[0x61, 0x323]),
    (0x1ea3, &[0x61, 0x309]),
    (0x1ea5, &[0x61, 0x302, 0x301]),
    (0x1ea7, &[0x61, 0x302, 0x300]),
    (0x1ea9, &[0x61, 0x302, 0x309]),
    (0x1eab, &[0x61, 0x302, 0x303]),
    (0x1ead, &[0x61, 0x323, 0x302]),
    (0x1eaf, &[0x61, 0x306, 0x301]),
    (0x1eb1, &[0x61, 0x306, 0x300]),
    (0x1eb3, &[0x61, 0x306, 0x309]),
    (0x1eb5, &[0x61, 0x306, 0x303]),
    (0x1eb7, &[0x61, 0x323, 0x306]),
    (0x1eb9, &[0x65, 0x323]),
    (0x1ebb, &[0x65, 0x309]),
    (0x1ebd, &[0x65, 0x303]),
    (0x1ebf, &[0x65, 0x302, 0x301]),
    (0x1ec1, &[0x65, 0x302, 0x300]),
    (0x1ec3, &[0x65, 0x302, 0x309]),
    (0x1ec5, &[0x65, 0x302, 0x303]),
    (0x1ec7, &[0x65, 0x323, 0x302]),
    (0x1ec9, &[0x69, 0x309]),
    (0x1ecb, &[0x69, 0x323]),
    (0x1ecd, &[0x6f, 0x323]),
    (0x1ecf, &[0x6f, 0x309]),
    (0x1ed1, &[0x6f, 0x302, 0x301]),
    (0x1ed3, &[0x6f, 0x302, 0x300]),
    (0x1ed5, &[0x6f, 0x302, 0x309]),
    (0x1ed7, &[0x6f, 0x302, 0x303]),
    (0x1ed9, &[0x6f, 0x323, 0x302]),
    (0x1edb, &[0x6f, 0x31b, 0x301]),
    (0x1edd, &[0x6f, 0x31b, 0x300]),
    (0x1edf, &[0x6f, 0x31b, 0x309]),
    (0x1ee1, &[0x6f, 0x31b, 0x303]),
    (0x1ee3, &[0x6f, 0x31b, 0x323]),
    (0x1ee5, &[0x75, 0x323]),
    (0x1ee7, &[0x75, 0x309]),
    (0x1ee9, &[0x75, 0x31b, 0x301]),
    (0x1eeb, &[0x75, 0x31b, 0x300]),
    (0x1eed, &[0x75, 0x31b, 0x309]),
    (0x1eef, &[0x75, 0x31b, 0x303]),
    (0x1ef1, &[0x75, 0x31b, 0x323]),
    (0x1ef3, &[0x79, 0x300]),
    (0x1ef5, &[0x79, 0x323]),
    (0x1ef7, &[0x79, 0x309]),
    (0x1ef9, &[0x79, 0x303]),
];

/// One canonical NFD expansion for `c` (identity when the table has no entry).
fn nfd_decompose(c: char) -> Vec<char> {
    match NFD_DECOMPOSITIONS.binary_search_by(|(k, _)| k.cmp(&u32::from(c))) {
        Ok(i) => NFD_DECOMPOSITIONS[i]
            .1
            .iter()
            .map(|&x| char::from_u32(x).unwrap_or(x as u8 as char))
            .collect(),
        Err(_) => vec![c],
    }
}

/// \p{Diacritic} (Unicode 17.0, as implemented by the Node runtime —
/// includes the spacing-marks oddities like U+00B7/U+005E that JS strips to
/// NOTHING, not a separator, and excludes in-range non-Diacritics such as
/// U+034F/U+0363–036F that survive to become separators). Sorted ranges,
/// generated from the same Node run as the NFD table.
const DIACRITIC_RANGES: &[(u32, u32)] = &[
    (0x5e, 0x5e),
    (0x60, 0x60),
    (0xa8, 0xa8),
    (0xaf, 0xaf),
    (0xb4, 0xb4),
    (0xb7, 0xb8),
    (0x2b0, 0x34e),
    (0x350, 0x357),
    (0x35d, 0x362),
    (0x374, 0x375),
    (0x37a, 0x37a),
    (0x384, 0x385),
    (0x483, 0x487),
    (0x559, 0x559),
    (0x591, 0x5bd),
    (0x5bf, 0x5bf),
    (0x5c1, 0x5c2),
    (0x5c4, 0x5c5),
    (0x5c7, 0x5c7),
    (0x64b, 0x652),
    (0x657, 0x658),
    (0x6df, 0x6e0),
    (0x6e5, 0x6e6),
    (0x6ea, 0x6ec),
    (0x730, 0x74a),
    (0x7a6, 0x7b0),
    (0x7eb, 0x7f5),
    (0x818, 0x819),
    (0x898, 0x89f),
    (0x8c9, 0x8d2),
    (0x8e3, 0x8fe),
    (0x93c, 0x93c),
    (0x94d, 0x94d),
    (0x951, 0x954),
    (0x971, 0x971),
    (0x9bc, 0x9bc),
    (0x9cd, 0x9cd),
    (0xa3c, 0xa3c),
    (0xa4d, 0xa4d),
    (0xabc, 0xabc),
    (0xacd, 0xacd),
    (0xafd, 0xaff),
    (0xb3c, 0xb3c),
    (0xb4d, 0xb4d),
    (0xb55, 0xb55),
    (0xbcd, 0xbcd),
    (0xc3c, 0xc3c),
    (0xc4d, 0xc4d),
    (0xcbc, 0xcbc),
    (0xccd, 0xccd),
    (0xd3b, 0xd3c),
    (0xd4d, 0xd4d),
    (0xdca, 0xdca),
    (0xe3a, 0xe3a),
    (0xe47, 0xe4c),
    (0xe4e, 0xe4e),
    (0xeba, 0xeba),
    (0xec8, 0xecc),
    (0xf18, 0xf19),
    (0xf35, 0xf35),
    (0xf37, 0xf37),
    (0xf39, 0xf39),
    (0xf3e, 0xf3f),
    (0xf82, 0xf84),
    (0xf86, 0xf87),
    (0xfc6, 0xfc6),
    (0x1037, 0x1037),
    (0x1039, 0x103a),
    (0x1063, 0x1064),
    (0x1069, 0x106d),
    (0x1087, 0x108d),
    (0x108f, 0x108f),
    (0x109a, 0x109b),
    (0x135d, 0x135f),
    (0x1714, 0x1715),
    (0x1734, 0x1734),
    (0x17c9, 0x17d3),
    (0x17dd, 0x17dd),
    (0x1939, 0x193b),
    (0x1a60, 0x1a60),
    (0x1a75, 0x1a7c),
    (0x1a7f, 0x1a7f),
    (0x1ab0, 0x1abe),
    (0x1ac1, 0x1acb),
    (0x1acf, 0x1add),
    (0x1ae0, 0x1aeb),
    (0x1b34, 0x1b34),
    (0x1b44, 0x1b44),
    (0x1b6b, 0x1b73),
    (0x1baa, 0x1bab),
    (0x1be6, 0x1be6),
    (0x1bf2, 0x1bf3),
    (0x1c36, 0x1c37),
    (0x1c78, 0x1c7d),
    (0x1cd0, 0x1ce8),
    (0x1ced, 0x1ced),
    (0x1cf4, 0x1cf4),
    (0x1cf7, 0x1cf9),
    (0x1d2c, 0x1d6a),
    (0x1d9b, 0x1dbe),
    (0x1dc4, 0x1dcf),
    (0x1df5, 0x1dff),
    (0x1fbd, 0x1fbd),
    (0x1fbf, 0x1fc1),
    (0x1fcd, 0x1fcf),
    (0x1fdd, 0x1fdf),
    (0x1fed, 0x1fef),
    (0x1ffd, 0x1ffe),
    (0x2cef, 0x2cf1),
    (0x2e2f, 0x2e2f),
    (0x302a, 0x302f),
    (0x3099, 0x309c),
    (0x30fc, 0x30fc),
    (0xa66f, 0xa66f),
    (0xa67c, 0xa67d),
    (0xa67f, 0xa67f),
    (0xa69c, 0xa69d),
    (0xa6f0, 0xa6f1),
    (0xa700, 0xa721),
    (0xa788, 0xa78a),
    (0xa7f1, 0xa7f1),
    (0xa7f8, 0xa7f9),
    (0xa806, 0xa806),
    (0xa82c, 0xa82c),
    (0xa8c4, 0xa8c4),
    (0xa8e0, 0xa8f1),
    (0xa92b, 0xa92e),
    (0xa953, 0xa953),
    (0xa9b3, 0xa9b3),
    (0xa9c0, 0xa9c0),
    (0xa9e5, 0xa9e5),
    (0xaa7b, 0xaa7d),
    (0xaabf, 0xaac2),
    (0xaaf6, 0xaaf6),
    (0xab5b, 0xab5f),
    (0xab69, 0xab6b),
    (0xabec, 0xabed),
    (0xfb1e, 0xfb1e),
    (0xfe20, 0xfe2f),
    (0xff3e, 0xff3e),
    (0xff40, 0xff40),
    (0xff70, 0xff70),
    (0xff9e, 0xff9f),
    (0xffe3, 0xffe3),
    (0x102e0, 0x102e0),
    (0x10780, 0x10785),
    (0x10787, 0x107b0),
    (0x107b2, 0x107ba),
    (0x10a38, 0x10a3a),
    (0x10a3f, 0x10a3f),
    (0x10ae5, 0x10ae6),
    (0x10d22, 0x10d27),
    (0x10d4e, 0x10d4e),
    (0x10d69, 0x10d6d),
    (0x10efa, 0x10efa),
    (0x10efd, 0x10eff),
    (0x10f46, 0x10f50),
    (0x10f82, 0x10f85),
    (0x11046, 0x11046),
    (0x11070, 0x11070),
    (0x110b9, 0x110ba),
    (0x11133, 0x11134),
    (0x11173, 0x11173),
    (0x111c0, 0x111c0),
    (0x111ca, 0x111cc),
    (0x11235, 0x11236),
    (0x112e9, 0x112ea),
    (0x1133b, 0x1133c),
    (0x1134d, 0x1134d),
    (0x11366, 0x1136c),
    (0x11370, 0x11374),
    (0x113ce, 0x113d0),
    (0x113d2, 0x113d3),
    (0x113e1, 0x113e2),
    (0x11442, 0x11442),
    (0x11446, 0x11446),
    (0x114c2, 0x114c3),
    (0x115bf, 0x115c0),
    (0x1163f, 0x1163f),
    (0x116b6, 0x116b7),
    (0x1172b, 0x1172b),
    (0x11839, 0x1183a),
    (0x1193d, 0x1193e),
    (0x11943, 0x11943),
    (0x119e0, 0x119e0),
    (0x11a34, 0x11a34),
    (0x11a47, 0x11a47),
    (0x11a99, 0x11a99),
    (0x11c3f, 0x11c3f),
    (0x11d42, 0x11d42),
    (0x11d44, 0x11d45),
    (0x11d97, 0x11d97),
    (0x11dd9, 0x11dd9),
    (0x11f41, 0x11f42),
    (0x11f5a, 0x11f5a),
    (0x13447, 0x13455),
    (0x1612f, 0x1612f),
    (0x16af0, 0x16af4),
    (0x16b30, 0x16b36),
    (0x16d6b, 0x16d6c),
    (0x16f8f, 0x16f9f),
    (0x16ff0, 0x16ff1),
    (0x1aff0, 0x1aff3),
    (0x1aff5, 0x1affb),
    (0x1affd, 0x1affe),
    (0x1cf00, 0x1cf2d),
    (0x1cf30, 0x1cf46),
    (0x1d167, 0x1d169),
    (0x1d16d, 0x1d172),
    (0x1d17b, 0x1d182),
    (0x1d185, 0x1d18b),
    (0x1d1aa, 0x1d1ad),
    (0x1e030, 0x1e06d),
    (0x1e130, 0x1e136),
    (0x1e2ae, 0x1e2ae),
    (0x1e2ec, 0x1e2ef),
    (0x1e5ee, 0x1e5ef),
    (0x1e8d0, 0x1e8d6),
    (0x1e944, 0x1e946),
    (0x1e948, 0x1e94a),
];

/// `\p{Diacritic}` membership: true when `c` falls in a pinned range.
fn is_diacritic(c: char) -> bool {
    let cp = u32::from(c);
    matches!(DIACRITIC_RANGES.partition_point(|&(_, hi)| hi < cp),
        i if i < DIACRITIC_RANGES.len() && DIACRITIC_RANGES[i].0 <= cp)
}

/// The `day` query param: exact `YYYY-MM-DD` (10 UTF-16 units, digits at
/// 0-3/5-6/8-9 and '-' at 4/7) or today's Eastern day.
fn cotd_day_from_query(query: Option<&str>) -> String {
    // const day = typeof req.query.day === 'string' && /^\d{4}-\d{2}-\d{2}$/
    //               .test(req.query.day) ? req.query.day : easternDay()
    match qs_get(query, "day") {
        QsVal::Scalar(s)
            if s.len() == 10
                && s.bytes().enumerate().all(|(i, b)| match i {
                    4 | 7 => b == b'-',
                    _ => b.is_ascii_digit(),
                }) =>
        {
            s
        }
        _ => eastern_day(now_ms()),
    }
}

/// The `card` object: face/img fallback chain + the edhrec URL built from
/// the raw name (mirrors the route's destructuring exactly).
fn cotd_card_payload(raw: &Value) -> Value {
    // face = (raw.card_faces && raw.card_faces[0]) || raw   (arrays only:
    // a non-array card_faces is unreachable from scryfall-local)
    let face = raw
        .get("card_faces")
        .and_then(|v| v.as_array())
        .and_then(|a| a.first())
        .filter(|f| js_truthy(Some(f)))
        .cloned()
        .unwrap_or_else(|| raw.clone());
    // img = raw.image_uris || face.image_uris || {}
    let img = raw
        .get("image_uris")
        .filter(|v| js_truthy(Some(v)))
        .or_else(|| face.get("image_uris").filter(|v| js_truthy(Some(v))))
        .cloned()
        .unwrap_or(Value::Object(Map::new()));
    let field_or = |name: &str, fb: &str| -> Value {
        match img.as_object().and_then(|m| m.get(name)) {
            Some(v) if js_truthy(Some(v)) => v.clone(),
            _ => Value::String(fb.into()),
        }
    };
    let image_url = match img.as_object().and_then(|m| m.get("normal")) {
        Some(v) if js_truthy(Some(v)) => v.clone(),
        _ => field_or("large", ""),
    };
    let type_line = raw
        .get("type_line")
        .filter(|v| js_truthy(Some(v)))
        .or_else(|| face.get("type_line").filter(|v| js_truthy(Some(v))))
        .cloned()
        .unwrap_or(Value::String(String::new()));
    let name_for_slug = match raw.get("name") {
        Some(v) if js_truthy(Some(v)) => js_str(v),
        _ => String::new(), // edhrecSlug(String(n || ''))
    };
    obj(&[
        ("id", raw.get("id").cloned().unwrap_or(Value::Null)),
        ("name", raw.get("name").cloned().unwrap_or(Value::Null)),
        ("type_line", type_line),
        (
            "color_identity",
            raw.get("color_identity")
                .filter(|v| js_truthy(Some(v)))
                .cloned()
                .unwrap_or(Value::Array(vec![])),
        ),
        ("set", raw.get("set").cloned().unwrap_or(Value::Null)),
        ("image_url", image_url),
        ("art_crop", field_or("art_crop", "")),
        (
            "edhrec_url",
            Value::String(format!(
                "https://edhrec.com/commanders/{}",
                edhrec_slug(&name_for_slug)
            )),
        ),
    ])
}

/// Day-keyed cache insert with the Map>7 FIFO eviction (Node semantics).
fn cotd_cache_put(day: String, payload: &Value) {
    let mut c = cotd_cache().guard();
    if !c.0.contains_key(&day) {
        c.1.push_back(day.clone());
    }
    c.0.insert(day, payload.clone());
    while c.0.len() > COTD_CACHE_MAX {
        match c.1.pop_front() {
            Some(old) => {
                c.0.remove(&old);
            }
            None => break,
        }
    }
}

pub async fn handle_cotd(State(st): State<AppState>, req: Request) -> Response {
    if !st.owns("cards_meta") || req.method() != Method::GET || st.db.is_none() {
        return crate::proxy(State(st), req).await;
    }
    let query = req.uri().query().map(str::to_string);
    let headers = req.headers().clone();
    let (pool, cond, _uid) = match gate_core(&st, &headers, &Method::GET) {
        Ok(v) => v,
        Err(res) => return *res,
    };
    let _ = &pool;
    let Some(base) = local_base(&st) else {
        return replay_get(&st, &headers, "/api/stats/commander-of-the-day", query).await;
    };
    let day = cotd_day_from_query(query.as_deref());
    if let Some(hit) = cotd_cache().guard().0.get(&day) {
        return res_json(hit, &cond);
    }
    // Node's whole body sits in one try: EVERY throw → the 502 below.
    let Ok(first) = fetch_window(
        &st,
        &WindowRequest {
            base: &base,
            q: COTD_QUERY,
            offset: 0,
            limit: 1,
            order: Some("name"),
        },
    )
    .await
    else {
        return err_json(StatusCode::BAD_GATEWAY, "Commander of the day unavailable");
    };
    let total = match first.total {
        Some(t) if js_number_truthy(t) => t,
        _ => return err_json(StatusCode::SERVICE_UNAVAILABLE, "No commanders available"),
    };
    let idx = (f64::from(day_hash(&format!("cotd:{day}")))) % total;
    let cards: Vec<Value> = if idx == 0.0 {
        first.cards
    } else {
        match fetch_window(
            &st,
            &WindowRequest {
                base: &base,
                q: COTD_QUERY,
                offset: idx as i64,
                limit: 1,
                order: Some("name"),
            },
        )
        .await
        {
            Ok(w) => w.cards,
            Err(_) => return err_json(StatusCode::BAD_GATEWAY, "Commander of the day unavailable"),
        }
    };
    let Some(raw) = cards.first().cloned() else {
        return err_json(StatusCode::SERVICE_UNAVAILABLE, "No commander found");
    };
    let payload = obj(&[
        ("day", Value::String(day.clone())),
        (
            "show",
            Value::Bool(day_hash(&format!("show:{day}")).is_multiple_of(2)),
        ),
        ("card", cotd_card_payload(&raw)),
    ]);
    cotd_cache_put(day, &payload);
    res_json(&payload, &cond)
}
