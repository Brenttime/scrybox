//! Behaviour contracts for the local Scryfall engine over the committed
//! synthetic fixture (see `support/mod.rs` for the table).
//!
//! Two kinds of test live here, kept apart on purpose:
//! - PARITY: Scryfall's own semantics (scryfall.com/docs/syntax,
//!   /docs/regular-expressions, /docs/api). Every row is something upstream
//!   documents or answers the same way. Where the engine disagrees, the row
//!   sits in a `#[ignore = "bug #N"]` test with an open issue.
//! - EXTENSIONS (`mod portal_extensions`): behaviour the engine adds on top
//!   of Scryfall, each documented in `local-scryfall/README.md` ("Query
//!   syntax (Scryfall subset)", "API contract"). These are local contracts,
//!   not parity claims.
//!
//! Default search answers one printing per oracle, sorted by name.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy)"
)]

mod support;

use serde_json::{json, Value};
use support::{
    card_at, collection, match_names, names, ok_names, scryfall_search_params, search,
    search_params, suggest, warnings,
};

const BOLT: &str = "Lightning Bolt";
const ELVES: &str = "Llanowar Elves";
const SERRA: &str = "Serra Angel";
const COUNTER: &str = "Counterspell";
const RITUAL: &str = "Dark Ritual";
const SOL: &str = "Sol Ring";
const GOYF: &str = "Tarmogoyf";
const JACE: &str = "Jace, the Mind Sculptor";
const ISLAND: &str = "Island";
const CHARM: &str = "Boros Charm";
const BEARS: &str = "Grizzly Bears";
const GOBLIN: &str = "Goblin";

/// Expected set in the engine's default (name) order.
fn sorted(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|s| (*s).to_string()).collect();
    v.sort_by_key(|s| s.to_lowercase());
    v
}

/// Run every row, collect all mismatches, then fail once.
async fn check_table(rows: &[(&str, &[&str])]) {
    let mut bad = Vec::new();
    for (q, want) in rows {
        let got = ok_names(q).await;
        if got != sorted(want) {
            bad.push(format!("{q:?}: want {:?} got {got:?}", sorted(want)));
        }
    }
    assert!(bad.is_empty(), "mismatches:\n{}", bad.join("\n"));
}

/// Page order checked group by group: groups must appear in this order;
/// order WITHIN a group (the tie-break) is not part of the contract.
fn grouped(got: &[String], groups: &[&[&str]]) -> Result<(), String> {
    let mut i = 0;
    for g in groups {
        let mut part: Vec<&str> = got
            .get(i..i + g.len())
            .ok_or_else(|| format!("too few rows: {got:?} vs {groups:?}"))?
            .iter()
            .map(String::as_str)
            .collect();
        part.sort_unstable();
        let mut want = g.to_vec();
        want.sort_unstable();
        if part != want {
            return Err(format!("got {got:?}, want groups {groups:?}"));
        }
        i += g.len();
    }
    if i == got.len() {
        Ok(())
    } else {
        Err(format!("extra rows: {got:?} vs {groups:?}"))
    }
}

/// Request params, and expected page order as groups (see [`grouped`]).
type Params = &'static [(&'static str, &'static str)];
type Groups = &'static [&'static [&'static str]];

fn sets_of(v: &Value) -> Vec<String> {
    v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["set"].as_str().unwrap().to_string())
        .collect()
}

/// Scryfall's all-terms-ignored envelope; `Err` names what differs.
fn all_ignored(q: &str, st: u16, v: &Value) -> Result<(), String> {
    let ok = st == 400
        && v["object"] == "error"
        && v["code"] == "bad_request"
        && v["details"] == "All of your terms were ignored.";
    if ok {
        Ok(())
    } else {
        Err(format!(
            "{q}: status {st}, object {}, code {}, details {}, total_cards {}",
            v["object"], v["code"], v["details"], v["total_cards"]
        ))
    }
}

// ---------------------------------------------------------------- parity

#[tokio::test]
async fn colour_and_identity_operators() {
    check_table(&[
        // c: / color: = includes the colour
        ("c:r", &[BOLT, CHARM]),
        ("color:red", &[BOLT, CHARM]),
        ("c:rw", &[CHARM]),
        ("c>=rw", &[CHARM]),
        // c= exact
        ("c=r", &[BOLT]),
        ("c=rw", &[CHARM]),
        // c<= at most (colourless included)
        ("c<=r", &[BOLT, SOL, ISLAND]),
        // multicolour / colourless
        ("c:m", &[CHARM]),
        ("c:c", &[SOL, ISLAND]),
        ("c:colorless", &[SOL, ISLAND]),
        // guild nickname
        ("c:boros", &[CHARM]),
        // identity: ci: = fits in that commander's identity
        ("ci:g", &[ELVES, GOYF, BEARS, SOL]),
        ("ci:u", &[COUNTER, JACE, ISLAND, SOL]),
        ("ci>=rw", &[CHARM]),
        ("ci=u", &[COUNTER, JACE, ISLAND]),
        ("id:c", &[SOL]),
        ("id:u", &[COUNTER, JACE, ISLAND, SOL]),
        // colour count, colon form (upstream `c:2` is a count too)
        ("c:2", &[CHARM]),
    ])
    .await;
}

/// docs/syntax: "c=2 is:bear — 'Bears' that are exactly two colors".
/// No `ci=0` row: it would also pass the buggy colour-mask reading.
#[tokio::test]
async fn exact_colour_count_with_equals() {
    check_table(&[
        ("c=2", &[CHARM]),
        ("ci=2", &[CHARM]),
        ("c=1 t:instant", &[BOLT, COUNTER, RITUAL]),
        // ci counts identity colours: Island is colourless with identity U
        // (upstream: `ci=1 !Island` and `ci:1 !Island` match, `c=1` does not)
        ("ci=1 t:land", &[ISLAND]),
        ("ci:1 t:land", &[ISLAND]),
        ("ci:2", &[CHARM]),
        ("c=1 t:land", &[]),
    ])
    .await;
}

/// Colour-count comparisons are strict/inclusive ranges (#263; probed
/// upstream `is:bear`: c>2 == c>=3 = 1, c>=2 = 259, c<2 == c<=1 = 816,
/// ci>2 == ci>=3 = 8, ci<1 == ci=0 = 16).
#[tokio::test]
async fn colour_count_comparisons() {
    check_table(&[
        ("c>1 t:instant", &[CHARM]),
        ("c>=1 t:instant", &[BOLT, COUNTER, RITUAL, CHARM]),
        ("c<2 t:instant", &[BOLT, COUNTER, RITUAL]),
        ("c<=2 t:instant", &[BOLT, COUNTER, RITUAL, CHARM]),
        ("c>0 t:land", &[]),
        ("c<1 t:land", &[ISLAND]),
        ("ci>0 t:land", &[ISLAND]),
        ("ci<1 t:land", &[]),
        ("ci>1 t:instant", &[CHARM]),
        ("ci>=2 t:instant", &[CHARM]),
        ("ci<2 t:instant", &[BOLT, COUNTER, RITUAL]),
        ("ci<=1 t:instant", &[BOLT, COUNTER, RITUAL]),
        // empty ranges match nothing (upstream c>5 / c<0 is:bear: 404)...
        ("c>5 t:instant", &[]),
        ("ci<0 t:land", &[]),
        // ...unlike 6-9, an unknown colour that is dropped (c>6 is:bear = all)
        ("c>6 t:instant", &[BOLT, COUNTER, RITUAL, CHARM]),
    ])
    .await;
}

#[tokio::test]
async fn type_oracle_name_and_mana_operators() {
    check_table(&[
        ("t:creature", &[ELVES, SERRA, GOYF, BEARS]),
        ("type:Instant", &[BOLT, COUNTER, RITUAL, CHARM]),
        ("T:CREATURE", &[ELVES, SERRA, GOYF, BEARS]),
        ("t:legendary", &[JACE]),
        ("t:\"basic land\"", &[ISLAND]),
        ("t:angel", &[SERRA]),
        // regex without literal spaces or groups (those are #241)
        ("t:/^creature\\s—\\s[eb]/", &[ELVES, BEARS]),
        ("o:\"counter target\"", &[COUNTER]),
        ("o:damage", &[BOLT, CHARM]),
        ("oracle:indestructible", &[CHARM]),
        // ~ = this card's name
        ("o:\"~ deals\"", &[BOLT, CHARM]),
        ("o:/add\\s\\{[bc]\\}/", &[RITUAL, SOL]),
        ("name:bolt", &[BOLT]),
        ("name:/^s/", &[SERRA, SOL]),
        ("!\"Lightning Bolt\"", &[BOLT]),
        ("!\"lightning bolt\"", &[BOLT]),
        ("!lightning", &[]),
        // m: = at least these symbols
        ("m:{U}{U}", &[COUNTER, JACE]),
        ("mana:{R}{W}", &[CHARM]),
        ("m:{W}", &[SERRA, CHARM]),
        ("a:\"christopher rush\"", &[BOLT]),
        ("artist:moeller", &[BOLT]),
        ("ft:anything", &[]),
        ("wm:boros", &[CHARM]),
        ("watermark:azorius", &[]),
    ])
    .await;
}

/// docs/regular-expressions: "All characters in your expression are
/// significant and whitespace will be matched"; `(re|fe)` groups are
/// supported. Upstream answers these forms (probed).
#[tokio::test]
async fn regex_values_may_contain_spaces_and_groups() {
    check_table(&[
        ("t:/^creature — (elf|bear)/", &[ELVES, BEARS]),
        ("o:/add \\{[bc]\\}/", &[RITUAL, SOL]),
        ("t:/^creature\\s—\\s(elf|bear)/", &[ELVES, BEARS]),
    ])
    .await;
}

#[tokio::test]
async fn numeric_comparisons() {
    check_table(&[
        ("cmc=1", &[BOLT, ELVES, RITUAL, SOL]),
        ("mv:1", &[BOLT, ELVES, RITUAL, SOL]),
        ("cmc>=4", &[SERRA, JACE]),
        ("cmc>4", &[SERRA]),
        ("cmc<1", &[ISLAND]),
        ("cmc<=0", &[ISLAND]),
        ("mv=2", &[COUNTER, GOYF, CHARM, BEARS]),
        ("cmc!=1 t:instant", &[COUNTER, CHARM]),
        ("pow>=2", &[SERRA, BEARS]),
        ("power=1", &[ELVES]),
        // Tarmogoyf (*/1+*) kept out of this row on purpose: see #246
        ("tou<2 cmc=1", &[ELVES]),
        ("toughness>3", &[SERRA]),
        ("loy=3", &[JACE]),
        ("loyalty>3", &[]),
        ("r:mythic", &[JACE]),
        ("r>=rare", &[JACE, GOYF]),
        ("rarity:u", &[BOLT, SERRA, COUNTER, SOL, CHARM]),
        ("r<uncommon", &[BOLT, ELVES, RITUAL, ISLAND, BEARS]),
        ("usd>100", &[BOLT, SOL]),
        ("usd<1", &[ELVES, CHARM]),
        ("usd>=1000", &[SOL]),
        ("year=1994", &[SERRA, COUNTER, RITUAL, SOL, ISLAND, BEARS]),
        ("year=1993", &[BOLT]),
        ("year>2010", &[BOLT, ELVES, CHARM]),
        ("date>=2018-01-01", &[BOLT, ELVES]),
        (
            "date<1995-01-01",
            &[BOLT, SERRA, COUNTER, RITUAL, SOL, ISLAND, BEARS],
        ),
        ("date<1994-01-01", &[BOLT]),
        ("cn:146", &[BOLT]),
        ("cn>200 s:3ed", &[SOL, ISLAND]),
        ("prints>1", &[BOLT]),
        ("sets=3", &[BOLT]),
    ])
    .await;
}

/// Upstream treats `*` as 0: `s:fut !Tarmogoyf tou<2` matches (probed).
#[tokio::test]
async fn star_power_toughness_compare_as_zero() {
    check_table(&[("tou<2", &[ELVES, GOYF]), ("pow=0 t:creature", &[GOYF])]).await;
}

#[tokio::test]
async fn set_format_and_keyword_operators() {
    check_table(&[
        ("s:3ed", &[SERRA, COUNTER, RITUAL, BEARS, SOL, ISLAND]),
        ("s:lea", &[BOLT]),
        ("set:m10", &[BOLT]),
        ("e:2xm", &[BOLT]),
        ("in:m10", &[BOLT]),
        ("st:masters", &[BOLT]),
        (
            "f:modern",
            &[BOLT, ELVES, SERRA, GOYF, JACE, ISLAND, CHARM, BEARS],
        ),
        (
            "legal:legacy",
            &[
                BOLT, ELVES, SERRA, COUNTER, RITUAL, GOYF, JACE, ISLAND, CHARM, BEARS,
            ],
        ),
        ("f:standard", &[ISLAND]),
        ("f:pauper", &[BOLT, ELVES, COUNTER, RITUAL, ISLAND, CHARM]),
        ("f:edh t:artifact", &[SOL]),
        ("banned:legacy", &[SOL]),
        ("restricted:vintage", &[SOL]),
        ("kw:flying", &[SERRA]),
        ("keyword:vigilance", &[SERRA]),
        ("game:paper t:planeswalker", &[JACE]),
        ("game:arena", &[]),
    ])
    .await;
}

/// Only `is:`/`has:` values upstream supports. (`is:multicolored`, `is:colorless`,
/// `is:creature`, `is:planeswalker` are 400 upstream; the engine documents them
/// as extensions, see `portal_extensions`.)
#[tokio::test]
async fn is_and_has_keywords() {
    check_table(&[
        (
            "is:spell",
            &[
                BOLT, ELVES, SERRA, COUNTER, RITUAL, SOL, GOYF, JACE, CHARM, BEARS,
            ],
        ),
        (
            "is:permanent",
            &[ELVES, SERRA, SOL, GOYF, JACE, ISLAND, BEARS],
        ),
        ("is:vanilla", &[BEARS]),
        ("is:reprint", &[BOLT]),
        ("is:promo", &[]),
        ("is:digital", &[]),
        ("is:fullart", &[]),
        ("has:watermark", &[CHARM]),
        ("-has:watermark t:instant", &[BOLT, COUNTER, RITUAL]),
        ("has:flavor", &[]),
    ])
    .await;
}

#[tokio::test]
async fn negation_boolean_logic_and_grouping() {
    check_table(&[
        ("-c:r t:instant", &[COUNTER, RITUAL]),
        ("t:instant -c:r", &[COUNTER, RITUAL]),
        ("-t:creature -t:instant", &[SOL, JACE, ISLAND]),
        ("t:angel or t:bear", &[SERRA, BEARS]),
        ("t:angel OR t:bear", &[SERRA, BEARS]),
        ("t:instant and c:b", &[RITUAL]),
        ("(c:r or c:u) t:instant", &[BOLT, COUNTER, CHARM]),
        ("t:instant (c:r or c:u)", &[BOLT, COUNTER, CHARM]),
        (
            "-(t:creature or t:land)",
            &[BOLT, COUNTER, RITUAL, SOL, JACE, CHARM],
        ),
        ("((t:angel))", &[SERRA]),
        ("(t:angel or (t:elf and pow=1))", &[SERRA, ELVES]),
        ("-(-c:g) t:creature", &[ELVES, GOYF, BEARS]),
        // no `-pow>=2` row: upstream does not negate a bare comparison
        // (probed: all four fixture creatures come back), so it is no
        // documented contract either way
        // implicit AND of two different filters
        ("c:g cmc=2", &[GOYF, BEARS]),
    ])
    .await;
}

#[tokio::test]
async fn bare_words_match_names() {
    check_table(&[("\"lightning bolt\"", &[BOLT]), ("Lightning", &[BOLT])]).await;
}

/// Memberships come from the committed SYNTHETIC tag graph
/// (`fixtures/syntax/oracle-tags.jsonl`), not real Tagger data: e.g. real
/// `ramp` also tags Dark Ritual, and `cycle-a`/`cycle-b` are invented.
/// What is tested is otag resolution (hierarchy, aliases, normalisation).
#[tokio::test]
async fn oracle_tags_resolve_hierarchy_and_aliases() {
    check_table(&[
        ("otag:burn", &[BOLT, CHARM]),
        // parent tag = union of its children
        ("otag:removal", &[BOLT, CHARM]),
        ("otag:ramp", &[ELVES, SOL]),
        ("otag:mana-dork", &[ELVES]),
        // spaces/underscores normalise to hyphens
        ("otag:mana_rock", &[SOL]),
        ("otag:\"mana rock\"", &[SOL]),
        ("oracletag:ritual", &[RITUAL]),
        ("function:ritual", &[RITUAL]),
        // alias lookup
        ("otag:burn-spell", &[BOLT, CHARM]),
        ("otag:hard-counter", &[COUNTER]),
        // mutual parent/child cycle terminates
        ("otag:cycle-a", &[BEARS]),
        ("otag:cycle-b", &[BEARS]),
        // combined with other filters and negation
        ("otag:burn c=r", &[BOLT]),
        ("otag:ramp -t:creature", &[SOL]),
        ("otag:burn or otag:ritual", &[BOLT, RITUAL, CHARM]),
    ])
    .await;
}

#[tokio::test]
async fn sort_orders_and_direction() {
    // primary key only: ties (same mv / rarity / date) may come in any order
    let cases: &[(Params, Groups)] = &[
        (
            &[("q", "t:instant")],
            &[&[CHARM], &[COUNTER], &[RITUAL], &[BOLT]],
        ),
        (
            &[("q", "t:instant"), ("dir", "desc")],
            &[&[BOLT], &[RITUAL], &[COUNTER], &[CHARM]],
        ),
        (
            &[("q", "t:instant"), ("order", "cmc")],
            &[&[RITUAL, BOLT], &[CHARM, COUNTER]],
        ),
        (
            &[("q", "t:instant"), ("order", "cmc"), ("dir", "desc")],
            &[&[CHARM, COUNTER], &[RITUAL, BOLT]],
        ),
        (
            &[("q", "t:creature"), ("order", "cmc")],
            &[&[ELVES], &[BEARS, GOYF], &[SERRA]],
        ),
        // released: newest first
        (
            &[("q", "t:creature"), ("order", "released")],
            &[&[ELVES], &[GOYF], &[BEARS, SERRA]],
        ),
        // rarity: mythic first (upstream default direction, probed)
        (
            &[("q", "cmc>=2"), ("order", "rarity")],
            &[&[JACE], &[GOYF], &[SERRA, COUNTER, CHARM], &[BEARS]],
        ),
        // set: set code, then collector number
        (
            &[("q", "s:3ed"), ("order", "set")],
            &[&[SERRA], &[COUNTER], &[RITUAL], &[BEARS], &[SOL], &[ISLAND]],
        ),
        // unknown order is ignored (upstream: 200 in default order, probed)
        (
            &[("q", "t:instant"), ("order", "bogus")],
            &[&[CHARM], &[COUNTER], &[RITUAL], &[BOLT]],
        ),
    ];
    let mut bad = Vec::new();
    for (params, groups) in cases {
        let (st, v) = search_params(params).await;
        assert_eq!(st, 200, "{params:?}");
        if let Err(e) = grouped(&names(&v), groups) {
            bad.push(format!("{params:?}: {e}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// docs/syntax: "Change how results are sorted with order:cmc, ...".
#[tokio::test]
async fn order_keyword_inside_query_sorts() {
    let cases: [(&str, &[&[&str]]); 2] = [
        ("t:instant order:cmc", &[&[RITUAL, BOLT], &[CHARM, COUNTER]]),
        (
            "t:instant direction:desc",
            &[&[BOLT], &[RITUAL], &[COUNTER], &[CHARM]],
        ),
    ];
    let mut bad = Vec::new();
    for (q, groups) in cases {
        if let Err(e) = grouped(&ok_names(q).await, groups) {
            bad.push(format!("{q:?}: {e}"));
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[tokio::test]
async fn display_keywords_never_filter() {
    // presentation keys: same result set
    for q in [
        "t:instant order:cmc",
        "t:instant dir:desc",
        "t:instant prefer:oldest",
        "t:instant display:grid",
    ] {
        let mut got = ok_names(q).await;
        got.sort();
        assert_eq!(got, sorted(&[BOLT, COUNTER, RITUAL, CHARM]), "{q}");
    }
}

#[tokio::test]
async fn unique_modes() {
    // default unique:cards = one row per oracle; which printing represents
    // it is not part of the contract
    let (_, v) = search("!\"Lightning Bolt\"").await;
    assert_eq!(v["total_cards"], 1);
    assert!(["lea", "m10", "2xm"].contains(&v["data"][0]["set"].as_str().unwrap()));
    let (_, v) = search("!\"Lightning Bolt\" unique:cards").await;
    assert_eq!(v["total_cards"], 1);

    let (_, v) = search("!\"Lightning Bolt\" unique:prints").await;
    assert_eq!(v["total_cards"], 3);
    let mut sets = sets_of(&v);
    sets.sort_unstable();
    assert_eq!(sets, ["2xm", "lea", "m10"]);

    // printings sort by the requested order too
    let (_, v) = search_params(&[
        ("q", "!\"Lightning Bolt\" unique:prints"),
        ("order", "released"),
    ])
    .await;
    assert_eq!(sets_of(&v), ["2xm", "m10", "lea"]);
    let (_, v) =
        search_params(&[("q", "!\"Lightning Bolt\" unique:prints"), ("order", "set")]).await;
    assert_eq!(sets_of(&v), ["2xm", "lea", "m10"]);

    // unique:art = one per illustration: lea and m10 share one, 2xm has its
    // own, so the answer is 2xm plus exactly one of lea/m10
    let (_, v) = search("!\"Lightning Bolt\" unique:art").await;
    assert_eq!(v["total_cards"], 2);
    let mut sets = sets_of(&v);
    sets.sort_unstable();
    assert_eq!(sets.len(), 2, "{v}");
    assert_eq!(sets[0], "2xm", "{v}");
    assert!(sets[1] == "lea" || sets[1] == "m10", "{v}");

    // the printing that matched the filter is the one returned
    let (_, v) = search("usd>100 t:instant").await;
    assert_eq!(v["data"][0]["set"], "lea");
    let (_, v) = search("artist:moeller").await;
    assert_eq!(v["data"][0]["set"], "2xm");

    // unique:prints over a set-wide query counts every printing
    let (_, v) = search("t:instant unique:prints").await;
    assert_eq!(v["total_cards"], 6);
}

/// Scryfall answers zero matches with 404 `not_found` and a page past the
/// end with 422 (probed: `!lightning`, `!"Grizzly Bears"&page=9`).
#[tokio::test]
async fn search_status_codes_match_scryfall() {
    let mut bad = Vec::new();
    let (st, v) = scryfall_search_params(&[("q", "!lightning")]).await;
    if (st, v["code"].as_str()) != (404, Some("not_found")) {
        bad.push(format!("no match: {st} {v}"));
    }
    let (st, v) = scryfall_search_params(&[("q", "t:creature"), ("page", "9")]).await;
    if st != 422 {
        bad.push(format!("past end: {st} {v}"));
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

/// Upstream answers each of these, alone, with 400 `bad_request` "All of
/// your terms were ignored." (probed); with a surviving term the bad one is
/// dropped.
#[tokio::test]
async fn invalid_terms_are_dropped_and_all_dropped_is_400() {
    for q in [
        "is:legendary",
        "kw:draw",
        "frame:acorn",
        "f:competit",
        "id:zz",
        "lang:hans",
        "has:variations",
        "released:>2020-01-01",
        "r:legendaryish",
    ] {
        let (st, v) = search(q).await;
        all_ignored(q, st, &v).unwrap();
    }
    for q in [
        "is:legendary t:planeswalker",
        "kw:draw t:planeswalker",
        "frame:acorn t:planeswalker",
        "released:>2020-01-01 t:planeswalker",
        "t:planeswalker or has:variations",
    ] {
        assert_eq!(ok_names(q).await, [JACE], "{q}");
    }
}

/// Same upstream rule, terms the engine answers 200 + warning instead.
#[tokio::test]
async fn sole_unsupported_values_are_400() {
    let mut bad = Vec::new();
    for q in [
        "has:bogus",
        "f:custom",
        "banned:vk",
        "new:bogus",
        "tag:burn",
    ] {
        let (st, v) = search(q).await;
        if let Err(e) = all_ignored(q, st, &v) {
            bad.push(e);
        }
    }
    assert!(bad.is_empty(), "{}", bad.join("\n"));
}

#[tokio::test]
async fn default_pool_hides_extras_until_asked() {
    // tokens and other extras stay out unless asked for (include:extras)
    // or targeted directly (is:token, t:token, a token set); upstream
    // `t:goblin` lists no tokens, `s:tm10` lists them (probed)
    check_table(&[
        ("c:r", &[BOLT, CHARM]),
        ("t:goblin", &[]),
        ("c:r include:extras", &[BOLT, CHARM, GOBLIN]),
        ("t:goblin include:extras", &[GOBLIN]),
        ("is:token", &[GOBLIN]),
        ("t:token", &[GOBLIN]),
        ("s:tm10", &[GOBLIN]),
    ])
    .await;
}

#[tokio::test]
async fn card_lookup_by_id() {
    // Scryfall-compatible /cards/{id}
    let (st, v) = card_at("/cards/", "10000000-0000-4000-8000-000000000002").await;
    assert_eq!(st, 200);
    assert_eq!(
        (v["name"].as_str(), v["set"].as_str()),
        (Some(BOLT), Some("m10"))
    );
    let (st, v) = card_at("/cards/", "10000000-0000-4000-8000-0000000000ff").await;
    assert_eq!(st, 404, "{v}");
}

/// docs/api /cards/collection: up to 75 identifiers; unmatched ones come
/// back in `not_found`; more than 75 is a 400.
#[tokio::test]
async fn collection_resolves_identifiers_and_caps_75() {
    let (st, v) = collection(json!({"identifiers": [
        {"id": "10000000-0000-4000-8000-000000000003"},
        {"set": "3ed", "collector_number": "40"},
        {"name": "Sol Ring"},
        {"name": "No Such Card"}
    ]}))
    .await;
    assert_eq!(st, 200);
    assert_eq!(names(&v), [BOLT, SERRA, SOL]);
    assert_eq!(v["data"][0]["set"], "2xm");
    assert_eq!(v["not_found"], json!([{"name": "No Such Card"}]));

    // both sides of the documented limit
    let ids = |n: usize| -> Vec<Value> { (0..n).map(|_| json!({"name": "Island"})).collect() };
    let (st, v) = collection(json!({ "identifiers": ids(75) })).await;
    assert_eq!(st, 200, "75 identifiers are allowed: {v}");
    let (st, v) = collection(json!({ "identifiers": ids(76) })).await;
    assert_eq!(st, 400, "{v}");
}

// ---------------------------------------------------- portal extensions

/// Behaviour the local engine documents in `local-scryfall/README.md` on
/// top of Scryfall. Upstream answers these differently; they are local
/// contracts the Scrybox UI may rely on, not parity claims.
mod portal_extensions {
    use super::*;

    /// README "Query syntax": `is:` also takes creature, planeswalker,
    /// multicolored, colorless (upstream: 400, unsupported).
    #[tokio::test]
    async fn extra_is_values() {
        check_table(&[
            ("is:multicolored", &[CHARM]),
            ("is:colorless", &[SOL, ISLAND]),
            ("is:creature", &[ELVES, SERRA, GOYF, BEARS]),
            ("is:planeswalker", &[JACE]),
        ])
        .await;
    }

    /// README "Query syntax": `and` / `or` / `not` (upstream has no unary
    /// `not`).
    #[tokio::test]
    async fn unary_not() {
        check_table(&[("not c:r t:instant", &[COUNTER, RITUAL])]).await;
    }

    /// README "Query syntax": free text uses a token index over
    /// name/type/oracle, so a phrase that misses every name still finds
    /// rules text (upstream matches names only).
    #[tokio::test]
    async fn free_text_reaches_rules_text() {
        check_table(&[
            ("\"deals 3 damage\"", &[BOLT]),
            ("\"target spell\"", &[COUNTER]),
        ])
        .await;
    }

    /// README "Query syntax": `n:` is a name key (upstream: `name:`).
    #[tokio::test]
    async fn n_is_a_name_key() {
        check_table(&[("n:bolt", &[BOLT]), ("n:/^s/", &[SERRA, SOL])]).await;
    }

    /// Follow a `next_page` link exactly as a client would: it must point
    /// at the requesting host, and its own path + query are sent unchanged.
    async fn follow(link: &str) -> (u16, Value) {
        let uri: axum::http::Uri = link.parse().unwrap();
        assert_eq!(
            uri.authority().map(axum::http::uri::Authority::as_str),
            Some("lsf.test"),
            "{link}"
        );
        let pq = uri.path_and_query().unwrap().as_str();
        support::http("GET", pq, None).await
    }

    /// README "API contract": `limit`, `page` (1-based) or `offset`, and a
    /// Scryfall-shaped envelope whose `next_page` link keeps paging. (Upstream
    /// pages are fixed at 175 and ignore `limit`/`offset`.)
    #[tokio::test]
    async fn paging_with_limit_page_and_offset() {
        let (st, v) = search_params(&[("q", "t:creature"), ("limit", "2")]).await;
        assert_eq!(st, 200);
        assert_eq!(names(&v), [BEARS, ELVES]);
        assert_eq!(v["total_cards"], 4);
        assert_eq!(v["has_more"], true);
        assert_eq!(v["object"], "list");
        let (st, v) = follow(v["next_page"].as_str().unwrap()).await;
        assert_eq!(st, 200);
        assert_eq!(names(&v), [SERRA, GOYF]);
        assert_eq!(v["has_more"], false);
        assert!(v["next_page"].is_null());

        // offset in, offset link out (api.rs search_page_links)
        let (_, v) = search_params(&[("q", "t:creature"), ("limit", "2"), ("offset", "1")]).await;
        assert_eq!(names(&v), [ELVES, SERRA]);
        assert_eq!(v["has_more"], true);
        let (st, v) = follow(v["next_page"].as_str().unwrap()).await;
        assert_eq!(st, 200);
        assert_eq!(names(&v), [GOYF]);
        assert_eq!(v["has_more"], false);
    }

    /// README: otag answers from the shipped oracle-tag data and warns when
    /// it cannot. Unknown slugs (and the illustration-type row the loader
    /// skips) answer 0 with a warning, where upstream answers a bare 404; a
    /// known slug whose only card is outside the pool answers 0 silently.
    #[tokio::test]
    async fn otag_misses_warn() {
        // match sets via match_names (200 list or Scryfall 404 not_found);
        // the warning is the local contract, read from either body
        let q = "otag:ghost-oracle";
        let (st, v) = search(q).await;
        assert!(match_names(q, st, &v).is_empty(), "{v}");
        assert!(warnings(&v).is_empty(), "{v}");
        for q in ["otag:nope", "otag:squirrel"] {
            let (st, v) = search(q).await;
            assert!(match_names(q, st, &v).is_empty(), "{q}: {v}");
            let w = warnings(&v).join("|");
            assert!(w.contains("otag"), "{q}: {w}");
        }
    }

    /// Offline limit: no Tagger illustration data ships (the README's
    /// supported keys have no atag/art), so art tags match nothing and
    /// warn instead of silently, and never act as an artist alias.
    /// Upstream answers `art:squirrel` with real cards.
    #[tokio::test]
    async fn art_tags_unsupported_offline() {
        for q in [
            "atag:squirrel",
            "art:squirrel",
            "arttag:squirrel",
            "atag:poole",
        ] {
            let (st, v) = search(q).await;
            assert!(match_names(q, st, &v).is_empty(), "{q}: {v}");
            assert!(!warnings(&v).is_empty(), "{q}: {v}");
        }
    }

    #[tokio::test]
    async fn search_and_card_serve_the_same_prices_for_each_printing() {
        let target = "/api/search?q=%21%22Lightning%20Bolt%22%20unique%3Aprints";
        let (status, page) = support::http("GET", target, None).await;
        assert_eq!(status, 200);
        let cards = page["data"].as_array().unwrap();
        assert_eq!(cards.len(), 3);
        for (set, usd) in [("lea", "300.00"), ("m10", "1.50"), ("2xm", "2.00")] {
            let card = cards.iter().find(|c| c["set"] == set).unwrap();
            assert_eq!(card["prices"]["usd"], usd, "{set}");
            let id = card["id"].as_str().unwrap();
            let (status, detail) = support::card_at("/api/card/", id).await;
            assert_eq!(status, 200);
            assert_eq!(&detail, card, "{set}");
        }
    }

    /// README "GET /api/card/{id}": by uuid, `set/collector` (`lea/1`) or
    /// exact name; 404 with `details` otherwise.
    #[tokio::test]
    async fn api_card_lookup_forms() {
        let (st, v) = card_at("/api/card/", "lea/161").await;
        assert_eq!(st, 200);
        assert_eq!(v["id"], "10000000-0000-4000-8000-000000000001");
        let (st, v) = card_at("/api/card/", "serra angel").await;
        assert_eq!((st, v["name"].as_str()), (200, Some(SERRA)));
        let (st, v) = card_at("/api/card/", "not-a-card").await;
        assert_eq!(st, 404);
        assert!(v["details"].as_str().unwrap().contains("not-a-card"), "{v}");
    }

    /// README "GET /api/suggest": prefix-matched, reprint-deduped names
    /// with a small image, plus query-token completions.
    #[tokio::test]
    async fn suggest_prefix_tokens_and_limit() {
        let (st, v) = suggest(&[("q", "Li")]).await;
        assert_eq!(st, 200);
        let n: Vec<&str> = v["suggestions"]
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["name"].as_str().unwrap())
            .collect();
        assert_eq!(n, [BOLT], "three Bolt printings collapse to one entry");
        assert!(v["suggestions"][0]["image_small"]
            .as_str()
            .unwrap()
            .contains("/small/"));

        let (_, v) = suggest(&[("q", "s"), ("limit", "1")]).await;
        let s = v["suggestions"].as_array().unwrap();
        assert_eq!(s.len(), 1);
        assert!(
            [SERRA, SOL].contains(&s[0]["name"].as_str().unwrap()),
            "{v}"
        );

        let (_, v) = suggest(&[("q", "is:cr")]).await;
        assert!(
            v["tokens"]
                .as_array()
                .unwrap()
                .contains(&json!("is:creature")),
            "{v}"
        );
    }
}

// ------------------------------------------------- strict Scrybox parser

/// The strict Scrybox-dialect parser rejects malformed input and its error
/// names the problem (the UI shows it). Wording is not the contract; the
/// category word is.
#[test]
fn strict_parser_errors_name_the_problem() {
    use local_scryfall::query::parse_syntax;
    for (bad, needle) in [
        ("", "empty"),
        ("(a", "parenthes"),
        ("a)", "parenthes"),
        ("()", "empty"),
        ("\"x", "quot"),
        ("/x", "regular expression"),
        ("t:", "value"),
        ("a and", "and"),
        ("- a", "negate"),
        ("!", "name"),
    ] {
        let e = parse_syntax(bad).unwrap_err();
        assert!(e.0.to_lowercase().contains(needle), "{bad:?}: {:?}", e.0);
    }
}
