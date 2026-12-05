//! Parser parity tests (moved verbatim from the pre-split `query.rs`).
//! Test-only: `query/mod.rs` mounts this file as `#[cfg(test)] mod tests;`.
use super::*;
use crate::query::lexer::{tokenize_dialect, Tok};

fn atom(q: &str) -> Atom {
    // INFALLIBLE: every call site passes a syntactically valid query; a parse
    // error here is a test-authoring bug, not runtime input.
    match parse_syntax(q).expect("test query must parse") {
        Node::Atom(a) => a,
        // INFALLIBLE: every call site passes a single-atom query; a composite
        // node here is a test-authoring bug, not runtime input.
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
    // INFALLIBLE: the Scryfall dialect is non-strict, so tokenize_dialect's
    // only Err paths (unterminated quote/regex, gated on strict) never fire.
    let (toks, spans) = tokenize_dialect("a\"b c\" /x y/ \"open", Dialect::Scryfall)
        .expect("scryfall dialect tokenizer never errors");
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

/// #247: upstream (probed api.scryfall.com) drops these as invalid
/// expressions: alone they 400 "All of your terms were ignored.", beside a
/// real term the rest of the query answers (`has:bogus !"Lightning Bolt"`
/// -> 200/2). The engine must emit the all-ignored sentinel only when
/// nothing else survives.
#[test]
fn unsupported_values_are_dropped_terms() {
    const ALL_IGNORED: &str = "\u{1}All of your terms were ignored.";
    for q in [
        "has:bogus",
        "f:custom",
        "banned:vk",
        "restricted:vk",
        "new:bogus",
        "tag:burn",
    ] {
        let (nodes, warnings) = parse(q);
        assert!(nodes.is_empty(), "{q}: {nodes:?}");
        assert!(
            warnings.iter().any(|w| w == ALL_IGNORED),
            "{q}: {warnings:?}"
        );
        let with_name = format!("{q} t:instant");
        let (nodes, warnings) = parse(&with_name);
        assert!(
            matches!(nodes.as_slice(), [Node::Filter(Filter::Type(_))]),
            "{with_name}: {nodes:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.starts_with('\u{1}')),
            "{with_name}: {warnings:?}"
        );
    }
}

/// Real formats we hold no legality bits for stay a 200 + warning
/// (probed: `f:historicbrawl` / `f:duelcommander` answer 200 upstream).
#[test]
fn known_formats_without_data_are_not_dropped() {
    for q in ["f:historicbrawl", "f:duelcommander"] {
        let (nodes, warnings) = parse(q);
        assert!(
            matches!(nodes.as_slice(), [Node::Filter(Filter::Warn0(_))]),
            "{q}: {nodes:?}"
        );
        assert!(
            !warnings.iter().any(|w| w.starts_with('\u{1}')),
            "{q}: {warnings:?}"
        );
    }
}
