#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Cmp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SubOp {
    Include, // contains all listed
    Subset,  // only listed (or fewer)
    Exact,   // exactly listed
    Exclude, // none of listed
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum NumField {
    Cmc,
    Power,
    Toughness,
    Loyalty,
    // parity additions
    Pt,      // p/t "either" semantics
    Defense, // battle defense
    Colors,  // number of colors (identity:true for id:)
    PriceUsd,
    PriceUsdFoil,
    PriceTix,
    PriceEur,
    PriceEurFoil,
    /// Parity w6a: etched-price market field — never present on the slimmed
    /// default dump; compared purely via the `all_cards` side index.
    PriceUsdEtched,
    Edhrec,
    Prints,
    Sets,
    PaperPrints,
    PaperSets,
    Artists,
    Illustrations,
    Year,
    Date,
    Cn,
}

/// Brace-spec token for `m:{…}{…}` literal-symbol search (wave-4). Upstream
/// m:{X} = cost CONTAINS that symbol after generic-pip normalization
/// ({N} = N × {1}); single coloured letters are pip requirements; anything
/// else (C, Y, Z, HW) is a literal printed symbol. Golden-fit against
/// gambit cache: m:{0}=32447 (any cost), m:{1}=27515 (generic>=1) …
/// m:{C}=28, m:{Y}=m:{Z}=m:{HW}=1 (test card), m:{K}=upstream 400.
#[derive(Debug, Clone)]
pub enum Mp {
    Lit(String),     // exact brace body present in mana cost
    Pip(u8),         // >=1 pure pip of this color
    GenericMin(u32), // normalized generic pips >= n ({N} semantics)
    AnyCost,         // card has a non-empty mana cost ({0} upstream quirk)
}

#[derive(Debug)]
pub enum Filter {
    ManaSyms(Vec<Mp>),
    Fatal400(String),
    /// Upstream does not reject the whole query for this — it drops the bad
    /// expression with a warning ("Invalid expression ... was ignored") and
    /// answers the REST of the query. Only when EVERY term is dropped does
    /// Scryfall return 400 "All of your terms were ignored." (probed live
    /// 2026-10-26: `kw:tap` alone -> 400, `k:flying t:instant` -> 200/3916
    /// i.e. plain `t:instant`). `prune_ignored()` implements the drop; the
    /// all-dropped case emits a \u{1}-sentinel warning for api.rs's 400 path.
    Ignored(String),
    Colors {
        mask: u8,
        op: SubOp,
        identity: bool,
    },
    Type(String),
    Oracle(String),
    Name(String),
    Mana(String),
    Artist(String),
    /// Parity w7 (borrow A2): bare `pow*`/`tou*` (power*/toughness*/p*) —
    /// upstream answers these as NAME-text wildcard searches: normalized
    /// (punctuation-folded) substring over name ∪ `flavor_name` ONLY (oracle
    /// text never). Validated: pow* 85/85 exact, tou* 94 vs 93.
    NameText(String),
    Cmp {
        field: NumField,
        op: Cmp,
        val: f32,
    },
    CmpRange {
        field: NumField,
        lo: f32,
        hi: f32,
    },
    /// cn: comparator (wave-4 golden-fit): upstream range ops compare the
    /// numeric part over PURE-digit printings only (suffixed prints like 12a
    /// / 116★ are NULL for </>/<=/>=), while = matches the collector-number
    /// string exactly (cn=12a -> 290 gold, cn=12 -> 12-only). Predicate runs
    /// per-print over GATED printings (oracle-exists after dedup): golden
    /// cn=1 449 / cn>1 33723 / cn>=1 33826 match only with print-gating.
    CnCmp {
        op: Cmp,
        num: u32,
        full: Option<String>,
    },
    Rarity(u8),
    Set(String),
    Format(usize),
    Keyword(String),
    Is(String),
    Layout(String),
    /// otag:<value> — oracle (card-behavior) tag from the tagger dump
    OracleTag(String),
    /// id:<value> — "card name abbreviation". Real semantics (reverse-engineered
    /// from live Scryfall full-set diffs, Oct 2026): matches iff the card's
    /// ORACLE-level `color_identity` ⊆ value letters (w/u/b/r/g); value "c"
    /// matches colorless identities only; a single digit 0-5 matches cards
    /// with exactly that many colours in their identity (id:0 == id:c).
    /// Case/order/dupes irrelevant. Any other value => Scryfall ignores the
    /// term entirely (400 "All of your terms were ignored") — we emit warning
    /// + 0 results.
    Id(String),
    /// tag:<value> — card-level tag; needs the live tagger API (offline: warning)
    CardTag(String),
    /// `art:/atag:/arttag:<value>` — Tagger illustration tags; dump not bundled
    /// offline (loud warning + 0 results, never text fallback — probed upstream
    /// to NOT be an artist: alias).
    ArtTag(String),
    /// include:<value> — Scryfall's visibility broadener. Neutral term for the
    /// evaluator; the api layer reads its presence to skip the default-search
    /// unique-card pool gate (include:extras / include:all).
    IncludeVal(String),
    /// unknown key -> treat value as free phrase
    Text(String),

    // ---- parity additions (Oct 2026 syntax-parity work) ----
    /// `unique:cards|prints|art` — dedup mode for `total_cards`/data
    Unique(u8), // 0=cards 1=prints 2=art
    /// `order:`/`sort:` inside `q` — result sort key (matches everything)
    Order(String),
    /// `direction:`/`dir:` inside `q` — true = descending (matches everything)
    Direction(bool),
    NameExact(String),
    /// regex name/oracle/type search (/.../ values): field 0=name 1=oracle 2=type
    Regex {
        field: u8,
        pat: String,
    },
    /// c:m / c:!m / c:c / c:gold / c:rainbow specials
    ColorSpecial {
        identity: bool,
        kind: u8,
    }, // 0=multicolor 1=colorless 2=rainbow
    /// multiset mana-cost containment (m:{G}{U}, m>3WU). reqs: (color-mask,count);
    /// gc = required generic (colorless pips); op=strictness.
    Mana2 {
        need: Vec<(u8, u8)>,
        gc: u8,
        op: Cmp,
    },
    /// exact symbol-presence: brace hybrid/phyrexian/snow/X specs ({2/G}, {R/P},
    /// {G/U}, {S}, {X}) — Scryfall matches the literal symbol in the cost.
    ManaExact {
        syms: Vec<String>,
        need_x: bool,
    },
    /// exact coloured multiset cover + explicit generic digit with op
    /// (m:2WW, m:{2}{W}{W}, m>3WU); hybrids may cover either colour.
    ManaCover {
        need: Vec<(u8, u8)>,
        gc: u8,
        op: Cmp,
    },
    /// devotion:<syms|n> — (color-mask, need) per req; total for bare number.
    Devotion {
        reqs: Vec<(u8, u8)>,
        total: Option<u8>,
    },
    HasField(u8),
    InVal(String),
    SetType(String),
    Games(String),
    Lang(String),
    Block(String),
    Group(String),
    Banned(usize),
    Restricted(usize),
    Watermark(String),
    /// produces: bitmask of WUBRG | 32=colorless | 64=any
    Produces(u8),
    Parity(bool), // cmc even/odd
    NotVal(String),
    NewKind(u8),
    Released(Cmp, String),
    PriceExists(u8),
    CrossCmp {
        a: NumField,
        op: Cmp,
        b: NumField,
    },
    FlavorText(String),
    FullOracle(String),
    /// known key, value unsupported by our data: warn + empty result
    Warn0(String),
    /// printing index over a small enum-ish field: 0=border 1=frame 2=stamp
    /// 3=`frame_effects` 4=`promo_type`
    InField {
        kind: u8,
        value: String,
    },
}

/// `HAS_*` indices for `Filter::HasField`
pub const HAS_WATERMARK: u8 = 0;
pub const HAS_INDICATOR: u8 = 1;
pub const HAS_FOIL: u8 = 2;
pub const HAS_ETCHED: u8 = 3;
pub const HAS_NONFOIL: u8 = 4;
pub const HAS_HIRES: u8 = 5;
pub const HAS_VIDEO: u8 = 6;
pub const HAS_BOOSTER: u8 = 7;
pub const HAS_SPOTLIGHT: u8 = 8;
pub const HAS_TEXT: u8 = 9;
pub const HAS_FLAVOR: u8 = 10;
pub const HAS_ALCHEMY: u8 = 11;
pub const HAS_REPRINT: u8 = 12;
pub const HAS_UNIQUE: u8 = 13;
pub const HAS_ARTIST: u8 = 14;
pub const HAS_PROMO: u8 = 15;
pub const HAS_ARTSERIES: u8 = 16;
pub const HAS_TEXTLESS: u8 = 17;
pub const HAS_FULLART: u8 = 18;
pub const HAS_EXTART: u8 = 19;

#[derive(Debug)]
pub enum Node {
    All,
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
    Text(String),
    /// Bare word left over after the tokenizer split `keyword:A B` (the
    /// keyword: term was dropped as unknown). Upstream answers these residuals
    /// with a STRICT name-substring search — no prefix/fuzzy/apostrophe
    /// guessing (golden: 'gigas' = 2, upstream; fuzzy union = 183).
    TextKw(String),
    Phrase(String),
    Filter(Filter),
    /// Surface atom — produced ONLY by [`parse_syntax`] (the Scrybox
    /// dialect), never by the search parse. Carries the term exactly as
    /// typed (operator / comparator / value split) so callers can run their
    /// own AST transforms instead of re-parsing the query text.
    Atom(Atom),
}

/// Surface grammar dialect. `Scryfall` is the engine's own lenient search
/// grammar (unchanged behaviour); `Scrybox` is the strict front-end grammar
/// Scrybox exposes to users (JS whitespace, `\"` escapes, `/regex/`
/// literals, quotes only at term starts, hard syntax errors).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dialect {
    Scryfall,
    Scrybox,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SyntaxError(pub String);

/// One surface term of the Scrybox dialect.
#[derive(Debug, Clone, PartialEq)]
#[expect(
    clippy::struct_excessive_bools,
    reason = "POD flags; matched by query/parse.rs"
)]
pub struct Atom {
    /// leading `-`
    pub neg: bool,
    /// `!name` exact-name term
    pub exact: bool,
    /// lowercased operator keyword (`t`, `otag`, …); None = bare name term
    pub key: Option<String>,
    /// comparator (`:`, `=`, `!=`, `<`, `<=`, `>`, `>=`); empty for names
    pub cmp: String,
    /// value: quotes stripped + `\"` unescaped; regex body without slashes
    pub value: String,
    pub quoted: bool,
    pub regex: bool,
}
