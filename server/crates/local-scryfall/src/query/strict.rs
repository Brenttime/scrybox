//! Strict (Scrybox-dialect) surface syntax: `parse_syntax`, the atom
//! splitter and the JS-compatible helpers the frontends reuse.

use crate::query::ast::{Atom, Dialect, Node, SyntaxError};
use crate::query::lexer::{is_js_ws, tokenize_dialect};
use crate::query::parse::Parser;

/// Strict (Scrybox-dialect) parse into the surface AST: `And`/`Or`/`Not`
/// over [`Node::Atom`] leaves, with hard syntax errors. Same tokenizer and
/// boolean grammar as [`parse`]; only the unary/atom level and the error
/// policy differ. `q` should already be trimmed (empty → error).
pub fn parse_syntax(q: &str) -> Result<Node, SyntaxError> {
    let q = q.trim_matches(is_js_ws);
    if q.is_empty() {
        return Err(SyntaxError("Empty query".into()));
    }
    let (toks, spans) = tokenize_dialect(q, Dialect::Scrybox)?;
    Parser::run_strict(toks, spans)
}

/// `^([a-z_]+)(!=|<=|>=|:|=|<|>)` (ASCII, case-insensitive) at s[i..].
fn op_match(s: &[char], i: usize) -> Option<(String, String, usize)> {
    let mut j = i;
    while j < s.len() && (s[j].is_ascii_alphabetic() || s[j] == '_') {
        j += 1;
    }
    if j == i {
        return None;
    }
    let two = |a: char, b: char| s.get(j) == Some(&a) && s.get(j + 1) == Some(&b);
    let cmp = if two('!', '=') {
        "!="
    } else if two('<', '=') {
        "<="
    } else if two('>', '=') {
        ">="
    } else {
        match s.get(j) {
            Some(':') => ":",
            Some('=') => "=",
            Some('<') => "<",
            Some('>') => ">",
            _ => return None,
        }
    };
    let kw: String = s[i..j].iter().collect::<String>().to_ascii_lowercase();
    Some((kw, cmp.to_string(), j + cmp.len()))
}

/// Body of a `"…"` literal starting at s[i] (tokenizer guarantees closure).
fn unquote(s: &[char], i: usize) -> String {
    let mut j = i + 1;
    let mut val = String::new();
    while j < s.len() && s[j] != '"' {
        if s[j] == '\\' && s.get(j + 1) == Some(&'"') {
            val.push('"');
            j += 2;
            continue;
        }
        val.push(s[j]);
        j += 1;
    }
    val
}

/// Body of a `/…/` literal starting at s[i] (escapes kept verbatim).
fn unregex(s: &[char], i: usize) -> String {
    let mut j = i + 1;
    let mut val = String::new();
    while j < s.len() && s[j] != '/' {
        if s[j] == '\\' && j + 1 < s.len() {
            val.push(s[j]);
            val.push(s[j + 1]);
            j += 2;
            continue;
        }
        val.push(s[j]);
        j += 1;
    }
    val
}

/// Split one Scrybox-dialect word token into its surface atom.
pub fn split_atom(text: &str) -> Result<Atom, SyntaxError> {
    let s: Vec<char> = text.chars().collect();
    let mut i = 0;
    let mut a = Atom {
        neg: false,
        exact: false,
        key: None,
        cmp: String::new(),
        value: String::new(),
        quoted: false,
        regex: false,
    };
    if s.first() == Some(&'-') {
        a.neg = true;
        i = 1;
        if i >= s.len() {
            return Err(SyntaxError("\"-\" must negate a term".into()));
        }
    }
    if s[i] == '!' && s.get(i + 1) != Some(&'=') {
        i += 1;
        a.exact = true;
        a.quoted = s.get(i) == Some(&'"');
        a.value = if a.quoted {
            unquote(&s, i)
        } else {
            s[i..].iter().collect()
        };
        if a.value.is_empty() {
            return Err(SyntaxError("\"!\" needs a card name".into()));
        }
        return Ok(a);
    }
    if s[i] == '"' {
        a.quoted = true;
        a.value = unquote(&s, i);
        return Ok(a);
    }
    if let Some((key, cmp, end)) = op_match(&s, i) {
        match s.get(end) {
            Some('"') => {
                a.quoted = true;
                a.value = unquote(&s, end);
            }
            Some('/') => {
                a.regex = true;
                a.value = unregex(&s, end);
            }
            _ => a.value = s[end..].iter().collect(),
        }
        if a.value.is_empty() && !a.quoted {
            return Err(SyntaxError(format!(
                "Operator \"{key}{cmp}\" needs a value"
            )));
        }
        a.key = Some(key);
        a.cmp = cmp;
        return Ok(a);
    }
    if s[i] == '/' {
        a.key = Some("name".into());
        a.cmp = ":".into();
        a.regex = true;
        a.value = unregex(&s, i);
        return Ok(a);
    }
    a.value = s[i..].iter().collect();
    let wl = a.value.to_ascii_lowercase();
    if a.neg && (wl == "or" || wl == "and") {
        return Err(SyntaxError(format!("Cannot negate \"{wl}\"")));
    }
    Ok(a)
}
