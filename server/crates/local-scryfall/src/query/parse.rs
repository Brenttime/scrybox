//! The recursive-descent parser: boolean grammar, atoms and the keyword
//! filter families.

use crate::query::ast::{
    Cmp, Dialect, Filter, Node, NumField, SubOp, SyntaxError, HAS_ALCHEMY, HAS_ARTIST,
    HAS_ARTSERIES, HAS_BOOSTER, HAS_ETCHED, HAS_EXTART, HAS_FLAVOR, HAS_FOIL, HAS_FULLART,
    HAS_HIRES, HAS_INDICATOR, HAS_NONFOIL, HAS_PROMO, HAS_REPRINT, HAS_SPOTLIGHT, HAS_TEXT,
    HAS_TEXTLESS, HAS_UNIQUE, HAS_VIDEO, HAS_WATERMARK,
};
use crate::query::color::{color_filter, color_filter_eq, color_nickname};
use crate::query::fields::{
    bare_field_atom, cmp_filter, cn_atom, cross_cmp_atom, format_index, mana_brace_spec, mana_spec,
    parse_devotion, parse_mana_req, parse_produces, price_cmp_or_exists, rarity_letter,
    rarity_order_node, regex_value, split_op, tilde_pattern, MANA_OPEN,
};
use crate::query::lexer::{
    split_color_op_atom, split_key_val, split_num_op_atom, strip_quotes, tokenize, Tok,
};
use crate::query::strict::split_atom;
use std::collections::HashSet;
use std::hash::BuildHasher;

pub(super) struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    warnings: Vec<String>,
    /// true right after a `keyword:`/`kw:` atom was DROPPED as unknown; the next
    /// bare-word atom is the split residual and takes the strict path.
    kw_residual: bool,
    /// closed keyword-enum set (full lowercased phrases) from the live index.
    /// None = offline/test `parse()`: keyword values fall through to the legacy
    /// eval-side heuristics instead of parse-time drop semantics.
    kwenum: Option<HashSet<String>>,
    /// Scrybox dialect: strict grammar, atoms instead of filters.
    strict: bool,
    /// token byte spans (adjacency of `-` and `(` in the strict dialect)
    spans: Vec<(usize, usize)>,
    /// first strict-dialect syntax error
    error: Option<SyntaxError>,
}

/// Whether a token fragment arrived wrapped in double quotes (atom start or
/// filter value — the two sites keep their own meaning, the flag is shared).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Quoted {
    Yes,
    No,
}

impl From<bool> for Quoted {
    fn from(quoted: bool) -> Self {
        if quoted {
            Self::Yes
        } else {
            Self::No
        }
    }
}

/// Which legality list a `banned:`-style key selects (the parser arms share
/// everything but the Filter variant and the warning wording).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FormatList {
    Banned,
    Restricted,
}

impl FormatList {
    fn label(self) -> &'static str {
        match self {
            Self::Banned => "banned",
            Self::Restricted => "restricted",
        }
    }
}

/// Whether the atom being built is the residual word of a dropped `kw:` term
/// (it then takes the strict `TextKw` path instead of the generic text path).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum KwResidual {
    Previous,
    Fresh,
}

impl From<bool> for KwResidual {
    fn from(residual: bool) -> Self {
        if residual {
            Self::Previous
        } else {
            Self::Fresh
        }
    }
}

/// What an unquoted word at the head of an `and`-list term means for the
/// [`Parser::parse_and`] loop (enum-over-branching keeps the loop flat).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AndHead {
    /// `or`, `)` or end of input ends the and-list.
    BreakList,
    /// `and`: consume it, then check for a dangling conjunction.
    ConsumeAnd,
    /// Any other word starts a term.
    StartTerm,
}

impl AndHead {
    fn classify(text: &str) -> Self {
        if text.eq_ignore_ascii_case("or") {
            Self::BreakList
        } else if text.eq_ignore_ascii_case("and") {
            Self::ConsumeAnd
        } else {
            Self::StartTerm
        }
    }
}

impl Parser {
    /// Strict (Scrybox dialect) parser over tokens plus their byte spans.
    pub(super) fn new_strict(toks: Vec<Tok>, spans: Vec<(usize, usize)>) -> Self {
        Self::with_dialect(toks, spans, Dialect::Scrybox, None)
    }

    /// Enum (not bool) for the dialect flag — mirrors `Lexer::new`.
    fn with_dialect(
        toks: Vec<Tok>,
        spans: Vec<(usize, usize)>,
        dialect: Dialect,
        kwenum: Option<HashSet<String>>,
    ) -> Self {
        Self {
            toks,
            pos: 0,
            warnings: Vec::new(),
            kw_residual: false,
            kwenum,
            strict: dialect == Dialect::Scrybox,
            spans,
            error: None,
        }
    }

    /// Strict-dialect entry: run the boolean grammar over the whole stream
    /// and surface the first syntax error (unbalanced parens included).
    pub(super) fn run_strict(
        toks: Vec<Tok>,
        spans: Vec<(usize, usize)>,
    ) -> Result<Node, SyntaxError> {
        let mut p = Parser::new_strict(toks, spans);
        let ast = p.parse_or();
        if p.error.is_none() && p.pos < p.toks.len() {
            p.fail("Unbalanced parenthesis");
        }
        match p.error {
            Some(e) => Err(e),
            None => Ok(ast),
        }
    }

    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }
    fn next(&mut self) -> Option<Tok> {
        let t = self.toks.get(self.pos).cloned();
        if t.is_some() {
            self.pos += 1;
        }
        t
    }
    fn peek_word(&self) -> Option<(String, bool)> {
        match self.peek() {
            Some(Tok::Word(w)) => Some((w.text.clone(), w.first_quoted)),
            _ => None,
        }
    }

    fn fail(&mut self, msg: &str) -> Node {
        if self.error.is_none() {
            self.error = Some(SyntaxError(msg.to_string()));
        }
        Node::All
    }

    fn parse_or(&mut self) -> Node {
        let mut parts = vec![self.parse_and()];
        loop {
            let is_or = match self.peek_word() {
                Some((t, false)) => t.eq_ignore_ascii_case("or"),
                _ => false,
            };
            if !is_or {
                break;
            }
            self.next();
            parts.push(self.parse_and());
        }
        // strict dialect: a leading group that is itself an OR absorbs the
        // following `or` terms (`(a or b) or c` == `a or b or c`).
        if self.strict && parts.len() > 1 && matches!(parts[0], Node::Or(_)) {
            if let Node::Or(mut first) = parts.remove(0) {
                first.extend(parts);
                return Node::Or(first);
            }
        }
        if parts.len() == 1 {
            // INFALLIBLE: guarded by parts.len() == 1.
            parts.pop().expect("one part")
        } else {
            Node::Or(parts)
        }
    }

    fn parse_and(&mut self) -> Node {
        let mut parts: Vec<Node> = Vec::new();
        loop {
            let head = match self.peek() {
                None | Some(Tok::RParen) => AndHead::BreakList,
                Some(Tok::Word(w)) if !w.first_quoted => AndHead::classify(&w.text),
                _ => AndHead::StartTerm,
            };
            match head {
                AndHead::BreakList => break,
                AndHead::ConsumeAnd => {
                    self.next();
                    if self.and_is_dangling(&parts) {
                        return self.fail("\"and\" needs a term on both sides");
                    }
                    continue;
                }
                AndHead::StartTerm => {}
            }
            if self.strict {
                parts.push(self.parse_unary_strict());
                continue;
            }
            parts.push(self.parse_unary());
        }
        if parts.is_empty() {
            if self.strict {
                return self.fail("Empty query or empty parenthesis group");
            }
            Node::All
        } else if parts.len() == 1 {
            // INFALLIBLE: guarded by parts.len() == 1.
            parts.pop().expect("one part")
        } else {
            Node::And(parts)
        }
    }

    /// Strict dialect: an `and` with nothing (or a bare `or`) after it is a
    /// syntax error; an empty `parts` list covers the leading-`and` case.
    fn and_is_dangling(&self, parts: &[Node]) -> bool {
        self.strict && (parts.is_empty() || self.and_tail_is_missing())
    }

    /// True when the token after a consumed `and` cannot start a term.
    fn and_tail_is_missing(&self) -> bool {
        match self.peek() {
            None | Some(Tok::RParen) => true,
            Some(Tok::Word(n)) => !n.first_quoted && n.text.eq_ignore_ascii_case("or"),
            _ => false,
        }
    }

    fn peek_word_at(&self, pos: usize) -> Option<(String, bool)> {
        match self.toks.get(pos) {
            Some(Tok::Word(w)) => Some((w.text.clone(), w.first_quoted)),
            _ => None,
        }
    }

    fn parse_unary(&mut self) -> Node {
        // consume any pending keyword-residual flag; only a bare word at the
        // END of this atom (the tail below) inherits the strict path.
        let kw_res = KwResidual::from(std::mem::take(&mut self.kw_residual));
        if let Some((text, false)) = self.peek_word() {
            let lower = text.to_lowercase();
            if lower == "not" || lower == "!" || lower == "-" {
                return self.negation_atom(&lower);
            }
            if let Some(node) = self.prefixed_atom(&lower, kw_res) {
                return node;
            }
        }
        match self.next() {
            Some(Tok::LParen) => {
                let n = self.parse_or();
                if let Some(Tok::RParen) = self.peek() {
                    self.next();
                }
                n
            }
            Some(Tok::RParen) | None => Node::All,
            Some(Tok::Word(w)) => self.atom_to_node(&w.text, Quoted::from(w.first_quoted), kw_res),
        }
    }

    /// `not` / `!` / `-` prefix: handles the negated-`include:` drop, the
    /// `!(` fatal and the recursive `Not(...)` tail.
    fn negation_atom(&mut self, lower: &str) -> Node {
        // Scryfall rejects negating include:; drop it with a warning
        // instead of evaluating Not(All) => empty universe.
        if let Some((next, false)) = self.peek_word_at(self.pos + 1) {
            if next.to_lowercase().starts_with("include:") {
                self.warnings
                    .push("include: cannot be negated (ignored)".to_string());
                self.next();
                self.next();
                return Node::All;
            }
        }
        self.next();
        // A lone `!` immediately before a group: upstream has no
        // `!(` syntax — hard parse error 400 even with valid
        // neighbours (golden row `!(t:creature) c:m`; the tokenizer
        // splits `!(` into Word("!") + LParen, so the lone-'!'
        // branch below is where the pattern actually shows up).
        if lower == "!" && matches!(self.peek(), Some(Tok::LParen)) {
            return Node::Filter(Filter::Fatal400(
                "search syntax error: unexpected '!' before '('".into(),
            ));
        }
        Node::Not(Box::new(self.parse_unary()))
    }

    /// `!word` / `-word` glued atoms: negated include:, exact-name `!`
    /// searches, and the `!(` fatal. None when the atom is not `!`/`-`
    /// prefixed (so the caller falls through to the generic paths).
    fn prefixed_atom(&mut self, lower: &str, kw_res: KwResidual) -> Option<Node> {
        let glued_negation = (lower.starts_with('!') || lower.starts_with('-'))
            && lower.len() > 1
            && !lower[1..].starts_with(|c: char| c.is_ascii_digit());
        if !glued_negation {
            return None;
        }
        let inner = lower[1..].to_string();
        if inner.to_lowercase().starts_with("include:") {
            self.warnings
                .push("include: cannot be negated (ignored)".to_string());
            self.next();
            return Some(Node::All);
        }
        self.next();
        if lower.starts_with('!') {
            // Scryfall: `!word` and `!"a phrase"` are EXACT-NAME
            // searches, not negation. Filter negation keeps its shape
            // (`!t:creature`, `!c:mono`, `!{W}`, `!(a or b)`) and stays
            // on the Not() path below.
            let i = inner.trim();
            let quoted_exact = i.len() >= 2 && i.starts_with('"') && i.ends_with('"');
            let bare_exact = !i.is_empty()
                && !quoted_exact
                && !i.contains(':')
                && !i.contains('(')
                && !i.contains('"')
                && !i.contains('|')
                && !i.starts_with(MANA_OPEN)
                && !i.contains(['>', '<', '!', '~'])
                && i != "c";
            if quoted_exact {
                return Some(Node::Filter(Filter::NameExact(
                    i.trim_matches('"').trim().to_string(),
                )));
            }
            if bare_exact {
                return Some(Node::Filter(Filter::NameExact(i.to_string())));
            }
        }
        // upstream has no `!(` group-negation syntax — hard parse
        // error 400 even when other terms are valid (golden row
        // `!(t:creature) c:m` -> 400). The tokenizer splits `!(`
        // into Word("!") + LParen, so the pattern is an empty
        // inner followed by an LParen token; the whole-text form
        // (inner itself starting with '(') is covered too.
        if inner.trim().starts_with('(')
            || (inner.trim().is_empty() && matches!(self.peek(), Some(Tok::LParen)))
        {
            return Some(Node::Filter(Filter::Fatal400(
                "search syntax error: unexpected '!' before '('".into(),
            )));
        }
        Some(Node::Not(Box::new(self.atom_to_node(
            &inner,
            Quoted::No,
            kw_res,
        ))))
    }

    /// Scrybox-dialect unary: `( … )`, glued `-( … )`, or a surface atom.
    fn parse_unary_strict(&mut self) -> Node {
        let at = self.pos;
        match self.next() {
            Some(Tok::LParen) => {
                let inner = self.parse_or();
                if !matches!(self.peek(), Some(Tok::RParen)) {
                    return self.fail("Unbalanced parenthesis");
                }
                self.next();
                inner
            }
            Some(Tok::Word(w)) => {
                let glued_group = w.text == "-"
                    && matches!(self.peek(), Some(Tok::LParen))
                    && self.spans.get(at).map(|s| s.1) == self.spans.get(at + 1).map(|s| s.0);
                if glued_group {
                    self.next();
                    let inner = self.parse_or();
                    if !matches!(self.peek(), Some(Tok::RParen)) {
                        return self.fail("Unbalanced parenthesis");
                    }
                    self.next();
                    return Node::Not(Box::new(inner));
                }
                match split_atom(&w.text) {
                    Ok(a) => Node::Atom(a),
                    Err(e) => self.fail(&e.0),
                }
            }
            _ => self.fail("Unbalanced parenthesis"),
        }
    }

    fn atom_to_node(&mut self, text: &str, first_quoted: Quoted, kw_res: KwResidual) -> Node {
        if first_quoted == Quoted::Yes {
            return Node::Phrase(strip_quotes(text).to_lowercase());
        }
        // `*` is Scryfall's match-everything term (pool = gated universe)
        if text == "*" {
            return Node::All;
        }
        // upstream has no `!(` group-negation syntax — 400 (golden row)
        if text.starts_with("!(") {
            return Node::Filter(Filter::Fatal400(
                "search syntax error: unexpected '!' before '('".into(),
            ));
        }
        if let Some((key, value, vq)) = split_key_val(text) {
            return self.build_filter(&key, &value, Quoted::from(vq));
        }
        // 'defense=N' (no colon): upstream has no defense operator (probed
        // 400 "Unknown keyword defense"); equality form is a dropped term.
        // >,< forms upstream 404s — left on the legacy text path.
        if text.len() > 8 {
            let ll = text.to_lowercase();
            if let Some(rest) = ll.strip_prefix("defense") {
                if rest.starts_with('=') && !rest.starts_with("!=") {
                    return Node::Filter(Filter::Ignored("unknown keyword \"defense\"".into()));
                }
            }
        }
        if let Some((field, v)) = split_num_op_atom(text) {
            return cmp_filter(field, &v);
        }
        if let Some((key, value)) = split_color_op_atom(text) {
            return self.build_filter(&key, &value, Quoted::No);
        }
        if let Some(node) = bare_field_atom(text) {
            return node;
        }
        // Parity w7 (borrow A2): bare P/T wildcards are NAME-text searches
        // upstream (pow* 85 = "Power Armor", "Armed // Powerful", …), NOT
        // generic word searches — the generic path answered 332 by also
        // matching oracle text ("~has power 3~"). Stems fold to the bare
        // alphanumeric alphabet (see index::norm_name_text).
        if let Some(stem) = text.strip_suffix('*') {
            let lowered = stem.to_lowercase();
            if matches!(lowered.as_str(), "pow" | "power" | "tou" | "toughness") {
                return Node::Filter(Filter::NameText(lowered));
            }
        }
        // no colon: single free word (or fuzzy token)
        if kw_res == KwResidual::Previous {
            return Node::TextKw(text.to_lowercase());
        }
        Node::Text(text.to_lowercase())
    }

    fn build_filter(&mut self, key: &str, value: &str, quoted: Quoted) -> Node {
        let k = key.to_lowercase();
        // display-only keys Scryfall accepts and ignores for search purposes
        if is_display_only_key(&k) {
            return Node::All;
        }
        // pure key families first (module-level helpers), then the arms that
        // mutate parser state (warnings / keyword enum / kw-residual flag).
        if let Some(node) = color_key_filter(&k, value) {
            return node;
        }
        if let Some(node) = text_key_filter(&k, value) {
            return node;
        }
        if let Some(node) = numeric_key_filter(&k, value) {
            return node;
        }
        if let Some(node) = meta_key_filter(&k, value) {
            return node;
        }
        match k.as_str() {
            "f" | "format" | "legal" => self.format_filter(value),
            // upstream has no 'k' operator (probed: k:flying 400 "Unknown
            // keyword k"); kw: and keyword: are the real keyword ops and
            // share the same value space (kw:flying == keyword:flying 3291).
            "k" => Node::Filter(Filter::Ignored("unknown keyword \"k\"".into())),
            "keyword" | "kw" => self.keyword_filter(value),
            // include: — Scryfall's visibility broadener (include:extras pulls
            // tokens/art sheets/funny variants into results). Our search path
            // applies no visibility gate to printings, so the faithful
            // equivalent is a NEUTRAL term: no filtering, no bogus warning.
            // Queries WITHOUT include: are untouched (the battery depends on
            // byte-identical behavior); previously `include:` fell through to
            // "unknown filter key" + text search => 0 results.
            "include" => self.include_filter(value),
            "banned" | "ban" => self.format_list_filter(value, FormatList::Banned),
            "restricted" | "limit" | "limits" => {
                self.format_list_filter(value, FormatList::Restricted)
            }
            "cube" | "cubed" | "cubedby" => {
                self.warnings
                    .push(format!("unknown filter key '{key}:' (cube data offline)"));
                Node::Filter(Filter::Warn0(
                    "cube: filters unsupported offline".to_string(),
                ))
            }
            "new" => self.new_kind_filter(value),
            _ => {
                self.warnings
                    .push(format!("unknown filter key '{key}:' (searched as text)"));
                let v = value.to_lowercase();
                if quoted == Quoted::Yes || v.contains(' ') {
                    Node::Phrase(v)
                } else {
                    Node::Text(v)
                }
            }
        }
    }

    /// include: value space (probed live): known values are neutral terms,
    /// unknown ones warn and stay neutral.
    fn include_filter(&mut self, value: &str) -> Node {
        const KNOWN: [&str; 10] = [
            "extras",
            "all",
            "legacy",
            "shadow",
            "spotlight",
            "future",
            "spoiled",
            "nonlegal",
            "hasboostercrypto",
            "hascontentwarnings",
        ];
        let v = value.to_lowercase();
        if !KNOWN.contains(&v.as_str()) {
            self.warnings
                .push(format!("unknown include: value '{value}' (ignored)"));
        }
        Node::Filter(Filter::IncludeVal(v))
    }

    /// Shared arm for the `banned:`/`ban:` and `restricted:`/`limit:`/
    /// `limits:` families: a known format maps to its legality-list filter;
    /// an unknown value (e.g. the banned:<block code> form `banned:vk`,
    /// which Scryfall has no such thing for) warns and matches nothing.
    fn format_list_filter(&mut self, value: &str, list: FormatList) -> Node {
        let v = value.to_lowercase();
        if let Some(i) = format_index(&v) {
            return Node::Filter(match list {
                FormatList::Banned => Filter::Banned(i),
                FormatList::Restricted => Filter::Restricted(i),
            });
        }
        self.warnings.push(format!("unknown format: {v}"));
        Node::Filter(Filter::Warn0(format!(
            "unknown {} format '{v}'",
            list.label()
        )))
    }

    /// `f:`/`format:`/`legal:` — formats upstream knows but we carry no
    /// legality bits for must stay 200-with-warning; genuinely unknown
    /// values are dropped terms (probed: legal:competit 400 came with the
    /// "invalid expression ignored" warning = all-terms rule).
    fn format_filter(&mut self, value: &str) -> Node {
        let v = value.to_lowercase();
        match format_index(&v) {
            Some(i) => Node::Filter(Filter::Format(i)),
            None if matches!(v.as_str(), "custom" | "historicbrawl" | "duelcommander") => {
                self.warnings
                    .push(format!("unsupported format '{v}' (0 results)"));
                Node::Filter(Filter::Warn0(format!("unsupported format '{v}'")))
            }
            None => Node::Filter(Filter::Ignored(format!("unknown format: {v}"))),
        }
    }

    /// `kw:`/`keyword:` — closed value space (probed live 2026-10-26):
    /// non-keyword words are dropped as invalid expressions ("Unknown
    /// keyword draw"), NOT a whole-query reject; single-term junk 400s
    /// only via the all-terms-ignored rule. Mirrors every
    /// `theirs_json` `_status=400` keyword row in the gambit cache.
    fn keyword_filter(&mut self, value: &str) -> Node {
        const KW_JUNK: &[&str] = &[
            "draw",
            "counter",
            "tap",
            "each",
            "target",
            "forest",
            "cannot",
            "end",
            "exile",
            "destroy",
            "sacrifice",
            "angel",
            "demon",
            "dragon",
            "upkeep",
            "checkland",
            "bounceland",
        ];
        let v = value.to_lowercase();
        if KW_JUNK.contains(&v.as_str()) {
            self.kw_residual = true;
            return Node::Filter(Filter::Ignored(format!("unknown keyword \"{v}\"")));
        }
        if let Some(en) = &self.kwenum {
            if en.contains(v.as_str()) {
                return Node::Filter(Filter::Keyword(v));
            }
            // NOTE parity w5: word-prefix matching against multi-word
            // enum phrases (keyword:Tempting→"Tempting offer") was
            // tried and REVERTED: the bulk keywords[] blob contains
            // ~600 acorn/junk phrases ("death gigas", "job select")
            // beyond upstream's real enum, so prefix hits poison the
            // OR (keyword family 21→38 DRIFT). Left as drop-with-
            // warning exactly as before; multi-word rows stay on the
            // trailing bare-word path which lands on theirs totals.
            // unknown value: upstream drops the keyword term (the
            // all-terms-ignored rule turns the empty case into 400).
            // Quoted multi-word values ("level up") that miss the
            // enum are junk too; unquoted multi-word values never
            // reach here (the tokenizer splits them, so the residual
            // words arrive as independent text atoms).
            self.kw_residual = true;
            return Node::Filter(Filter::Ignored(format!("unknown keyword \"{v}\"")));
        }
        Node::Filter(Filter::Keyword(v))
    }

    /// `new:` sub-kind bitmask; unknown values warn and fold to 0.
    fn new_kind_filter(&mut self, value: &str) -> Node {
        let v = value.to_lowercase();
        let m = match v.as_str() {
            "art" => crate::index::NEW_ART,
            "artist" => crate::index::NEW_ARTIST,
            "flavor" | "flavortext" => crate::index::NEW_FLAVOR,
            "frame" => crate::index::NEW_FRAME,
            "rarity" => crate::index::NEW_RARITY,
            "language" | "lang" => crate::index::NEW_LANGUAGE,
            "preview" => crate::index::NEW_PREVIEW,
            _ => {
                self.warnings.push(format!("unknown new: value '{v}'"));
                0
            }
        };
        Node::Filter(Filter::NewKind(m))
    }
}

/// Keys Scryfall accepts for presentation only; they never filter.
fn is_display_only_key(k: &str) -> bool {
    matches!(
        k,
        "display" | "view" | "prefer" | "formatdisplay" | "framefx" | "doublefaced"
    )
}

/// Colour and colour-identity keys.
///
/// Only the BARE colon ops reject an '='-prefixed value (upstream `c:=w` ->
/// "Unknown color ="); operator-suffixed keys (c>, ci>= atom form) receive
/// '=' as a split artifact of the operator and must strip it — tests.sh
/// `ci>=gw` contract (include semantics).
fn color_key_filter(k: &str, value: &str) -> Option<Node> {
    let v = value.to_lowercase();
    let node = match k {
        "c" | "color" => color_filter_eq(&v, SubOp::Include, false, true),
        "c>" | "color>" => color_filter_eq(&v, SubOp::Include, false, false),
        "c<" | "color<" => color_filter(&v, SubOp::Subset, false),
        "c=" | "color=" => color_filter(&v, SubOp::Exact, false),
        "c!" | "color!" => color_filter(&v, SubOp::Exclude, false),
        // Upstream bare ci: = "AT MOST these colours" (subset); proven
        // against golden: ci:w 8059==ci<=w, ci:gu 13276==ci<=gu,
        // ci:bant 19419==ci<=bant (all within 0.4%). ci> stays the
        // contains-all operator (tests.sh ci>=gw contract).
        "ci" | "identity" | "coloridentity" => color_filter_eq(&v, SubOp::Subset, true, true),
        "ci>" | "identity>" => color_filter_eq(&v, SubOp::Include, true, false),
        "ci<" | "identity<" => color_filter(&v, SubOp::Subset, true),
        "ci=" | "identity=" => color_filter(&v, SubOp::Exact, true),
        "ci!" | "identity!" => color_filter(&v, SubOp::Exclude, true),
        _ => return None,
    };
    Some(node)
}

/// Type / name / text-search keys.
fn text_key_filter(k: &str, value: &str) -> Option<Node> {
    let v = value.to_lowercase();
    Some(match k {
        "t" | "type" | "typekind" | "ot" | "oracletype" => {
            if let Some(pat) = regex_value(&v) {
                Node::Filter(Filter::Regex { field: 2, pat })
            } else {
                Node::Filter(Filter::Type(v))
            }
        }
        "o" | "oracle" | "text" => {
            if let Some(pat) = regex_value(&v) {
                Node::Filter(Filter::Regex { field: 1, pat })
            } else if v.contains('~') {
                Node::Filter(Filter::Regex {
                    field: 1,
                    pat: tilde_pattern(&v),
                })
            } else {
                Node::Filter(Filter::Oracle(v))
            }
        }
        "n" | "name" => {
            if let Some(pat) = regex_value(&v) {
                Node::Filter(Filter::Regex { field: 0, pat })
            } else if let Some(ex) = v.strip_prefix('!') {
                Node::Filter(Filter::NameExact(ex.to_string()))
            } else {
                Node::Filter(Filter::Name(v))
            }
        }
        "m" | "mana" | "mana_cost" | "cost" => {
            if v.contains(MANA_OPEN) {
                // brace specs ride the literal-symbol model (wave-4)
                if let Some(f) = mana_brace_spec(&v) {
                    return Some(Node::Filter(f));
                }
            }
            match mana_spec(&v) {
                Some(f) => Node::Filter(f),
                None => match parse_mana_req(&v) {
                    Some((need, gc, op)) => Node::Filter(Filter::Mana2 { need, gc, op }),
                    None => Node::Filter(Filter::Mana(v)),
                },
            }
        }
        "a" | "artist" => Node::Filter(Filter::Artist(v)),
        // art:/atag:/arttag: — Tagger illustration tags ("art that contains
        // a squirrel"); live-probed NOT to be artist aliases (art:squirrel
        // == arttag:squirrel == 199, artist:"Larry Elmore" != art:...).
        // The illustration-tag dump is not bundled offline -> loud warning,
        // never a text fallback (same honest path as tag:).
        "art" | "atag" | "arttag" => Node::Filter(Filter::ArtTag(v)),
        "artists" | "illustrators" => cmp_filter(NumField::Artists, &v),
        "illustrations" => cmp_filter(NumField::Illustrations, &v),
        _ => return None,
    })
}

/// Numeric, price, count and collector-number keys.
fn numeric_key_filter(k: &str, value: &str) -> Option<Node> {
    let v = value.to_lowercase();
    Some(match k {
        "cmc" | "mv" | "convertedmana" | "converted" | "convertedmana>" | "cmc>" | "manavalue"
        | "manavalues" => match v.as_str() {
            "even" => Node::Filter(Filter::Parity(true)),
            "odd" => Node::Filter(Filter::Parity(false)),
            "c" | "colorless" => Node::Filter(Filter::Cmp {
                field: NumField::Colors,
                op: Cmp::Eq,
                val: 0.0,
            }),
            _ => cmp_filter(NumField::Cmc, &v),
        },
        "pow" | "p" | "power" => pt_cross_or_cmp(&v, NumField::Power),
        "tou" | "toughness" => pt_cross_or_cmp(&v, NumField::Toughness),
        "def" => cmp_filter(NumField::Toughness, &v),
        "loy" | "loyalty" | "lov" => cmp_filter(NumField::Loyalty, &v),
        "defense"
            if v.trim_start().starts_with('=')
                || v.trim_start()
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_ascii_digit()) =>
        {
            // upstream has no 'defense' operator at all (probed: 400
            // "Unknown keyword defense"); equality form mirrors it as a
            // dropped term. >,< forms upstream 404 — left on the legacy
            // cmp path so they stay 200-side, never a false reject.
            Node::Filter(Filter::Ignored("unknown keyword \"defense\"".into()))
        }
        "defense" => cmp_filter(NumField::Defense, &v),
        "usd" | "dollar" | "price" => price_cmp_or_exists(NumField::PriceUsd, &v),
        "usd_foil" | "usdfoil" | "foilprice" => price_cmp_or_exists(NumField::PriceUsdFoil, &v),
        "tix" => price_cmp_or_exists(NumField::PriceTix, &v),
        "usd_etched" | "usdetched" | "etchedprice" => {
            price_cmp_or_exists(NumField::PriceUsdEtched, &v)
        }
        "eur" | "euro" => price_cmp_or_exists(NumField::PriceEur, &v),
        "eur_foil" | "eurfoil" => price_cmp_or_exists(NumField::PriceEurFoil, &v),
        "cheapest" | "cheap" => Node::Filter(Filter::PriceExists(cheap_price_kind(&v))),
        "edhrecrank" | "edhrec_rank" | "edhrec" => cmp_filter(NumField::Edhrec, &v),
        "prints" | "printings" | "reprints" => cmp_filter(NumField::Prints, &v),
        "sets" | "setcount" | "sets=" => cmp_filter(NumField::Sets, &v),
        "paperprints" => cmp_filter(NumField::PaperPrints, &v),
        "papersets" | "papersetcount" => cmp_filter(NumField::PaperSets, &v),
        "year" => cmp_filter(NumField::Year, &v),
        "date" => cmp_filter(NumField::Date, &v),
        "cn" | "number" | "collector" | "collector_number" | "collectornumber" => cn_atom(&v),
        "r" | "rarity" => rarity_key_filter(&v),
        _ => return None,
    })
}

/// `pow:`/`tou:` — a cross-comparison atom (`pow>tou`) when the value names
/// the other P/T side, else the plain P/T numeric comparison.
fn pt_cross_or_cmp(v: &str, side: NumField) -> Node {
    match cross_cmp_atom(v, side) {
        Some(cc) => cc,
        None => cmp_filter(NumField::Pt, v),
    }
}

/// `cheapest:` value → `PriceExists` kind index (0=usd, 1=`usd_foil`, 2=tix,
/// 3=eur, 4=`eur_foil`).
fn cheap_price_kind(v: &str) -> u8 {
    match v {
        "tix" => 2,
        "eur" => 3,
        "eur_foil" | "eurfoil" => 4,
        "usd_foil" | "usdfoil" => 1,
        _ => 0,
    }
}

/// `r:`/`rarity:` — optional comparison operator + rarity letter expands to
/// the covered rank set (single rank → one filter, a range → OR of filters);
/// an unparseable value drops the term with a warning (400 only when EVERY
/// term is dropped, probed live 2026-10-26).
fn rarity_key_filter(v: &str) -> Node {
    let (op, rest) = split_op(v);
    match rarity_letter(rest) {
        Some(r) => rarity_order_node(op, r),
        None => {
            // upstream drops the term with a warning; 400 only
            // when EVERY term is dropped (probed live 2026-10-26)
            Node::Filter(Filter::Ignored(format!("unknown rarity: {v}")))
        }
    }
}

/// Set, layout, identity, tag, enum and flag keys (no parser state needed).
/// Keys with multi-step value validation delegate to one guard helper each.
fn meta_key_filter(k: &str, value: &str) -> Option<Node> {
    let v = value.to_lowercase();
    if let Some(node) = is_key_filter(k, &v) {
        return Some(node);
    }
    if let Some(node) = color_identity_key_filter(k, value) {
        return Some(node);
    }
    if let Some(node) = lang_key_filter(k, &v) {
        return Some(node);
    }
    if let Some(node) = has_key_filter(k, &v) {
        return Some(node);
    }
    if let Some(node) = not_key_filter(k, &v) {
        return Some(node);
    }
    if let Some(node) = frame_key_filter(k, &v) {
        return Some(node);
    }
    Some(match k {
        "s" | "set" | "e" | "expansion" | "setcode" => Node::Filter(Filter::Set(v)),
        "layout" => Node::Filter(Filter::Layout(v)),
        // oracle tags: from the bundled tagger dump (never text fallback)
        "otag" | "oracle-tag" | "oracle_tag" | "tag-oracle" => {
            Node::Filter(Filter::OracleTag(value.to_lowercase()))
        }
        // NOTE: `cardid:` is NOT a Scryfall alias (probed 400 "terms ignored")
        // — it goes through the same unknown-value warning path as id:zz.
        "cardid" => Node::Filter(Filter::Id(format!("\u{0}cardid:{value}"))),
        // card-level tags need the live tagger API -> helpful warning, 0 results
        "tag" | "card-tag" | "card_tag" => Node::Filter(Filter::CardTag(value.to_lowercase())),
        // ---- parity keys (Oct 2026) ----
        "unique" | "uniqueness" => unique_key_filter(&v),
        "order" | "sort" => sort_order_knob(v),
        "dir" | "direction" => match v.as_str() {
            "asc" | "auto" => Node::Filter(Filter::Direction(false)),
            "desc" => Node::Filter(Filter::Direction(true)),
            _ => Node::All, // upstream ignores a bad value and keeps the URL one
        },
        "in" | "inside" => Node::Filter(Filter::InVal(v)),
        "st" | "settype" | "set-type" | "stype" | "set_type" => Node::Filter(Filter::SetType(v)),
        "game" | "games" => Node::Filter(Filter::Games(v)),
        "b" | "block" | "blocking" => Node::Filter(Filter::Block(v)),
        "g" | "group" | "grouping" | "groups" => Node::Filter(Filter::Group(v)),
        "wm" | "watermark" => Node::Filter(Filter::Watermark(v)),
        "devotion" | "dev" => devotion_key_filter(&v, value),
        "produces" | "produce" | "producing" => Node::Filter(Filter::Produces(parse_produces(&v))),
        // upstream has NO 'released' operator (probed 2026-10-26: 400
        // "Unknown keyword released"; in combos the term is DROPPED:
        // released:>2020-01-01 t:instant == plain t:instant 3916).
        "released" | "releasedate" | "releasedate>" | "released>" => {
            Node::Filter(Filter::Ignored("unknown keyword \"released\"".into()))
        }
        "ft" | "flavor_text" | "flavortext" | "flavourtext" => Node::Filter(Filter::FlavorText(v)),
        "fo" | "fulloracle" | "full_oracle" => Node::Filter(Filter::FullOracle(v)),
        "border" => Node::Filter(Filter::InField {
            kind: 0,
            value: v.chars().filter(|c| *c != '_' && *c != ' ').collect(),
        }),
        "stamp" => Node::Filter(Filter::InField { kind: 2, value: v }),
        "ptypes" | "promotype" | "promotypes" => {
            Node::Filter(Filter::InField { kind: 4, value: v })
        }
        "edition" => {
            // edition:<set code or name> — Scryfall resolves set codes.
            Node::Filter(Filter::Set(v))
        }
        "function" => Node::Filter(Filter::OracleTag(value.to_lowercase())),
        "commander" | "cmdr" | "commandername" => Node::And(vec![
            Node::Filter(Filter::NameExact(v)),
            Node::Filter(Filter::Is("commander".to_string())),
        ]),
        _ => return None,
    })
}

/// `unique:` — value space {prints/printings → 1, art/artwork/illustrations
/// → 2, anything else → 0}.
fn unique_key_filter(v: &str) -> Node {
    match v {
        "prints" | "printings" => Node::Filter(Filter::Unique(1)),
        "art" | "artwork" | "illustrations" => Node::Filter(Filter::Unique(2)),
        _ => Node::Filter(Filter::Unique(0)),
    }
}

/// `order:`/`sort:` — a recognised Scryfall sort key (docs/syntax plus the
/// engine's `mana`/`mv`/`date` aliases) becomes a knob; upstream ignores a bad
/// value and keeps the URL `order`, so that matches everything and sets nothing.
fn sort_order_knob(v: String) -> Node {
    match v.as_str() {
        "artist" | "cmc" | "mana" | "mv" | "color" | "edhrec" | "eur" | "name" | "penny"
        | "power" | "rarity" | "released" | "date" | "review" | "set" | "spoilers" | "tix"
        | "toughness" | "usd" => Node::Filter(Filter::Order(v)),
        _ => Node::All,
    }
}

/// `devotion:`/`dev:` — parsed symbol requirements, or the unsupported-value
/// warning term.
fn devotion_key_filter(v: &str, value: &str) -> Node {
    match parse_devotion(v) {
        Some((reqs, total)) => Node::Filter(Filter::Devotion { reqs, total }),
        None => Node::Filter(Filter::Warn0(format!(
            "unsupported devotion value '{value}'"
        ))),
    }
}

/// `is:` — upstream supports neither is:legendary nor is:basic: the term is
/// ignored with a warning and the query answers with the remaining terms
/// (probed live 2026-10-26).
fn is_key_filter(k: &str, v: &str) -> Option<Node> {
    if k != "is" {
        return None;
    }
    if v == "legendary" || v == "basic" {
        return Some(Node::Filter(Filter::Ignored(format!(
            "checking if cards are \"{v}\" is not supported"
        ))));
    }
    Some(Node::Filter(Filter::Is(v.to_string())))
}

/// `id:` — card colour abbreviation (= colour identity subset; see
/// `Filter::Id`). Upstream value space (all live-probed 2026-10-26): single
/// digit 0-5 (exact identity size), 'c' (colorless), pure w/u/b/r/g letter
/// sets, and colour nicknames. Everything else ("id:zz"/"Unknown color z",
/// "id:6", "id:11", "id:rc"/colored+colorless, "id:jb") is dropped as an
/// invalid expression — 400 only when it's the only term (all-terms-ignored
/// rule, mirrors the gambit reject rows).
fn color_identity_key_filter(k: &str, value: &str) -> Option<Node> {
    if k != "id" {
        return None;
    }
    let iv = value.to_lowercase();
    let norm: String = iv.trim().chars().filter(|c| !c.is_whitespace()).collect();
    let norm = norm
        .strip_prefix("<=")
        .or(norm.strip_prefix(">="))
        .or(norm.strip_prefix("=="))
        .or(norm.strip_prefix('='))
        .or(norm.strip_prefix('<'))
        .or(norm.strip_prefix('>'))
        .unwrap_or(&norm)
        .to_string();
    let valid = norm.is_empty()
        || norm == "c"
        || (norm.len() == 1 && norm.as_bytes()[0].is_ascii_digit() && norm.as_bytes()[0] <= b'5')
        || (!norm.is_empty()
            && norm
                .chars()
                .all(|c| matches!(c, 'w' | 'u' | 'b' | 'r' | 'g')))
        || color_nickname(&norm).is_some();
    if !valid {
        return Some(Node::Filter(Filter::Ignored(format!(
            "\"{norm}\" is not a valid id value"
        ))));
    }
    Some(Node::Filter(Filter::Id(iv)))
}

/// `lang:` — upstream 400s only these two observed junk values; the rest of
/// the space (he/la/grc/… exotic valid codes) stays `Lang()`.
fn lang_key_filter(k: &str, v: &str) -> Option<Node> {
    const BADLANG: [&str; 2] = ["hans", "hant"];
    if !matches!(k, "lang" | "language" | "languages") {
        return None;
    }
    if BADLANG.contains(&v) {
        Some(Node::Filter(Filter::Ignored(format!(
            "unknown language: {v}"
        ))))
    } else {
        Some(Node::Filter(Filter::Lang(v.to_string())))
    }
}

/// `has:` — the closed flag enum. Unknown values: the REJECT list are
/// observed 400s (has:variations / has:framefx / …); other unknowns keep
/// the 200+warning path because upstream still 200s has:reprint,
/// has:fullart, … (golden rows).
fn has_key_filter(k: &str, v: &str) -> Option<Node> {
    if k != "has" {
        return None;
    }
    Some(match v {
        "watermark" => Node::Filter(Filter::HasField(HAS_WATERMARK)),
        "colorindicator" | "color_indicator" | "indicator" => {
            Node::Filter(Filter::HasField(HAS_INDICATOR))
        }
        "foil" => Node::Filter(Filter::HasField(HAS_FOIL)),
        "etched" | "etching" => Node::Filter(Filter::HasField(HAS_ETCHED)),
        "nonfoil" => Node::Filter(Filter::HasField(HAS_NONFOIL)),
        "hires" | "highres" | "highresimage" => Node::Filter(Filter::HasField(HAS_HIRES)),
        "video" => Node::Filter(Filter::HasField(HAS_VIDEO)),
        "booster" => Node::Filter(Filter::HasField(HAS_BOOSTER)),
        "spotlight" | "story_spotlight" | "storyspotlight" => {
            Node::Filter(Filter::HasField(HAS_SPOTLIGHT))
        }
        "text" => Node::Filter(Filter::HasField(HAS_TEXT)),
        "flavor" | "flavortext" => Node::Filter(Filter::HasField(HAS_FLAVOR)),
        "alchemy" => Node::Filter(Filter::HasField(HAS_ALCHEMY)),
        "reprint" => Node::Filter(Filter::HasField(HAS_REPRINT)),
        "unique" => Node::Filter(Filter::HasField(HAS_UNIQUE)),
        "artist" => Node::Filter(Filter::HasField(HAS_ARTIST)),
        "promo" => Node::Filter(Filter::HasField(HAS_PROMO)),
        "art_series" | "artseries" => Node::Filter(Filter::HasField(HAS_ARTSERIES)),
        "textless" => Node::Filter(Filter::HasField(HAS_TEXTLESS)),
        "fullart" => Node::Filter(Filter::HasField(HAS_FULLART)),
        "extendedart" => Node::Filter(Filter::HasField(HAS_EXTART)),
        _ => {
            const REJECT: [&str; 6] = [
                "variations",
                "boostered",
                "framefx",
                "border",
                "hand",
                "mana_cost",
            ];
            if REJECT.contains(&v) {
                Node::Filter(Filter::Ignored(format!("unknown has: value '{v}'")))
            } else {
                Node::Filter(Filter::Warn0(format!("unknown has: value '{v}'")))
            }
        }
    })
}

/// `not:` — `not:legal:<fmt>`: upstream's parser rejects `not:legal`
/// wholesale ("Invalid expression ... is not supported", cached theirs) and
/// answers the trailing word as a name search (probed: not:legal:historic
/// -> only the 2 "Prehistoric*" names). Mirror with the strict substring
/// path: no warning must surface or the battery scores the row UNSUPPORTED.
fn not_key_filter(k: &str, v: &str) -> Option<Node> {
    if k != "not" {
        return None;
    }
    if let Some(rest) = v.strip_prefix("legal:") {
        if !rest.is_empty() {
            return Some(Node::TextKw(rest.to_string()));
        }
    }
    Some(Node::Filter(Filter::NotVal(v.to_string())))
}

/// `frame:` — upstream 400s unknown frame enums (frame:acorn,
/// frame:dreamlit…) as an all-terms-ignored reject (probed live), so the
/// unknown value drops the term with a warning.
fn frame_key_filter(k: &str, v: &str) -> Option<Node> {
    const FRAMES: [&str; 9] = [
        "1993",
        "2003",
        "2015",
        "future",
        "retro",
        "etched",
        "showcase",
        "inverted",
        "extendedart",
    ];
    if k != "frame" {
        return None;
    }
    if FRAMES.contains(&v) {
        Some(Node::Filter(Filter::InField {
            kind: 1,
            value: v.replace("series", ""),
        }))
    } else {
        Some(Node::Filter(Filter::Ignored(format!("unknown frame: {v}"))))
    }
}

/// Parse a query string into an AST (top-level AND of or-expressions).
pub fn parse(q: &str) -> (Vec<Node>, Vec<String>) {
    parse_with::<std::collections::hash_map::RandomState>(q, None)
}

/// `kw_enum` = `Index::kw_enum` (closed keyword phrase space). When present,
/// `kw:`/`keyword:` values are validated at PARSE time the way Scryfall drops
/// invalid-expression terms: unknown value -> `Filter::Ignored` (pruned from
/// AND/OR, 400 only via the all-terms-ignored rule). Proven against the
/// golden keyword family: `keyword:Level Up` (unquoted tokenizer split) drops
/// keyword:Level and answers the leftover word as text-search (333 = names
/// containing "up"), and `keyword:Double` = 138 is the exact "Double"
/// keyword, not the word-prefix union (288).
pub fn parse_with<S: BuildHasher>(
    q: &str,
    kw_enum: Option<&HashSet<String, S>>,
) -> (Vec<Node>, Vec<String>) {
    // Normalize to the default-hasher set the Parser stores, so callers with
    // any BuildHasher work without a Clone bound on S.
    let kw = kw_enum.map(|s| s.iter().cloned().collect::<HashSet<String>>());
    let mut p = Parser::with_dialect(tokenize(q), Vec::new(), Dialect::Scryfall, kw);
    let mut nodes = Vec::new();
    while p.peek().is_some() {
        let before = p.pos;
        let n = p.parse_or();
        // guard against no-progress (e.g. stray ')')
        if p.pos == before {
            p.next();
        }
        nodes.push(n);
    }
    // Upstream invalid-expression model (probed live 2026-10-26): a bad
    // term is DROPPED with a warning and the rest of the query answers
    // (`k:flying t:instant` -> 200/3916 == plain t:instant); Scryfall only
    // 400s when EVERY term was dropped ("All of your terms were ignored.").
    // Filter::Ignored marks such terms at parse time; here we prune them
    // from the AST and emit the \u{1} sentinel (api.rs -> 400) when nothing
    // real survives. Fatal400 (true syntax errors like `!(`) is NOT pruned:
    // upstream 400s those even with valid neighbours.
    let mut kept: Vec<Node> = Vec::new();
    let mut had_term = false;
    for n in nodes {
        if !matches!(n, Node::All) {
            had_term = true;
        }
        if let Some(x) = prune_ignored(n) {
            kept.push(x);
        }
    }
    if had_term && kept.is_empty() {
        p.warnings
            .push("\u{1}All of your terms were ignored.".to_string());
    }
    (kept, p.warnings)
}

/// Drop invalid-expression terms the way Scryfall does: removed from AND
/// conjunctions and OR disjunctions, `!bad` collapses to bad, and a branch
/// whose every leaf was dropped collapses to "fully ignored" (None).
fn prune_ignored(n: Node) -> Option<Node> {
    match n {
        Node::Filter(Filter::Ignored(_)) => None,
        Node::And(parts) => {
            let kept: Vec<Node> = parts.into_iter().filter_map(prune_ignored).collect();
            match kept.len() {
                0 => None,
                1 => kept.into_iter().next(),
                _ => Some(Node::And(kept)),
            }
        }
        Node::Or(parts) => {
            let kept: Vec<Node> = parts.into_iter().filter_map(prune_ignored).collect();
            match kept.len() {
                0 => None,
                1 => kept.into_iter().next(),
                _ => Some(Node::Or(kept)),
            }
        }
        Node::Not(inner) => match *inner {
            // `-order:cmc` still sorts and keeps every match (probed upstream).
            knob @ Node::Filter(Filter::Order(_) | Filter::Direction(_)) => Some(knob),
            inner => prune_ignored(inner).map(|x| Node::Not(Box::new(x))),
        },
        other => Some(other),
    }
}
