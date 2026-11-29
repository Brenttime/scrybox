//! Parser parity tests (moved verbatim from the pre-split `query.rs`).
//! The whole file is test-only: `query/mod.rs` mounts it as
//! `#[cfg(test)] mod tests;` (the attribute below is the same gate,
//! restated so tooling can see nothing below it is production code).
#[cfg(test)]
use super::*;
use crate::query::lexer::{tokenize_dialect, Tok};

fn atom(q: &str) -> Atom {
    match parse_syntax(q).unwrap() {
        Node::Atom(a) => a,
        other => panic!("{other:?}"),
    }
}

#[test]
fn parse_syntax_atoms() {
    let a = atom("T:\"basic land\"");
    assert_eq!(
        (a.key.as_deref(), a.cmp.as_str(), a.value.as_str(), a.quoted),
        (Some("t"), ":", "basic land", true)
    );
    let a = atom("-!\"Fire // Ice\"");
    assert!(a.neg && a.exact && a.quoted && a.value == "Fire // Ice");
    let a = atom("name:/(a|b) c/");
    assert!(a.regex && a.value == "(a|b) c");
    let a = atom("!=foo");
    assert!(a.key.is_none() && !a.exact && a.value == "!=foo");
    assert_eq!(atom("kodama\"s").value, "kodama\"s");
    assert_eq!(atom("\"a\\\"b\"").value, "a\"b");
}

#[test]
fn parse_syntax_structure_and_errors() {
    assert!(matches!(parse_syntax("-(a or b)"), Ok(Node::Not(_))));
    assert!(matches!(parse_syntax("(a or b) or c"), Ok(Node::Or(v)) if v.len() == 3));
    assert!(matches!(parse_syntax("a and and b"), Ok(Node::And(v)) if v.len() == 2));
    for bad in [
        "", "(a", "a)", "()", "a and", "and a", "a or", "OR", "-", "- a", "-or", "!", "!\"\"",
        "t:", "\"x", "/x", "- (a)",
    ] {
        assert!(parse_syntax(bad).is_err(), "{bad:?} must be a syntax error");
    }
}

#[test]
fn scryfall_dialect_tokens_unchanged() {
    // the search grammar keeps its lenient tokenizer: quotes toggle
    // anywhere, `\` is literal, `/` never opens a literal, no errors.
    let (toks, spans) = tokenize_dialect("a\"b c\" /x y/ \"open", Dialect::Scryfall).unwrap();
    let words: Vec<String> = toks
        .iter()
        .map(|t| match t {
            Tok::Word(w) => w.text.clone(),
            _ => "?".into(),
        })
        .collect();
    assert_eq!(words, vec!["a\"b c\"", "/x", "y/", "\"open"]);
    assert_eq!(spans.len(), 4);
    assert_eq!(parse("(a").0.len(), 1);
}
