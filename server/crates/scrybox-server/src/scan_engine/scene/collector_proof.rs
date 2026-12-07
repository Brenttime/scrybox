//! A certificate for a strict subset of existing first-stage footer hits.
//! Never change which printing the legacy cascade selects: check its answer.

use super::{norm_name, normalize_collector, Printings, Title};
use serde_json::{Map, Value};

/// Return the ID only for an exact title and an independently read number.
/// The caller supplies only fresh first-stage rows, never pooled/retro text.
/// Every nonempty row must agree; physical twins never reach this check.
pub(super) fn certified_id<'a>(
    index: &Printings,
    title: &Title,
    raws: &[String],
    card: &'a Map<String, Value>,
) -> Option<&'a str> {
    let name = norm_name(title.name.as_deref()?);
    if name.is_empty() || norm_name(title.raw.as_deref()?) != name {
        return None;
    }
    let set = card.get("set")?.as_str()?;
    let number = normalize_collector(card.get("num")?.as_str()?);
    let mut saw_code = false;
    let mut saw_number = false;
    for raw in raws {
        let line = raw.trim().to_ascii_lowercase();
        if is_code_field(&line, set) {
            saw_code = true;
        } else if is_collector_field(index, &line, &number) {
            saw_number = true;
        } else {
            return None;
        }
    }
    if !saw_number || !saw_code || index.footer_codes(raws) != [set] {
        return None;
    }
    // Re-prove the same singleton from only the literal fields (not from
    // any digits in the set code or the recognizer's lookalike repairs).
    let independent = index.sole_visible_collector(set, &number)?;
    let group = index.resolve_footer_group(&name, &[set.to_owned()], &[number])?;
    let [only] = group.as_slice() else {
        return None;
    };
    let entry = &index.list[*only as usize];
    let id = card.get("id")?.as_str()?;
    (*only == independent && entry.id.as_deref() == Some(id) && entry.phys.as_ref()?.0 == set)
        .then_some(id)
}

fn is_code_field(line: &str, set: &str) -> bool {
    let Some(tail) = line.strip_prefix(set) else {
        return false;
    };
    if tail.starts_with(char::is_whitespace) && tail.trim() == "en" {
        return true;
    }
    tail.trim_start()
        .strip_prefix(['·', '•', '★', '-'])
        .is_some_and(|lang| lang.trim_start() == "en")
}

fn is_collector_field(index: &Printings, line: &str, expected: &str) -> bool {
    // Explicit rarity and a separated padded four-digit field. No fractions,
    // clipped suffixes, glued digits, punctuation removal or OCR substitutions.
    let mut fields = line.split_ascii_whitespace();
    let (Some(rarity), Some(digits), None) = (fields.next(), fields.next(), fields.next()) else {
        return false;
    };
    if !matches!(rarity, "c" | "u" | "r" | "m" | "l" | "s")
        || digits.len() != 4
        || !digits.starts_with('0')
        || !digits.bytes().all(|b| b.is_ascii_digit())
        || expected == "0"
        || digits.trim_start_matches('0') != expected
    {
        return false;
    }
    // Conservative counterpart to the client code-span veto: a digit code
    // overlapping even part of this field disqualifies it, across spaces too.
    let compact = format!("{rarity}{digits}");
    !index
        .set_codes
        .iter()
        .any(|c| c.bytes().any(|b| b.is_ascii_digit()) && compact.contains(c))
}
