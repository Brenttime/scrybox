#!/usr/bin/env python3
"""Scrybox Rust linter: custom SB rules from docs/RUST-STANDARDS.md, ratcheted.

Usage:
  python3 scripts/rust_lint.py                    # check against baseline (CI / pre-push)
  python3 scripts/rust_lint.py --report           # print every violation (no baseline)
  python3 scripts/rust_lint.py --files a.rs b.rs  # only these files (still ratcheted)
  python3 scripts/rust_lint.py --update-baseline  # lower baseline to current counts
  python3 scripts/rust_lint.py --clippy-json out.json  # also ratchet clippy warnings

Exit 0 = no file got worse. Exit 1 = a (file, rule) count rose above the baseline.
Stdlib only, so it runs anywhere without building the crate.
"""
from __future__ import annotations

import argparse
import json
import re
import sys
from collections import Counter, defaultdict
from dataclasses import dataclass
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
SERVER = ROOT / "server"
BASELINE = SERVER / "lint-baseline.json"

FN_MAX_LINES = 80
FILE_MAX_LINES = 1500
FN_MAX_PARAMS = 5
NEST_MAX = 6
LOOKBACK = 3

RULES = {
    "SB001": ".unwrap() in production code; use ? or expect + // INFALLIBLE:",
    "SB002": "panicking call without a // INFALLIBLE: justification above it",
    "SB003": "unsafe without a // SAFETY: comment above it",
    "SB004": "#[allow(..)]; use #[expect(.., reason = \"..\")]",
    "SB005": "#[expect(..)] without reason = \"..\"",
    "SB006": "glob import (only `use super::*` in tests is allowed)",
    "SB007": "TODO/FIXME/XXX without an issue (#123) or URL",
    "SB008": f"function longer than {FN_MAX_LINES} lines",
    "SB009": f"file longer than {FILE_MAX_LINES} lines",
    "SB010": f"function with more than {FN_MAX_PARAMS} parameters",
    "SB011": "bool parameter on a multi-parameter function; use an enum",
    "SB012": "println!/eprintln!/print!/dbg! in server code; use tracing",
    "SB013": "catch_unwind is banned",
    "SB014": "static mut is banned",
    "SB015": "&String/&Vec/&Box/&Option parameter; take &str/&[T]/&T/Option<&T>",
    "SB016": "nested path inside a use {..} group; one module per use",
    "SB017": "reaching into a poisoned lock (into_inner on PoisonError)",
    "SB018": f"nesting deeper than {NEST_MAX} levels",
}

PANICKY = re.compile(r"\.expect\(|\bpanic!\(|\bunreachable!\(|\btodo!\(|\bunimplemented!\(")
UNSAFE = re.compile(r"\bunsafe\s*(\{|fn\b|impl\b)")
GLOB = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?use\s+[\w:]+::\*\s*;")
TODO = re.compile(r"//.*\b(TODO|FIXME|XXX)\b")
ISSUE_REF = re.compile(r"#\d+|https?://")
FN_SIG = re.compile(r"^\s*(pub(\([^)]*\))?\s+)?(const\s+)?(async\s+)?(unsafe\s+)?(extern\s+\"[^\"]*\"\s+)?fn\s+(\w+)")
PRINTS = re.compile(r"\b(println|eprintln|print|eprint|dbg)!\(")
BAD_REF = re.compile(r"&\s*('\w+\s+)?(String\b|Vec<|Box<|Option<)")
POISON = re.compile(r"\|\s*\w+\s*\|\s*\w+\.into_inner\(\)|PoisonError::into_inner")


@dataclass(frozen=True)
class Violation:
    path: str
    line: int
    rule: str
    text: str


def strip_strings(line: str) -> str:
    """Blank out string/char literal contents so rules don't fire inside text."""
    line = re.sub(r'"(\\.|[^"\\])*"', '""', line)
    # Char literals: 'a', '\n', '\'' (also '\'', handled by the escape
    # branch first). A bare lifetime ('static etc.) never matches: the
    # closing quote requirement excludes 'x followed by an identifier.
    return re.sub(r"'(?:\\.|[^'\\])'", "''", line)


def code_part(line: str) -> str:
    return strip_strings(line).split("//", 1)[0]


def has_marker(lines: list[str], idx: int, marker: str) -> bool:
    window = lines[max(0, idx - LOOKBACK) : idx + 1]
    return any(marker in w for w in window)


def is_test_only_module(path: Path) -> bool:
    """True for a file whose whole content sits inside a parent-declared
    `#[cfg(test)]` submodule (e.g. `foo/tests.rs` for `#[cfg(test)] mod
    tests;` in `foo.rs`): every unwrap in it is already test code."""
    if path.name != "tests.rs" and not path.name.endswith("_tests.rs"):
        return False
    # Candidate parents: nightly/tests.rs (dir nightly/) -> nightly.rs or
    # nightly/mod.rs; foo/whatever_tests.rs -> foo.rs or foo/mod.rs.
    candidates = [path.parent.with_suffix(".rs"), path.parent / "mod.rs"]
    parent = next((p for p in candidates if p.is_file()), None)
    if parent is None:
        return False
    stem = path.name[: -len(".rs")]
    stem = stem[: -len("_tests")] if stem.endswith("_tests") else stem
    lines = parent.read_text(encoding="utf-8", errors="replace").splitlines()
    decl = re.compile(rf"^\s*(?:pub(?:\([^)]*\))?\s+)?mod\s+{stem}\s*;")
    gate = re.compile(r"#\[[^\]]*\btest\b[^\]]*\]")
    for i, line in enumerate(lines):
        if decl.match(line) and any(gate.search(w) for w in lines[max(0, i - 4) : i]):
            return True
    return False


def production_lines(lines: list[str], *, test_only: bool = False) -> list[str]:
    if test_only:
        return []
    for i, line in enumerate(lines):
        if line.strip().startswith("#[cfg(test)]"):
            return lines[:i]
    return lines


def signature_text(lines: list[str], start: int) -> tuple[str, int]:
    """Join the fn signature up to the opening brace or semicolon."""
    parts: list[str] = []
    for j in range(start, min(start + 40, len(lines))):
        piece = code_part(lines[j])
        parts.append(piece)
        if "{" in piece or piece.rstrip().endswith(";"):
            return " ".join(parts), j
    return " ".join(parts), start


def params_of(sig: str) -> list[str]:
    open_idx = sig.find("(")
    if open_idx < 0:
        return []
    depth, buf, out = 0, "", []
    for ch in sig[open_idx + 1 :]:
        if ch in "(<[":
            depth += 1
        elif ch in ")>]":
            if depth == 0 and ch == ")":
                break
            depth -= 1
        if ch == "," and depth == 0:
            out.append(buf.strip())
            buf = ""
            continue
        buf += ch
    if buf.strip():
        out.append(buf.strip())
    return [p for p in out if p and not re.fullmatch(r"&?\s*('\w+\s+)?(mut\s+)?self", p)]


def fn_body_length(lines: list[str], brace_line: int) -> int:
    depth, opened = 0, False
    for j in range(brace_line, len(lines)):
        piece = code_part(lines[j])
        depth += piece.count("{") - piece.count("}")
        opened = opened or depth > 0
        if opened and depth <= 0:
            return j - brace_line + 1
    return len(lines) - brace_line


def check_file(path: Path) -> list[Violation]:
    rel = str(path.relative_to(ROOT))
    all_lines = path.read_text(encoding="utf-8", errors="replace").split("\n")
    lines = production_lines(all_lines, test_only=is_test_only_module(path))
    is_bin = "/src/bin/" in rel
    out: list[Violation] = []

    def add(i: int, rule: str) -> None:
        out.append(Violation(rel, i + 1, rule, lines[i].strip()[:160]))

    if len(all_lines) > FILE_MAX_LINES:
        out.append(Violation(rel, 1, "SB009", f"{len(all_lines)} lines"))

    in_raw = False
    depth = 0
    for i, raw in enumerate(lines):
        if in_raw:
            in_raw = '"#' not in raw
            continue
        opener = raw.rfind('r#"')
        if opener >= 0 and '"#' not in raw[opener + 3 :]:
            in_raw = True
            raw = raw[:opener] + '""'
        code = code_part(raw)
        stripped = raw.strip()
        if not is_bin and ".unwrap()" in code:
            add(i, "SB001")
        if not is_bin and PANICKY.search(code) and not has_marker(lines, i, "INFALLIBLE"):
            add(i, "SB002")
        if UNSAFE.search(code) and not has_marker(lines, i, "SAFETY"):
            add(i, "SB003")
        if "#[allow(" in code or "#![allow(" in code:
            add(i, "SB004")
        if re.search(r"#!?\[expect\(", code) and "reason" not in raw:
            add(i, "SB005")
        if GLOB.search(code) and "use super::*" not in code:
            add(i, "SB006")
        if TODO.search(raw) and not ISSUE_REF.search(raw):
            add(i, "SB007")
        if not is_bin and PRINTS.search(code):
            add(i, "SB012")
        if "catch_unwind" in code:
            add(i, "SB013")
        if re.search(r"\bstatic\s+mut\b", code):
            add(i, "SB014")
        if POISON.search(code):
            add(i, "SB017")
        if re.match(r"^\s*use\s", code) and "{" in code:
            group = code[code.find("{") :]
            if re.search(r"[{,]\s*\w+::", group):
                add(i, "SB016")
        before = depth
        depth += code.count("{") - code.count("}")
        # impl/mod + fn body take two levels; flag each block opened beyond the limit.
        if depth > before and depth > NEST_MAX + 2:
            add(i, "SB018")
        if FN_SIG.match(code):
            sig, brace = signature_text(lines, i)
            params = params_of(sig)
            if len(params) > FN_MAX_PARAMS:
                add(i, "SB010")
            if len(params) >= 2 and any(re.search(r":\s*bool\b", p) for p in params):
                add(i, "SB011")
            if any(BAD_REF.search(p.split(":", 1)[-1]) for p in params):
                add(i, "SB015")
            if "{" in code_part(lines[brace]):
                if fn_body_length(lines, brace) > FN_MAX_LINES:
                    add(i, "SB008")
    return out


def rust_files(only: list[str] | None) -> list[Path]:
    if only:
        return [Path(p).resolve() for p in only if p.endswith(".rs") and Path(p).exists()]
    files = []
    for p in sorted(SERVER.glob("crates/*/src/**/*.rs")):
        parts = set(p.parts)
        if "target" in parts or "tests" in parts or p.name == "tests.rs" or p.name.endswith("_tests.rs"):
            continue
        files.append(p)
    return files


def clippy_counts(path: Path) -> Counter:
    counts: Counter = Counter()
    seen: set = set()
    for line in path.read_text(encoding="utf-8", errors="replace").splitlines():
        try:
            msg = json.loads(line)
        except json.JSONDecodeError:
            continue
        m = msg.get("message") or {}
        code = (m.get("code") or {}).get("code") or ""
        if msg.get("reason") != "compiler-message" or m.get("level") != "warning" or not code:
            continue
        spans = [s for s in m.get("spans", []) if s.get("is_primary")]
        if not spans:
            continue
        fname = spans[0]["file_name"]
        # --all-targets checks a lib twice (lib + its test harness): count each site once.
        site = (fname, spans[0]["line_start"], spans[0]["column_start"], code)
        if site in seen:
            continue
        seen.add(site)
        rel = "server/" + fname if not fname.startswith("server/") else fname
        counts[(rel, code)] += 1
    return counts


def tally(violations: list[Violation]) -> Counter:
    return Counter((v.path, v.rule) for v in violations)


def to_nested(counts: Counter) -> dict:
    nested: dict = defaultdict(dict)
    for (path, rule), n in sorted(counts.items()):
        nested[path][rule] = n
    return dict(nested)


def from_nested(nested: dict) -> Counter:
    return Counter({(p, r): n for p, rules in nested.items() for r, n in rules.items()})


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--files", nargs="*")
    ap.add_argument("--report", action="store_true")
    ap.add_argument("--update-baseline", action="store_true")
    ap.add_argument("--allow-increase", action="store_true")
    ap.add_argument("--clippy-json", type=Path)
    ap.add_argument("--summary", action="store_true", help="per-rule totals")
    args = ap.parse_args()

    files = rust_files(args.files)
    violations = [v for f in files for v in check_file(f)]
    current = tally(violations)
    if args.clippy_json:
        current.update(clippy_counts(args.clippy_json))

    if args.report:
        for v in violations:
            print(f"{v.path}:{v.line}: {v.rule} {RULES[v.rule]}\n    {v.text}")
    if args.summary or args.report:
        by_rule = Counter()
        for (_, rule), n in current.items():
            by_rule[rule] += n
        for rule, n in sorted(by_rule.items()):
            print(f"{rule:40s} {n:6d}  {RULES.get(rule, 'clippy')}")
        print(f"{'TOTAL':40s} {sum(by_rule.values()):6d}")
        return 0

    baseline = from_nested(json.loads(BASELINE.read_text())) if BASELINE.exists() else Counter()
    scope = {str(f.relative_to(ROOT)) for f in files}
    clippy_mode = args.clippy_json is not None

    def in_scope(key: tuple[str, str]) -> bool:
        path, rule = key
        if not clippy_mode and not rule.startswith("SB"):
            return False
        return path in scope or (clippy_mode and not rule.startswith("SB"))

    worse = {k: (baseline.get(k, 0), n) for k, n in current.items() if in_scope(k) and n > baseline.get(k, 0)}

    if args.update_baseline:
        if worse and not args.allow_increase:
            print("refusing to raise the baseline; fix these or pass --allow-increase with a PR reason:")
            for (p, r), (b, n) in sorted(worse.items()):
                print(f"  {p} {r}: {b} -> {n}")
            return 1
        # Entries for deleted/split files are dropped so their debt can't be "spent" elsewhere.
        merged = Counter({k: n for k, n in baseline.items() if not in_scope(k) and (ROOT / k[0]).exists()})
        merged.update({k: n for k, n in current.items() if in_scope(k)})
        BASELINE.write_text(json.dumps(to_nested(+merged), indent=1, sort_keys=True) + "\n")
        print(f"baseline written: {sum(merged.values())} recorded violations")
        return 0

    if worse:
        print("rust_lint: these files got worse than server/lint-baseline.json:")
        for (p, r), (b, n) in sorted(worse.items()):
            print(f"  {p}: {r} {b} -> {n}  ({RULES.get(r, 'clippy lint')})")
            for v in violations:
                if v.path == p and v.rule == r:
                    print(f"      {v.line}: {v.text}")
        print("See docs/RUST-STANDARDS.md. Fix the new violations; never raise the baseline casually.")
        return 1
    improved = sum(max(0, baseline.get(k, 0) - current.get(k, 0)) for k in baseline if in_scope(k))
    print(f"rust_lint: OK ({sum(n for k, n in current.items() if in_scope(k))} recorded, {improved} below baseline"
          + ("; run --update-baseline to lock in the improvement)" if improved else ")"))
    return 0


if __name__ == "__main__":
    sys.exit(main())
