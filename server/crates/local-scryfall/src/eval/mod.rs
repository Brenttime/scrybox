//! Query AST evaluation: turns parsed `Node`/`Filter` trees into roaring
//! bitmaps of matching printings. Filter-variant evaluation lives in the
//! per-category submodules; shared scan/price helpers stay here.

use crate::index::{Index, STAR};
use crate::prints;
use crate::prints::eff_price;
use crate::query::{Cmp, Filter, Node, NumField, HAS_ARTSERIES};
use nodes::eval_node;
use print_attrs::CmcParity;
use rayon::iter::IntoParallelIterator;
use rayon::iter::ParallelIterator;
use roaring::RoaringBitmap;

mod color;
mod is_tags;
mod logic;
mod mana;
mod nodes;
mod numeric;
mod print_attrs;
mod sets;
mod text;
pub fn eval(nodes: &[Node], ix: &Index, warnings: &mut Vec<String>) -> RoaringBitmap {
    if nodes.is_empty() {
        return ix.universe.clone();
    }
    let mut parts: Vec<RoaringBitmap> = nodes.iter().map(|n| eval_node(n, ix, warnings)).collect();
    if parts.len() == 1 {
        // INFALLIBLE: guarded by parts.len() == 1 just above.
        return parts.pop().expect("one part");
    }
    parts.sort_by_key(RoaringBitmap::len);
    let mut it = parts.into_iter();
    // INFALLIBLE: nodes is non-empty (early return above) and len > 1 here.
    let mut acc = it.next().expect("at least two parts");
    for p in it {
        acc &= &p;
        if acc.is_empty() {
            break;
        }
    }
    acc
}

/// Parity w6a: accent fold for artist matching. The bulk dump stores most
/// artist names ASCII-folded already ("Zoltan Boros", "Gabor Szikszai") but
/// keeps the odd rare char ("Volkan Baǵa" with U+0135), while upstream
/// artist: matching is accent-insensitive ("volkan baga" == 255). Small
/// explicit table — only what MTG artist credits actually contain.
pub fn fold_artist(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            'á' | 'à' | 'â' | 'ä' | 'ã' | 'å' | 'ā' | 'ă' | 'ą' | 'æ' => 'a',
            'é' | 'è' | 'ê' | 'ë' | 'ē' | 'ě' | 'ė' | 'ę' => 'e',
            'í' | 'ì' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => 'i',
            'ó' | 'ò' | 'ô' | 'ö' | 'õ' | 'ø' | 'ō' | 'ő' | 'œ' => 'o',
            'ú' | 'ù' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' => 'u',
            'ý' | 'ÿ' => 'y',
            'ç' | 'ć' | 'č' | 'ĉ' => 'c',
            'đ' | 'ð' => 'd',
            'ğ' | 'ǵ' | 'ĝ' | 'ģ' | 'ǥ' => 'g',
            'ĥ' | 'ħ' => 'h',
            'ĵ' => 'j',
            'ķ' | 'ĸ' => 'k',
            'ł' | 'ĺ' | 'ľ' | 'ļ' => 'l',
            'ñ' | 'ń' | 'ŉ' | 'ņ' | 'ŋ' => 'n',
            'ŕ' | 'ř' | 'ŗ' => 'r',
            'ś' | 'š' | 'ŝ' | 'ş' | 'ß' => 's',
            'ţ' | 'ť' | 'ŧ' | 'þ' => 't',
            'ŵ' => 'w',
            'ź' | 'ž' | 'ż' => 'z',
            _ => c,
        })
        .collect()
}

fn scan(ix: &Index, pred: impl Sync + Fn(u32) -> bool) -> RoaringBitmap {
    let v: Vec<u32> = (0..ix.cards.len() as u32)
        .into_par_iter()
        .filter(|&i| pred(i))
        .collect();
    RoaringBitmap::from_iter(v)
}

/// Parity w6a: NumField/PriceExists kind code for the price fields
/// (0 `usd`, 1 `usd_foil`, 2 `tix`, 3 `eur`, 4 `eur_foil` — the side-index
/// effective-price numbering), None for everything else.
#[inline]
fn price_kind(f: NumField) -> Option<u8> {
    match f {
        NumField::PriceUsd => Some(0),
        NumField::PriceUsdFoil => Some(1),
        NumField::PriceTix => Some(2),
        NumField::PriceEur => Some(3),
        NumField::PriceEurFoil => Some(4),
        NumField::PriceUsdEtched => Some(5),
        _ => None,
    }
}

/// Parity w6a: ∃-over-all-printings price test against the `all_cards` side
/// index (effective price incl. foil/etched fallbacks). No-op when the side
/// index is not loaded — predicates keep the default-cards baseline.
#[inline]
fn side_price_any(ix: &Index, card: u32, kind: u8, test: impl Fn(f32) -> bool) -> bool {
    // tix (kind 2) never resolves through the side index: MTGO printings sit
    // under the SAME oracle as paper prints, and upstream only shows a tix
    // price when the DISPLAYED printing is the MTGO one (w6a calibration:
    // side-fallback tix pushed tix>1 to 3207 vs upstream 260).
    if kind == 2 {
        return false;
    }
    // Foil/etched figures legitimately live on variant sheets, so variation
    // rows may feed kinds 1/4/5; the plain USD/EUR comparators stay inside
    // the english non-promo non-token non-variation pool (w6a calibration:
    // unfiltered side rescue pushed frame:2015 usd>1 to 8735 vs 8165).
    let allow_variation = matches!(kind, 1 | 4 | 5);
    let block = prints::SR_PROMO
        | prints::SR_TOKEN
        | prints::SR_NONEN
        | if allow_variation {
            0
        } else {
            prints::SR_VARIATION
        };
    for p in prints::recs(ix, card) {
        if p.flags & block != 0 {
            continue;
        }
        let x = eff_price(p, kind);
        if !x.is_nan() && test(x) {
            return true;
        }
    }
    false
}

/// cn pair-comparison for one printing (raw collector number + numeric
/// prefix). Shared by the Card path and the w6a side-record path.
fn cn_match(op: Cmp, num: u32, full: Option<&str>, raw: &str, cn_val: u32) -> bool {
    let flat = raw
        .trim_end_matches('★')
        .trim_end_matches('*')
        .to_lowercase();
    let digits: String = flat.chars().take_while(char::is_ascii_digit).collect();
    match (&full, op) {
        // Parity w6a (data-driven from cached upstream page-1 oracle ids):
        // an alpha-suffixed '=' matches the exact string OR the bare-numeric
        // twin — upstream cn=12a returns prints whose collector number is
        // literally '12' (numeric part equal, print carries no suffix).
        (Some(f), Cmp::Eq) => {
            if flat.as_str() == *f {
                return true;
            }
            let qn: String = f.chars().take_while(char::is_ascii_digit).collect();
            !qn.is_empty() && digits == qn && flat.len() == digits.len()
        }
        (Some(f), Cmp::Ne) => flat.as_str() != *f,
        (None, Cmp::Eq) => !digits.is_empty() && cn_val == num,
        (None, Cmp::Ne) => digits.is_empty() || cn_val != num,
        (Some(f), _) => {
            if digits.is_empty() {
                return false; // alpha-only print never passes
            }
            let qs = f.trim_end_matches('★').trim_end_matches('*');
            match op {
                // Parity w7 (borrow A5, parent approved): for an alpha
                // query 'cn<12a' the tie at v==12 requires a REAL suffix
                // ('' < s < 'a') — bare '12' is EXCLUDED (golden cn<12a
                // 3,082 has no plain-12 oracles; w7 replay 3,135 vs 3,135).
                Cmp::Lt => {
                    cn_val < num
                        || (cn_val == num && flat.len() > digits.len() && flat.as_str() < qs)
                }
                Cmp::Le => {
                    cn_val < num
                        || (cn_val == num && flat.len() > digits.len() && flat.as_str() <= qs)
                }
                Cmp::Gt => cn_val > num || (cn_val == num && flat.as_str() > qs),
                Cmp::Ge => cn_val > num || (cn_val == num && flat.as_str() >= qs),
                // INFALLIBLE: Cmp::Eq/Ne are matched by earlier arms of the
                // enclosing (full, op) match, so only range ops reach here.
                _ => unreachable!(),
            }
        }
        (None, _) => {
            if digits.is_empty() {
                // pure-alpha bonus printing: sorts high, matches
                // lower-bound comparisons only.
                return matches!(op, Cmp::Ge | Cmp::Gt);
            }
            if flat.len() > digits.len() {
                // Parity w7 (borrow A5): suffixed prints compare by NUMERIC
                // PREFIX on lower-bound ranges — '100a' satisfies cn>100
                // (pair order 100a > 100), '99a' does not. (w5 treated ALL
                // suffixed prints as NULL here; the w7 replay over the
                // ungated allprints universe — cn>100 23,209 vs golden
                // 23,492, page-1 members all present — requires the prefix
                // compare.) Upper bounds stay strict: cn<12 excludes 12a.
                return matches!(op, Cmp::Ge | Cmp::Gt) && cn_val >= num;
            }
            match op {
                Cmp::Lt => cn_val < num,
                Cmp::Le => cn_val <= num,
                Cmp::Gt => cn_val > num,
                Cmp::Ge => cn_val >= num,
                // INFALLIBLE: Cmp::Eq/Ne are matched by earlier arms of the
                // enclosing (full, op) match, so only range ops reach here.
                _ => unreachable!(),
            }
        }
    }
}

/// True if the AST contains any otag: filter. otag queries are reported
/// oracle-deduplicated (one representative printing per oracle), matching
/// scryfall.com's default-search `total_cards` semantics.
pub fn uses_otag(nodes: &[Node]) -> bool {
    nodes.iter().any(node_has_otag)
}

/// Parity w7 (borrow A4): true when the WHOLE query is a bare layout-level
/// negative (`-is:mdfc`) answered in print-count mode by the Not arm in
/// `eval_node` — the all-printings minus-set is already oracle-ungated, so
/// `api.rs` must NOT apply the default-search pool gate (upstream's golden is
/// 38,899 distinct oracles — far beyond the 33,909-card visible pool).
/// Combos (`t:creature -is:mdfc`) keep the normal gate: only the leading
/// minus-set is ungated, the query itself stays a pool query.
pub fn uses_print_mode(nodes: &[Node]) -> bool {
    matches!(
        nodes,
        [Node::Not(b)] if matches!(**b, Node::Filter(Filter::Is(ref t)) if t == "mdfc")
    )
}

fn node_has_otag(n: &Node) -> bool {
    match n {
        Node::And(v) | Node::Or(v) => v.iter().any(node_has_otag),
        Node::Not(b) => node_has_otag(b),
        Node::Filter(Filter::OracleTag(_)) => true,
        _ => false,
    }
}

/// True if the AST contains any id: filter. Scryfall counts id: results as
/// DISTINCT ORACLES (verified: `total_cards("id:wubrg") == total_cards("*")` ==
/// 33816 == unique-card pool), so these queries report oracle-deduplicated
/// totals with one representative printing per oracle, like otag: queries.
pub fn uses_id(nodes: &[Node]) -> bool {
    nodes.iter().any(node_has_id)
}

fn node_has_id(n: &Node) -> bool {
    match n {
        Node::And(v) | Node::Or(v) => v.iter().any(node_has_id),
        Node::Not(b) => node_has_id(b),
        Node::Filter(Filter::Id(_)) => true,
        _ => false,
    }
}

/// Where a node sits relative to `not:` wrappers while scanning the AST for
/// extras semantics. Encapsulates the traversal flag that used to be a bare
/// bool: negative print-attribute tags (`-is:fnm`) do not unlock extras, so
/// the gate needs to know whether it is inside a `not:` subtree.
#[derive(Clone, Copy, PartialEq, Eq)]
enum NotContext {
    Outside,
    Inside,
}

/// True when the query explicitly targets "extras" content (tokens, art
/// sheets, planar/scheme/vanguard sheets, promo-type printings) or broadens
/// visibility with include:extras/all. Upstream auto-shows such content even
/// though the default unique-card pool hides it (live-probed: t:scheme/t:plane
/// return the sheets, is:token returns tokens, plain text search does NOT).
/// api.rs skips the default-search pool gate for these queries.
pub fn wants_extras(nodes: &[Node]) -> bool {
    nodes
        .iter()
        .any(|n| node_wants_extras(n, NotContext::Outside))
}

fn node_wants_extras(n: &Node, ctx: NotContext) -> bool {
    match n {
        Node::And(v) | Node::Or(v) => v.iter().any(|x| node_wants_extras(x, ctx)),
        Node::Not(b) => node_wants_extras(b, NotContext::Inside),
        Node::Filter(f) => filter_wants_extras(f, ctx),
        _ => false,
    }
}

/// parity w5 §9 (borrow report): NEGATIVE print-attribute terms (`-is:fnm`,
/// `-is:judge_gift`, …) are oracle predicates over the VISIBLE pool upstream
/// (`−is:fnm` 33,827 = pool), unlike the positives which search the hidden
/// promo printings themselves (extras semantics, no dedup). Inside `NOT()`,
/// these tags therefore do NOT unlock extras.
const PRINT_ATTR_NEG: &[&str] = &[
    "datestamped",
    "buyabox",
    "boosterfun",
    "fnm",
    "judgegift",
    "judge_gift",
    "prerelease",
    "inset",
    "promopack",
    "league",
    "openrunner",
    "bundle",
    "emergency",
    "stamped",
    "textlesspromo",
    "serialized",
    "invitational",
    "gameday",
];

const EXTRAS_TYPE_WORDS: &[&str] = &[
    "token",
    "tokens",
    "scheme",
    "schemes",
    "vanguard",
    "vanguards",
    "phenomenon",
    "phenomena",
    "plane",
    "planes",
    "planar",
    "emblem",
    "emblems",
    "contraption",
    "contraptions",
    "conspiracy",
    "conspiracies",
    "attraction",
    "attractions",
    "art",
    "art series",
    "art_series",
    "artseries",
    "sticker",
    "stickers",
];

const EXTRAS_IS_WORDS: &[&str] = &[
    "token",
    "tokens",
    "double_faced_token",
    "doublefacedtoken",
    "dfctoken",
    "dfc",
    "doublefaced",
    "double-faced",
    "modal",
    "modal_dfc",
    "funny",
    "emblem",
    "emblems",
    "scheme",
    "schemes",
    "plane",
    "planes",
    "planar",
    "phenomenon",
    "phenomena",
    "vanguard",
    "vanguards",
    "contraption",
    "contraptions",
    "artseries",
    "art_series",
    "planeswalkerdeck",
    "boxtopper",
    "boxtoppers",
    "globalillustrator",
    "globalillustrators",
    "starter",
    "starters",
    "datestamped",
    "buyabox",
    "boosterfun",
    "fnm",
    "judgegift",
    "judge_gift",
    "prerelease",
    "inset",
    "promopack",
    "league",
    "openrunner",
    "bundle",
    "emergency",
    "stamped",
    "textlesspromo",
    "serialized",
    "invitational",
];

const EXTRAS_LAYOUTS: &[&str] = &[
    "token",
    "double_faced_token",
    "emblem",
    "planar",
    "scheme",
    "vanguard",
    "phenomenon",
    "contraption",
    "art_series",
    "front_card",
];

fn filter_wants_extras(f: &Filter, ctx: NotContext) -> bool {
    match f {
        Filter::IncludeVal(v) => v == "extras" || v == "all",
        // explicit set/collection targeting shows the printings searched
        // (live-probed: promo/expansion-hidden sets still return results).
        //
        // printing-attribute targeting (artist, collector number, release
        // date, grouping, name/name-regex): upstream searches the printings
        // themselves and surfaces hidden-set work (probed: a:"proce" 134,
        // g:fin 779, t:creature cn>=400, name:/\bizzet\b/ 21 all match the
        // UNGATED totals; gating them regresses green rows).
        Filter::Set(_)
        | Filter::InVal(_)
        | Filter::SetType(_)
        | Filter::Artist(_)
        | Filter::Group(_)
        | Filter::Name(_)
        | Filter::NameExact(_)
        | Filter::Released(..)
        | Filter::CrossCmp { .. } => true,
        Filter::Cmp { field, .. } | Filter::CmpRange { field, .. } => {
            matches!(field, NumField::Cn | NumField::Date)
        }
        Filter::Layout(v) => EXTRAS_LAYOUTS.contains(&v.as_str()),
        Filter::Regex { field, .. } => *field == 2 || *field == 0, // t~/re/, name~/re/
        Filter::Type(v) => v.split_whitespace().any(|w| EXTRAS_TYPE_WORDS.contains(&w)),
        Filter::Is(v) => {
            EXTRAS_IS_WORDS.contains(&v.as_str())
                && !(ctx == NotContext::Inside && PRINT_ATTR_NEG.contains(&v.as_str()))
        }
        // Parity w6a: has:artseries targets the hidden art-series printings
        // themselves — same extras semantics as is:artseries (golden 2,352;
        // without the gate exemption the id_vis pool mask zeros the scan).
        Filter::HasField(k) => *k == HAS_ARTSERIES,
        _ => false,
    }
}

fn num_field(ix: &Index, i: usize, f: NumField) -> f32 {
    let c = &ix.cards[i];
    match f {
        NumField::Cmc => c.cmc,
        NumField::Power => c.power,
        NumField::Toughness => c.toughness,
        NumField::Loyalty => c.loyalty,
        NumField::Defense => c.defense,
        NumField::Colors => c.colors.count_ones() as f32,
        NumField::PriceUsd => {
            // TCGplayer unified listings: when a printing has no non-foil
            // price, Scryfall's usd filter uses the foil price (verified on
            // live diffs: e.g. 7ED Abyssal Specter usd=null foil=17.88 still
            // matches usd>5). Without this, usd>5 lands ~24% below upstream.
            own_or_foil(c.prices[0], c.prices[1])
        }
        NumField::PriceUsdFoil => c.prices[1],
        NumField::PriceTix => c.prices[2],
        NumField::PriceEur => {
            // parity w5 §7 (borrow-plan): cardmarket unified listings — a
            // print with no non-foil eur price is priced by its eur_foil,
            // mirroring the usd fallback above (golden eur>=5 4,689; our
            // own-value-only count was 3,478). tix has no *_foil field in
            // the bulk dump, so PriceTix keeps own-value semantics.
            own_or_foil(c.prices[3], c.prices[4])
        }
        NumField::PriceEurFoil => c.prices[4],
        // Parity w6a: the slim dump has no etched price; usd_etched compares
        // resolve exclusively via the all_cards side index (see price_kind).
        // Pt is handled by the Cmp arm directly.
        NumField::PriceUsdEtched | NumField::Pt => f32::NAN,
        NumField::Edhrec => {
            if c.edhrec == u32::MAX {
                f32::NAN
            } else {
                c.edhrec as f32
            }
        }
        NumField::Prints => f32::from(ix.oracle_stats[ix.card_oracle[i] as usize].n_prints),
        NumField::Sets => f32::from(ix.oracle_stats[ix.card_oracle[i] as usize].n_sets),
        NumField::PaperPrints => f32::from(ix.oracle_stats[ix.card_oracle[i] as usize].n_paper),
        NumField::PaperSets => f32::from(ix.oracle_stats[ix.card_oracle[i] as usize].n_paper_sets),
        NumField::Artists => f32::from(ix.oracle_stats[ix.card_oracle[i] as usize].n_artists),
        NumField::Illustrations => f32::from(ix.oracle_stats[ix.card_oracle[i] as usize].n_illus),
        NumField::Year => {
            if c.released == 0 {
                f32::NAN
            } else {
                (c.released / 10_000) as f32
            }
        }
        NumField::Date => {
            if c.released == 0 {
                f32::NAN
            } else {
                c.released as f32
            }
        }
        NumField::Cn => {
            if c.cn_val == u32::MAX {
                f32::NAN
            } else {
                c.cn_val as f32
            }
        }
    }
}

/// Price with unified-listing fallback: the own (non-foil) price, or the
/// foil price when the own price is missing (NaN).
#[inline]
fn own_or_foil(own: f32, foil: f32) -> f32 {
    if own.is_nan() {
        foil
    } else {
        own
    }
}

#[inline]
/// Parse a normalized mana cost string ({W}{U} stripped to "wu") into
/// (generic pips, per-color pip counts). Hybrid/gate slashes count for both sides.
fn mana_pips(cost: &str) -> (u8, [u8; 5]) {
    let mut gc = 0u8;
    let mut pip = [0u8; 5];
    let mut num = String::new();
    let mut run = String::new();
    let flush = |run: &mut String, pip: &mut [u8; 5]| {
        if run.is_empty() {
            return;
        }
        let mut mask = 0u8;
        for ch in run.chars() {
            match ch {
                'w' => mask |= 1,
                'u' => mask |= 2,
                'b' => mask |= 4,
                'r' => mask |= 8,
                'g' => mask |= 16,
                _ => {}
            }
        }
        if mask != 0 {
            for (b, p) in pip.iter_mut().enumerate() {
                if mask & (1 << b) != 0 {
                    *p += 1;
                }
            }
        }
        run.clear();
    };
    for ch in cost.chars() {
        if ch.is_ascii_digit() {
            flush(&mut run, &mut pip);
            num.push(ch);
        } else if ch.is_alphabetic() {
            if !num.is_empty() {
                gc += num.parse::<u8>().unwrap_or(0);
                num.clear();
            }
            run.push(ch.to_ascii_lowercase());
        } else {
            // '/', '{', '}' or space: a separator inside or between symbols.
            // Do NOT flush on '/' so "w/u" stays one symbol; flush on braces/space.
            if ch != '/' {
                flush(&mut run, &mut pip);
            }
            if !num.is_empty() {
                gc += num.parse::<u8>().unwrap_or(0);
                num.clear();
            }
        }
    }
    flush(&mut run, &mut pip);
    if !num.is_empty() {
        gc += num.parse::<u8>().unwrap_or(0);
    }
    (gc, pip)
}

/// parity w5 (borrow-plan §6): does any packed face value satisfy the
/// comparison? Codes: 0 absent, 1..=254 value+1, 255 = '*'. The wildcard
/// satisfies every INEQUALITY (golden pow<=3 14,450 vs 14,431 etc.) but never
/// plain equality — pow=3 must not swallow the ~200 '*' creatures.
fn face_pack_any(pack: u64, op: Cmp, v: f32) -> bool {
    let mut p = pack;
    for _ in 0..8 {
        let code = (p & 0xFF) as u8;
        p >>= 8;
        if code == 0 {
            continue;
        }
        // bare '*' compares as 0 (#246): satisfies pow<=3 (golden 14450 vs
        // 14431), never pow>1 (battery: 14,833 vs 14,515 when it matched).
        let x = if code == 255 {
            0.0
        } else {
            f32::from(code - 1)
        };
        if cmp_f(x, op, v) {
            return true;
        }
    }
    false
}

fn num_any(top: f32, pack: u64, op: Cmp, v: f32) -> bool {
    // bare '*' compares as 0 (#246; `1+*` is already stored as 1).
    let x = if top == STAR { 0.0 } else { top };
    if !x.is_nan() && cmp_f(x, op, v) {
        return true;
    }
    face_pack_any(pack, op, v)
}

#[expect(
    clippy::float_cmp,
    reason = "`=`/`!=` search operators are exact IEEE comparisons by contract (NaN never equal, -0.0 == 0.0); values are parsed query literals vs stored card numbers, not computed results"
)]
fn cmp_f(x: f32, op: Cmp, v: f32) -> bool {
    match op {
        Cmp::Eq => x == v,
        Cmp::Ne => x != v,
        Cmp::Lt => x < v,
        Cmp::Le => x <= v,
        Cmp::Gt => x > v,
        Cmp::Ge => x >= v,
    }
}

/// Top-level filter dispatch: one exhaustive match mapping every `Filter`
/// variant to the group module that owns its evaluation. Exhaustiveness is
/// enforced by the compiler — adding a variant without routing it here is a
/// build error, never a silent match-all.
fn eval_filter(f: &Filter, ix: &Index, w: &mut Vec<String>) -> RoaringBitmap {
    match f {
        Filter::IncludeVal(_) => logic::eval_include_val(ix),
        Filter::Text(_) => logic::eval_key_text(ix),
        Filter::Unique(_) => logic::eval_unique_mode(ix),
        Filter::Warn0(msg) => logic::eval_warn_zero(msg, w),
        Filter::Fatal400(msg) => logic::eval_fatal_400(msg, w),
        Filter::Ignored(msg) => logic::eval_ignored(msg, ix, w),
        Filter::OracleTag(v) => logic::eval_oracle_tag(v, ix, w),
        Filter::CardTag(v) => logic::eval_card_tag(v, w),
        Filter::ArtTag(v) => logic::eval_art_tag(v, w),
        Filter::Name(v) => text::eval_filter_name(v, ix, w),
        Filter::NameExact(v) => text::eval_filter_name_exact(v, ix, w),
        Filter::NameText(q) => text::eval_filter_name_text(q, ix, w),
        Filter::Oracle(v) => text::eval_filter_oracle(v, ix, w),
        Filter::FullOracle(v) => text::eval_filter_full_oracle(v, ix, w),
        Filter::FlavorText(v) => text::eval_filter_flavor_text(v, ix, w),
        Filter::Type(v) => text::eval_filter_type(v, ix, w),
        Filter::Keyword(v) => text::eval_filter_keyword(v, ix, w),
        Filter::Mana(v) => text::eval_filter_mana(v, ix, w),
        Filter::Artist(v) => text::eval_filter_artist(v, ix, w),
        Filter::Regex { field, pat } => text::eval_filter_regex(field, pat, ix, w),
        Filter::Colors { mask, op, identity } => {
            color::eval_colors(*mask, *op, (*identity).into(), ix)
        }
        Filter::ColorSpecial { identity, kind } => {
            color::eval_color_special((*identity).into(), *kind, ix)
        }
        Filter::Id(v) => color::eval_card_id(v, ix, w),
        Filter::Cmp { field, op, val } => numeric::eval_compare_field(*field, *op, *val, ix, w),
        Filter::CmpRange { field, lo, hi } => numeric::eval_compare_range(*field, *lo, *hi, ix),
        Filter::CrossCmp { a, op, b } => numeric::eval_compare_cross(*a, *op, *b, ix),
        Filter::Rarity(r) => numeric::eval_rarity(*r, ix),
        Filter::ManaSyms(parts) => mana::eval_symbols(parts, ix),
        Filter::Mana2 { need, gc, op } => mana::eval_mana_total(need, *gc, *op, ix),
        Filter::ManaExact { syms, need_x } => mana::eval_mana_exact(syms, (*need_x).into(), ix),
        Filter::ManaCover { need, gc, op } => mana::eval_mana_cover(need, *gc, *op, ix),
        Filter::Devotion { reqs, total } => mana::eval_devotion(reqs, total.as_ref(), ix),
        Filter::CnCmp { op, num, full } => {
            print_attrs::eval_collector_number(*op, *num, full.as_deref(), ix)
        }
        Filter::HasField(kind) => print_attrs::eval_has_field(*kind, ix),
        Filter::PriceExists(kind) => print_attrs::eval_price_exists(*kind, ix),
        Filter::Layout(v) => print_attrs::eval_layout(v, ix, w),
        Filter::Watermark(v) => print_attrs::eval_watermark(v, ix),
        Filter::Produces(kind) => print_attrs::eval_produces(*kind, ix),
        Filter::Parity(even) => print_attrs::eval_cmc_parity(CmcParity::from(*even), ix),
        Filter::NotVal(v) => print_attrs::eval_not_value(v, ix, w),
        Filter::NewKind(mask) => print_attrs::eval_new_kind(*mask, ix),
        Filter::Set(v) => sets::eval_set(v, ix),
        Filter::SetType(v) => sets::eval_set_type(v, ix, w),
        Filter::InVal(v) => sets::eval_in_value(v, ix, w),
        Filter::Block(v) => sets::eval_block(v, ix, w),
        Filter::Group(v) => sets::eval_group(v, ix, w),
        Filter::Games(v) => sets::eval_games(v, ix, w),
        Filter::Lang(v) => sets::eval_lang(v, ix, w),
        Filter::Format(fi) => sets::eval_format(*fi, ix),
        Filter::Banned(fi) => sets::eval_banned(*fi, ix),
        Filter::Restricted(fi) => sets::eval_restricted(*fi, ix),
        Filter::Released(op, v) => sets::eval_released(*op, v, ix, w),
        Filter::InField { kind, value } => sets::eval_in_field(*kind, value, ix, w),
        Filter::Is(tag) => is_tags::eval_is(tag, ix, w),
    }
}

#[cfg(test)]
mod tests {
    use super::{face_pack_any, num_any, STAR};
    use crate::query::Cmp;

    /// #246: bare `*` compares as 0 on the top-level value and in face packs.
    #[test]
    fn bare_star_compares_as_zero() {
        for (op, v, want) in [
            (Cmp::Eq, 0.0, true),
            (Cmp::Ge, 0.0, true),
            (Cmp::Le, 0.0, true),
            (Cmp::Lt, 1.0, true),
            (Cmp::Lt, 0.0, false),
            (Cmp::Gt, 0.0, false),
            (Cmp::Ne, 0.0, false),
            (Cmp::Eq, 3.0, false),
        ] {
            assert_eq!(num_any(STAR, 0, op, v), want, "top * {op:?} {v}");
            assert_eq!(face_pack_any(255, op, v), want, "face * {op:?} {v}");
        }
    }

    /// `1+*` is stored as 1 (top) / code 2 (face), so `tou<2` and `tou=1` match.
    #[test]
    fn star_expression_value_compares_numerically() {
        assert!(num_any(1.0, 0, Cmp::Lt, 2.0));
        assert!(face_pack_any(2, Cmp::Eq, 1.0));
        assert!(!face_pack_any(2, Cmp::Gt, 1.0));
    }
}
