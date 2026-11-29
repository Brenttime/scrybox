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
    tokenize_dialect(input, Dialect::Scryfall).map(|(t, _)| t).unwrap_or_default()
}

/// JS `\s` (and the `String#trim` set) — the Scrybox dialect's whitespace.
pub fn is_js_ws(c: char) -> bool {
    matches!(c, '\t' | '\n' | '\u{0b}' | '\u{0c}' | '\r' | ' ' | '\u{a0}' | '\u{1680}'
        | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

/// `^-?!?` or `^-?[A-Za-z_]+(!=|<=|>=|:|=|<|>)$` — a word prefix after
/// which a quote / regex literal may open (Scrybox dialect).
fn literal_may_open(cur: &str, quote: bool) -> bool {
    let t = cur.strip_prefix('-').unwrap_or(cur);
    // `!` (exact name) takes a quoted phrase, never a regex literal
    if t.is_empty() || (quote && t == "!") {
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
pub(super) fn tokenize_dialect(input: &str, dialect: Dialect) -> Result<(Vec<Tok>, Vec<(usize, usize)>), SyntaxError> {
    let strict = dialect == Dialect::Scrybox;
    let mut toks = Vec::new();
    let mut spans = Vec::new();
    let mut cur = String::new();
    let mut first_quoted = false;
    let mut started = false;
    let mut in_quote = false;
    let mut in_regex = false;
    let mut escaped = false;
    let mut start = 0usize;
    macro_rules! flush_at {
        ($end:expr) => {{
            if started {
                spans.push((start, $end));
            }
            flush(&mut toks, &mut cur, &mut started, &mut first_quoted);
        }};
    }
    for (i, c) in input.char_indices() {
        if strict && (in_quote || in_regex) {
            cur.push(c);
            if escaped {
                escaped = false;
            } else if c == '\\' {
                // `\"` inside quotes, `\x` pairs inside regex
                escaped = in_regex || input[i + 1..].starts_with('"');
            } else if in_quote && c == '"' {
                in_quote = false;
                // a closed quote ends the term (Node readQuoted)
                flush_at!(i + 1);
            } else if in_regex && c == '/' {
                in_regex = false;
                flush_at!(i + 1);
            }
            continue;
        }
        let ws = if strict { is_js_ws(c) } else { c.is_whitespace() };
        match c {
            '"' if strict && !literal_may_open(&cur, true) => {
                cur.push(c);
            }
            '"' => {
                if !started {
                    first_quoted = true;
                    start = i;
                }
                started = true;
                cur.push(c);
                in_quote = !in_quote;
            }
            '/' if strict && literal_may_open(&cur, false) => {
                if !started {
                    start = i;
                }
                started = true;
                cur.push(c);
                in_regex = true;
            }
            '(' if !in_quote => {
                flush_at!(i);
                toks.push(Tok::LParen);
                spans.push((i, i + 1));
            }
            ')' if !in_quote => {
                flush_at!(i);
                toks.push(Tok::RParen);
                spans.push((i, i + 1));
            }
            _ if ws && !in_quote => {
                flush_at!(i);
            }
            c => {
                if !started {
                    first_quoted = false;
                    start = i;
                }
                started = true;
                cur.push(c);
            }
        }
    }
    if strict && in_quote {
        return Err(SyntaxError("Unterminated quoted phrase — close it with \"".into()));
    }
    if strict && in_regex {
        return Err(SyntaxError("Unterminated regular expression — close it with /".into()));
    }
    flush_at!(input.len());
    Ok((toks, spans))
}

fn flush(toks: &mut Vec<Tok>, cur: &mut String, started: &mut bool, first_quoted: &mut bool) {
    if *started {
        toks.push(Tok::Word(WordTok {
            text: std::mem::take(cur),
            first_quoted: *first_quoted,
        }));
        *started = false;
        *first_quoted = false;
    }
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
    } else if let Some(r) = lower.strip_prefix('c') {
        ("c", r)
    } else {
        return None;
    };
    let op = rest.chars().next()?;
    if !matches!(op, '>' | '<' | '=' | '!') {
        return None;
    }
    Some((format!("{base}{op}"), rest[1..].to_string()))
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
            let starts = ["<=", ">=", "!=", "=", "<", ">"];
            for op in starts {
                if let Some(v) = rest.strip_prefix(op) {
                    if !v.is_empty() && (v.starts_with(|c: char| c.is_ascii_digit() || c == '.')) {
                        return Some((*field, rest.to_string()));
                    }
                }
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
