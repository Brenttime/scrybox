//! Tokenisation: the lenient Scryfall-dialect lexer, the strict Scrybox
//! dialect, and the value splitters the parser reuses.

use crate::query::ast::{Cmp, Dialect, NumField, SyntaxError};

/// Token stream plus the byte spans of the word tokens (strict-dialect
/// adjacency decisions read the spans).
pub(super) type Tokenized = (Vec<Tok>, Vec<(usize, usize)>);

#[derive(Debug, Clone)]
pub(super) struct WordTok {
    pub(super) text: String,
    /// atom started with a quote -> whole atom is a phrase
    pub(super) first_quoted: bool,
}

#[derive(Debug, Clone)]
pub(super) enum Tok {
    LParen,
    RParen,
    Word(WordTok),
}

pub(super) fn tokenize(input: &str) -> Vec<Tok> {
    tokenize_dialect(input, Dialect::Scryfall)
        .map(|(t, _)| t)
        .unwrap_or_default()
}

/// JS `\s` (and the `String#trim` set) — the Scrybox dialect's whitespace.
pub fn is_js_ws(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'
            ..='\u{200a}'
                | '\u{2028}'
                | '\u{2029}'
                | '\u{202f}'
                | '\u{205f}'
                | '\u{3000}'
                | '\u{feff}'
    )
}

/// Which literal kind a word prefix is being tested against (Scrybox
/// dialect). `!` (exact name) takes a quoted phrase, never a regex literal,
/// so the two kinds differ on exactly that case.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LiteralKind {
    Quote,
    Regex,
}

/// `^-?!?` or `^-?[A-Za-z_]+(!=|<=|>=|:|=|<|>)$` — a word prefix after
/// which the given literal may open (Scrybox dialect).
fn literal_may_open(cur: &str, kind: LiteralKind) -> bool {
    let t = cur.strip_prefix('-').unwrap_or(cur);
    if t.is_empty() || (kind == LiteralKind::Quote && t == "!") {
        return true;
    }
    let b = t.as_bytes();
    let mut i = 0;
    while i < b.len() && (b[i].is_ascii_alphabetic() || b[i] == b'_') {
        i += 1;
    }
    i > 0 && matches!(&t[i..], "!=" | "<=" | ">=" | ":" | "=" | "<" | ">")
}

/// The single tokenizer. Returns tokens + byte spans (start, end) per token.
/// The Scryfall dialect never errors (unterminated quotes run to the end).
pub(super) fn tokenize_dialect(input: &str, dialect: Dialect) -> Result<Tokenized, SyntaxError> {
    let mut lexer = Lexer::new(input, dialect);
    lexer.run()?;
    Ok((lexer.toks, lexer.spans))
}

/// Character-classification state machine for one input. One field group per
/// concern: output (`toks`/`spans`), the atom under construction (`cur`/
/// `started`/`first_quoted`/`start`), and the open literal
/// (`in_quote`/`in_regex`/`escaped`).
#[expect(clippy::struct_excessive_bools, reason = "independent scanner flags")]
struct Lexer<'a> {
    input: &'a str,
    strict: bool,
    toks: Vec<Tok>,
    spans: Vec<(usize, usize)>,
    cur: String,
    first_quoted: bool,
    started: bool,
    in_quote: bool,
    in_regex: bool,
    escaped: bool,
    start: usize,
}

impl<'a> Lexer<'a> {
    /// The strict flag is derived from the dialect so the constructor takes
    /// no bare bool.
    fn new(input: &'a str, dialect: Dialect) -> Self {
        let strict = dialect == Dialect::Scrybox;
        Self {
            input,
            strict,
            toks: Vec::new(),
            spans: Vec::new(),
            cur: String::new(),
            first_quoted: false,
            started: false,
            in_quote: false,
            in_regex: false,
            escaped: false,
            start: 0,
        }
    }

    fn run(&mut self) -> Result<(), SyntaxError> {
        for (i, c) in self.input.char_indices() {
            if (self.strict && self.in_quote) || self.in_regex {
                self.consume_literal(i, c);
            } else {
                self.consume_normal(i, c);
            }
        }
        if self.strict && self.in_quote {
            return Err(SyntaxError(
                "Unterminated quoted phrase — close it with \"".into(),
            ));
        }
        if self.strict && self.in_regex {
            return Err(SyntaxError(
                "Unterminated regular expression — close it with /".into(),
            ));
        }
        self.flush_at(self.input.len());
        Ok(())
    }

    /// Strict dialect: everything until the literal closes accumulates into
    /// the current atom; a closed literal ends the term (Node readQuoted).
    fn consume_literal(&mut self, i: usize, c: char) {
        self.cur.push(c);
        if self.escaped {
            self.escaped = false;
        } else if c == '\\' {
            // `\"` inside quotes, `\x` pairs inside regex
            self.escaped = self.in_regex || self.input[i + 1..].starts_with('"');
        } else if self.in_quote && c == '"' {
            self.in_quote = false;
            self.flush_at(i + 1);
        } else if self.in_regex && c == '/' {
            self.in_regex = false;
            self.flush_at(i + 1);
        }
    }

    fn consume_normal(&mut self, i: usize, c: char) {
        let ws = if self.strict {
            is_js_ws(c)
        } else {
            c.is_whitespace()
        };
        match c {
            '"' if self.strict && !literal_may_open(&self.cur, LiteralKind::Quote) => {
                self.cur.push(c);
            }
            '"' => {
                if !self.started {
                    self.first_quoted = true;
                    self.start = i;
                }
                self.started = true;
                self.cur.push(c);
                self.in_quote = !self.in_quote;
            }
            '/' if self.regex_may_open(i) => {
                if !self.started {
                    self.start = i;
                }
                self.started = true;
                self.cur.push(c);
                self.in_regex = true;
            }
            '(' if !self.in_quote => {
                self.flush_at(i);
                self.toks.push(Tok::LParen);
                self.spans.push((i, i + 1));
            }
            ')' if !self.in_quote => {
                self.flush_at(i);
                self.toks.push(Tok::RParen);
                self.spans.push((i, i + 1));
            }
            _ if ws && !self.in_quote => {
                self.flush_at(i);
            }
            c => {
                if !self.started {
                    self.first_quoted = false;
                    self.start = i;
                }
                self.started = true;
                self.cur.push(c);
            }
        }
    }

    /// Whether the `/` at byte `i` opens a regex literal. Strict: after any
    /// literal-opening prefix (errors later if unterminated). Scryfall
    /// dialect (#241): only after a `key<op>` prefix and only when a closing
    /// unescaped `/` follows, so the literal keeps spaces and `(`/`)`
    /// ("whitespace will be matched", scryfall.com/docs/regular-expressions)
    /// while bare slashes (`Fire // Ice`) and unterminated values still split.
    fn regex_may_open(&self, i: usize) -> bool {
        if self.strict {
            return literal_may_open(&self.cur, LiteralKind::Regex);
        }
        let key = self.cur.strip_prefix('-').unwrap_or(&self.cur);
        !self.in_quote
            && !key.is_empty()
            && literal_may_open(&self.cur, LiteralKind::Regex)
            && regex_closes(&self.input[i + 1..])
    }

    fn flush_at(&mut self, end: usize) {
        // Strict dialect: an unnegated `//` is the split-card name separator
        // ("Fire // Ice"), which Scryfall ignores; it is not an empty regex
        // (Node scryfallQuery.js tokenize skips it too). `-//` stays a
        // negated regex: dropping it would silently broaden the query.
        if self.strict && self.cur == "//" {
            self.cur.clear();
            self.first_quoted = false;
            self.started = false;
            return;
        }
        if self.started {
            self.spans.push((self.start, end));
            self.toks.push(Tok::Word(WordTok {
                text: std::mem::take(&mut self.cur),
                first_quoted: std::mem::take(&mut self.first_quoted),
            }));
            self.started = false;
        }
    }
}

/// Whether `rest` (the text after an opening `/`) holds an unescaped `/`.
fn regex_closes(rest: &str) -> bool {
    let mut escaped = false;
    for c in rest.chars() {
        match c {
            _ if escaped => escaped = false,
            '\\' => escaped = true,
            '/' => return true,
            _ => {}
        }
    }
    false
}

pub(super) fn strip_quotes(s: &str) -> String {
    let s = s.trim();
    if s.len() >= 2 && s.starts_with('"') && s.ends_with('"') {
        s[1..s.len() - 1].to_string()
    } else {
        s.to_string()
    }
}

pub(super) fn split_key_val(text: &str) -> Option<(String, String, bool)> {
    // split on first ':' that occurs outside quotes; returns (key, value, value_was_quoted)
    let mut in_q = false;
    let mut colon = None;
    for (i, c) in text.char_indices() {
        match c {
            '"' => in_q = !in_q,
            ':' if !in_q => {
                colon = Some(i);
                break;
            }
            _ => {}
        }
    }
    let colon = colon?;
    let key = &text[..colon];
    if key.is_empty() {
        return None;
    }
    let rest = &text[colon + 1..];
    let quoted = rest.starts_with('"');
    Some((key.to_string(), strip_quotes(rest), quoted))
}

/// Color ops without a colon: c>rw, ci<uw, c!mono.
pub(super) fn split_color_op_atom(text: &str) -> Option<(String, String)> {
    let lower = text.to_lowercase();
    let (base, rest) = if let Some(r) = lower.strip_prefix("coloridentity") {
        ("ci", r)
    } else if let Some(r) = lower.strip_prefix("identity") {
        ("ci", r)
    } else if let Some(r) = lower.strip_prefix("color") {
        ("c", r)
    } else if let Some(r) = lower.strip_prefix("ci") {
        ("ci", r)
    } else {
        let r = lower.strip_prefix('c')?;
        ("c", r)
    };
    let op = rest.chars().next()?;
    if !matches!(op, '>' | '<' | '=' | '!') {
        return None;
    }
    Some((format!("{base}{op}"), rest[1..].to_string()))
}

/// Whether `rest` starts with a comparison operator followed by a numeric
/// literal (digit or leading dot).
fn has_numeric_op(rest: &str) -> bool {
    ["<=", ">=", "!=", "=", "<", ">"].iter().any(|op| {
        rest.strip_prefix(op)
            .is_some_and(|v| v.starts_with(|c: char| c.is_ascii_digit() || c == '.'))
    })
}

/// Numeric filters without a colon: cmc>=4, p=2, tou>=5, lov<=3, mv<2, pow!=1
pub(super) fn split_num_op_atom(text: &str) -> Option<(NumField, String)> {
    let lower = text.to_lowercase();
    let keys: &[(&str, NumField)] = &[
        ("convertedmana", NumField::Cmc),
        ("manavalue", NumField::Cmc),
        ("converted", NumField::Cmc),
        ("toughness", NumField::Toughness),
        ("loyalty", NumField::Loyalty),
        ("power", NumField::Power),
        ("cmc", NumField::Cmc),
        ("pow", NumField::Power),
        ("tou", NumField::Toughness),
        ("def", NumField::Toughness),
        ("lov", NumField::Loyalty),
        ("loy", NumField::Loyalty),
        ("mv", NumField::Cmc),
        ("p", NumField::Power),
    ];
    for (k, field) in keys {
        if let Some(rest) = lower.strip_prefix(*k) {
            if has_numeric_op(rest) {
                return Some((*field, rest.to_string()));
            }
            return None; // key matched but no operator -> not a numeric atom
        }
    }
    None
}

/// Operator split for colon-less atoms: ">5", "<=0.25", "=2024" ...
pub(super) fn split_cmp_prefix(rest: &str) -> Option<(Cmp, &str)> {
    if let Some(r) = rest.strip_prefix(">=") {
        Some((Cmp::Ge, r))
    } else if let Some(r) = rest.strip_prefix("<=") {
        Some((Cmp::Le, r))
    } else if let Some(r) = rest.strip_prefix("!=") {
        Some((Cmp::Ne, r))
    } else if let Some(r) = rest.strip_prefix('>') {
        Some((Cmp::Gt, r))
    } else if let Some(r) = rest.strip_prefix('<') {
        Some((Cmp::Lt, r))
    } else if let Some(r) = rest.strip_prefix('=') {
        Some((Cmp::Eq, r))
    } else {
        None
    }
}
