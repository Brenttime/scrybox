//! Scryfall-syntax behaviour contracts for the local engine, table-driven
//! per operator/keyword (syntax per scryfall.com/docs/syntax). Every
//! expected result is reasoned from the fixture table in `support/mod.rs`;
//! default search answers one printing per oracle, sorted by name.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy)"
)]

mod support;

use serde_json::json;
use support::{card, collection, names, ok_names, search, search_params, suggest, warnings};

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

/// Every oracle in the fixture, name order.
const ALL: [&str; 11] = [
    CHARM, COUNTER, RITUAL, BEARS, ISLAND, JACE, BOLT, ELVES, SERRA, SOL, GOYF,
];

/// Expected set in the engine's default (name) order.
fn sorted(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|s| (*s).to_string()).collect();
    v.sort_by_key(|s| s.to_lowercase());
    v
}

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
        // identity: ci: = subset (colourless identity included)
        ("ci:g", &[ELVES, GOYF, BEARS, SOL]),
        ("ci:u", &[COUNTER, JACE, ISLAND, SOL]),
        ("ci>=rw", &[CHARM]),
        ("ci=u", &[COUNTER, JACE, ISLAND]),
        ("id:c", &[SOL]),
        ("id:u", &[COUNTER, JACE, ISLAND, SOL]),
        // count form: c:N
        ("c:2", &[CHARM]),
        ("ci=0", &[SOL]),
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
        ("t:/^creature\\s—\\s[eb]/", &[ELVES, BEARS]),
        ("o:\"counter target\"", &[COUNTER]),
        ("o:damage", &[BOLT, CHARM]),
        ("oracle:indestructible", &[CHARM]),
        // ~ = this card's name
        ("o:\"~ deals\"", &[BOLT, CHARM]),
        ("o:/add\\s\\{[bc]\\}/", &[RITUAL, SOL]),
        ("name:bolt", &[BOLT]),
        ("n:/^s/", &[SERRA, SOL]),
        ("!\"Lightning Bolt\"", &[BOLT]),
        ("!\"lightning bolt\"", &[BOLT]),
        ("!lightning", &[]),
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
        ("tou<2", &[ELVES]),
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
        ("is:multicolored", &[CHARM]),
        ("is:colorless", &[SOL, ISLAND]),
        ("is:creature", &[ELVES, SERRA, GOYF, BEARS]),
        ("is:planeswalker", &[JACE]),
        ("is:land", &[ISLAND]),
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
        ("not c:r t:instant", &[COUNTER, RITUAL]),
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
        ("t:creature -pow>=2", &[ELVES, GOYF]),
        // implicit AND of two different filters
        ("c:g cmc=2", &[GOYF, BEARS]),
        // an empty conjunction behaves like no filter
        ("", &ALL),
    ])
    .await;
}

#[tokio::test]
async fn bare_words_and_phrases() {
    check_table(&[
        ("\"lightning bolt\"", &[BOLT]),
        ("Lightning", &[BOLT]),
        // documented legacy superset: a quoted phrase that misses every
        // name falls back to rules text
        ("\"deals 3 damage\"", &[BOLT]),
        ("\"target spell\"", &[COUNTER]),
    ])
    .await;
}

#[tokio::test]
async fn oracle_tags_resolve_hierarchy_aliases_and_misses() {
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

    // tag whose only oracle is not in the pool: known slug, no warning, 0
    let (st, v) = search("otag:ghost-oracle").await;
    assert_eq!((st, v["total_cards"].as_u64()), (200, Some(0)));
    assert!(warnings(&v).is_empty(), "{v}");

    // unknown slug, and the illustration-type `squirrel` row is not an otag
    for q in ["otag:nope", "otag:squirrel"] {
        let (st, v) = search(q).await;
        assert_eq!(st, 200, "{q}");
        assert_eq!(v["total_cards"], 0, "{q}");
        let w = warnings(&v).join("|");
        assert!(w.contains("unknown otag"), "{q}: {w}");
        assert!(w.contains("never falls back to text search"), "{q}: {w}");
    }
}

#[tokio::test]
async fn art_and_card_tags_warn_and_return_nothing() {
    for q in ["atag:squirrel", "art:squirrel", "arttag:squirrel"] {
        let (st, v) = search(q).await;
        assert_eq!(st, 200, "{q}");
        assert_eq!(v["total_cards"], 0, "{q}");
        let w = warnings(&v).join("|");
        assert!(w.contains("illustration tags"), "{q}: {w}");
        assert!(w.contains("artist:"), "{q} must point at artist: {w}");
    }
    // atag is never an artist alias: Mark Poole cards stay out
    let (_, v) = search("atag:poole").await;
    assert_eq!(v["total_cards"], 0);

    let (st, v) = search("tag:burn").await;
    assert_eq!((st, v["total_cards"].as_u64()), (200, Some(0)));
    assert!(warnings(&v).join("|").contains("otag:"), "{v}");
}

#[tokio::test]
async fn sort_orders_and_direction() {
    let cases: &[(&[(&str, &str)], &[&str])] = &[
        // name asc (default)
        (&[("q", "t:instant")], &[CHARM, COUNTER, RITUAL, BOLT]),
        (
            &[("q", "t:instant"), ("dir", "desc")],
            &[BOLT, RITUAL, COUNTER, CHARM],
        ),
        // cmc then name
        (
            &[("q", "t:instant"), ("order", "cmc")],
            &[RITUAL, BOLT, CHARM, COUNTER],
        ),
        (
            &[("q", "t:instant"), ("order", "cmc"), ("dir", "desc")],
            &[COUNTER, CHARM, BOLT, RITUAL],
        ),
        (
            &[("q", "t:creature"), ("order", "mv")],
            &[ELVES, BEARS, GOYF, SERRA],
        ),
        // released: newest first, name tiebreak
        (
            &[("q", "t:creature"), ("order", "released")],
            &[ELVES, GOYF, BEARS, SERRA],
        ),
        // rarity: mythic > rare > uncommon > common, then set code, then cn
        (
            &[("q", "cmc>=2"), ("order", "rarity")],
            &[JACE, GOYF, SERRA, COUNTER, CHARM, BEARS],
        ),
        // set: set code then collector number (numeric)
        (
            &[("q", "s:3ed"), ("order", "set")],
            &[SERRA, COUNTER, RITUAL, BEARS, SOL, ISLAND],
        ),
        // unknown order falls back to name
        (
            &[("q", "t:instant"), ("order", "bogus")],
            &[CHARM, COUNTER, RITUAL, BOLT],
        ),
        // `sort` is an alias of `order`
        (
            &[("q", "t:instant"), ("sort", "cmc")],
            &[RITUAL, BOLT, CHARM, COUNTER],
        ),
    ];
    for (params, want) in cases {
        let (st, v) = search_params(params).await;
        assert_eq!(st, 200, "{params:?}");
        let want: Vec<String> = want.iter().map(|s| (*s).to_string()).collect();
        assert_eq!(names(&v), want, "{params:?}");
    }
}

#[tokio::test]
#[ignore = "bug #242: order:/direction: inside q are parsed as display-only and never sort"]
async fn order_keyword_inside_query_sorts() {
    let (_, v) = search("t:instant order:cmc").await;
    assert_eq!(names(&v), [RITUAL, BOLT, CHARM, COUNTER]);
    let (_, v) = search("t:instant direction:desc").await;
    assert_eq!(names(&v), [BOLT, RITUAL, COUNTER, CHARM]);
}

/// scryfall.com/docs/syntax: "c=2 is:bear — 'Bears' that are exactly two colors".
#[tokio::test]
#[ignore = "bug #240: c=N is read as a colour mask, not a colour count"]
async fn exact_colour_count_with_equals() {
    check_table(&[("c=2", &[CHARM])]).await;
}

/// scryfall.com/docs/regular-expressions: whitespace inside /.../ is
/// significant and `(a|b)` groups are supported (upstream answers these).
#[tokio::test]
#[ignore = "bug #241: the Scryfall-dialect lexer splits /regex/ values on spaces"]
async fn regex_values_may_contain_spaces() {
    check_table(&[
        ("t:/^creature — (elf|bear)/", &[ELVES, BEARS]),
        ("o:/add \\{[bc]\\}/", &[RITUAL, SOL]),
        // a group without spaces: the lexer still opens a paren group
        ("t:/^creature\\s—\\s(elf|bear)/", &[ELVES, BEARS]),
    ])
    .await;
}

#[tokio::test]
async fn display_keywords_never_filter() {
    // order:/dir:/prefer:/display: are presentation keys: same result set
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
    // default: one row per oracle; representative is the first printing in
    // (name, set code, cn) order -> 2xm sorts before lea and m10
    let (_, v) = search("!\"Lightning Bolt\"").await;
    assert_eq!(v["total_cards"], 1);
    assert_eq!(v["data"][0]["set"], "2xm");

    let (_, v) = search("!\"Lightning Bolt\" unique:prints").await;
    assert_eq!(v["total_cards"], 3);
    let mut sets: Vec<&str> = v["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["set"].as_str().unwrap())
        .collect();
    sets.sort_unstable();
    assert_eq!(sets, ["2xm", "lea", "m10"]);

    // printings sort by the requested order too
    let sets_of = |v: &serde_json::Value| -> Vec<String> {
        v["data"]
            .as_array()
            .unwrap()
            .iter()
            .map(|c| c["set"].as_str().unwrap().to_string())
            .collect()
    };
    let (_, v) = search_params(&[
        ("q", "!\"Lightning Bolt\" unique:prints"),
        ("order", "released"),
    ])
    .await;
    assert_eq!(sets_of(&v), ["2xm", "m10", "lea"]);
    let (_, v) =
        search_params(&[("q", "!\"Lightning Bolt\" unique:prints"), ("order", "set")]).await;
    assert_eq!(sets_of(&v), ["2xm", "lea", "m10"]);

    // unique:art = one per (oracle, illustration): lea+m10 share art
    let (_, v) = search("!\"Lightning Bolt\" unique:art").await;
    assert_eq!(v["total_cards"], 2);
    assert_eq!(v["data"].as_array().unwrap().len(), 2);

    // explicit unique:cards is the default
    let (_, v) = search("!\"Lightning Bolt\" unique:cards").await;
    assert_eq!(v["total_cards"], 1);

    // the printing that matched the filter is the one returned
    let (_, v) = search("usd>100 t:instant").await;
    assert_eq!(v["data"][0]["set"], "lea");
    let (_, v) = search("artist:moeller").await;
    assert_eq!(v["data"][0]["set"], "2xm");

    // unique:prints over a set-wide query counts every printing
    let (_, v) = search("t:instant unique:prints").await;
    assert_eq!(v["total_cards"], 6);
}

#[tokio::test]
async fn pagination_envelope() {
    let (st, v) = search_params(&[("q", "t:creature"), ("limit", "2")]).await;
    assert_eq!(st, 200);
    assert_eq!(names(&v), [BEARS, ELVES]);
    assert_eq!(v["total_cards"], 4);
    assert_eq!(v["has_more"], true);
    assert_eq!(v["object"], "list");
    let next = v["next_page"].as_str().unwrap();
    assert!(next.contains("page=2"), "{next}");
    assert!(next.contains("q=t%3Acreature"), "{next}");

    let (_, v) = search_params(&[("q", "t:creature"), ("limit", "2"), ("page", "2")]).await;
    assert_eq!(names(&v), [SERRA, GOYF]);
    assert_eq!(v["has_more"], false);
    assert!(v["next_page"].is_null());

    // offset paging answers offset links
    let (_, v) = search_params(&[("q", "t:creature"), ("limit", "3"), ("offset", "1")]).await;
    assert_eq!(names(&v), [ELVES, SERRA, GOYF]);
    assert_eq!(v["has_more"], false);

    // past the end: empty page, totals intact
    let (_, v) = search_params(&[("q", "t:creature"), ("page", "9")]).await;
    assert_eq!(v["total_cards"], 4);
    assert!(v["data"].as_array().unwrap().is_empty());
}

#[tokio::test]
async fn invalid_terms_are_dropped_and_all_dropped_is_400() {
    // every term ignored -> Scryfall's 400 bad_request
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
        assert_eq!(st, 400, "{q}: {v}");
        assert_eq!(v["object"], "error", "{q}");
        assert_eq!(v["code"], "bad_request", "{q}");
        assert_eq!(v["details"], "All of your terms were ignored.", "{q}");
        assert_eq!(v["status_code"], 400, "{q}");
    }
    // with a surviving term the bad one is dropped: answer = the rest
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

#[tokio::test]
async fn unsupported_values_warn_with_zero_results() {
    for (q, needle) in [
        ("has:bogus", "unknown has: value 'bogus'"),
        ("f:custom", "unsupported format 'custom'"),
        ("banned:vk", "unknown format: vk"),
    ] {
        let (st, v) = search(q).await;
        assert_eq!(st, 200, "{q}");
        assert_eq!(v["total_cards"], 0, "{q}");
        assert!(warnings(&v).iter().any(|w| w.contains(needle)), "{q}: {v}");
    }
    // an unknown new: kind is reported (the term itself is not a filter)
    let (st, v) = search("new:bogus").await;
    assert_eq!(st, 200);
    assert!(
        warnings(&v)
            .iter()
            .any(|w| w == "unknown new: value 'bogus'"),
        "{v}"
    );
}

#[tokio::test]
async fn default_pool_hides_extras_until_asked() {
    // the Goblin token (layout token, token set) is outside the default
    // search pool (Scryfall: extras need include:extras or explicit targeting)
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
    let (_, v) = search("").await;
    assert_eq!(v["total_cards"], 11, "empty query = the 11 visible oracles");
}

#[test]
fn syntax_errors_from_strict_parser_carry_messages() {
    use local_scryfall::query::parse_syntax;
    for (bad, want) in [
        ("", "Empty query"),
        ("(a", "Unbalanced parenthesis"),
        ("a)", "Unbalanced parenthesis"),
        ("()", "Empty query or empty parenthesis group"),
        ("\"x", "Unterminated quoted phrase — close it with \""),
        ("/x", "Unterminated regular expression — close it with /"),
        ("t:", "Operator \"t:\" needs a value"),
        ("a and", "\"and\" needs a term on both sides"),
        ("- a", "\"-\" must negate a term"),
        ("!", "\"!\" needs a card name"),
    ] {
        let e = parse_syntax(bad).unwrap_err();
        assert_eq!(e.0, want, "{bad:?}");
    }
}

#[tokio::test]
async fn card_lookup_by_id_set_number_and_name() {
    let (st, v) = card("10000000-0000-4000-8000-000000000002").await;
    assert_eq!(st, 200);
    assert_eq!(
        (v["name"].as_str(), v["set"].as_str()),
        (Some(BOLT), Some("m10"))
    );

    let (st, v) = card("lea/161").await;
    assert_eq!(st, 200);
    assert_eq!(v["id"], "10000000-0000-4000-8000-000000000001");
    // trailing language segment ignored, set code case-insensitive
    let (_, v) = card("LEA/161/en").await;
    assert_eq!(v["set"], "lea");

    let (st, v) = card("serra angel").await;
    assert_eq!((st, v["name"].as_str()), (200, Some(SERRA)));

    let (st, v) = card("not-a-card").await;
    assert_eq!(st, 404);
    assert_eq!(v["details"], "card not found: not-a-card");
}

#[tokio::test]
async fn collection_resolves_identifiers_and_caps_75() {
    let (st, v) = collection(json!({"identifiers": [
        {"id": "10000000-0000-4000-8000-000000000003"},
        {"set": "3ed", "collector_number": "40"},
        {"name": "Sol Ring"},
        {"name": "No Such Card"},
        {"bogus": 1}
    ]}))
    .await;
    assert_eq!(st, 200);
    assert_eq!(names(&v), [BOLT, SERRA, SOL]);
    assert_eq!(v["data"][0]["set"], "2xm");
    assert_eq!(v["total_cards"], 3);
    assert_eq!(
        v["not_found"],
        json!([{"name": "No Such Card"}, {"bogus": 1}])
    );

    let many: Vec<_> = (0..76).map(|_| json!({"name": "Island"})).collect();
    let (st, v) = collection(json!({ "identifiers": many })).await;
    assert_eq!(st, 400);
    assert!(v.to_string().contains("75"), "{v}");

    let (st, v) = collection(json!({})).await;
    assert_eq!((st, v["total_cards"].as_u64()), (200, Some(0)));
}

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
    // reprints collapse to one entry
    assert_eq!(n, [BOLT]);
    assert!(v["suggestions"][0]["image_small"]
        .as_str()
        .unwrap()
        .contains("/small/"));

    let (_, v) = suggest(&[("q", "s"), ("limit", "1")]).await;
    assert_eq!(v["suggestions"].as_array().unwrap().len(), 1);
    assert_eq!(v["suggestions"][0]["name"], SERRA);

    // partial operator -> completions, excluding the exact token typed
    let (_, v) = suggest(&[("q", "is:cr")]).await;
    assert_eq!(v["tokens"], json!(["is:creature"]));

    let (_, v) = suggest(&[("q", "")]).await;
    assert_eq!(v, json!({"suggestions": [], "tokens": []}));
}
