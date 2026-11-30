//! Scryfall-syntax-lite query parser: tokens -> AST.
//! Supports: free text, "phrases", () grouping, and/or/not (!, -), key:value filters
//! with operators for numbers (=, !=, >, <, >=, <=, ranges 3-5, colon-less cmc>=4)
//! and colors (>, <, =, !, colon-less c>rw).

mod ast;
mod color;
mod fields;
mod lexer;
mod parse;
mod strict;
#[cfg(test)]
mod tests;

pub(crate) use ast::Mp;
pub use ast::{Atom, Cmp, Dialect, Filter, Node, NumField, SubOp, SyntaxError};
pub use ast::{
    HAS_ALCHEMY, HAS_ARTIST, HAS_ARTSERIES, HAS_BOOSTER, HAS_ETCHED, HAS_EXTART, HAS_FLAVOR,
    HAS_FOIL, HAS_FULLART, HAS_HIRES, HAS_INDICATOR, HAS_NONFOIL, HAS_PROMO, HAS_REPRINT,
    HAS_SPOTLIGHT, HAS_TEXT, HAS_TEXTLESS, HAS_UNIQUE, HAS_VIDEO, HAS_WATERMARK,
};
pub(crate) use color::color_nickname;
pub use fields::format_index;
pub use lexer::is_js_ws;
pub use parse::{parse, parse_with};
pub use strict::{parse_syntax, split_atom};
