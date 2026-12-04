# Scrybox Rust Coding Standards

Status: **binding** for every change under `server/`. Owner: engineering lead.
Enforced by `scripts/rust_lint.py` (custom rules, `SB###`) and by clippy through
`[workspace.lints]` + `server/clippy.toml`. Both use a **ratchet**: existing debt is
recorded in `server/lint-baseline.json`. A PR may not add a violation to any file. It
should remove some. The baseline only goes down.

Sources:
- [Google Rust Style Guide](https://google.github.io/styleguide/rustguide.html) (rules `G-*`).
- *Head First Design Patterns* (Freeman & Robson) (principles `P-*`, patterns section 6).
- Scrybox house rules (`H-*`), including the rust-anything gate bar from PR #169.

We are opinionated. Scrybox is **application code**. Google's API-design rules are a strong
recommendation here, not binding; the readability, safety and error rules are binding.
When a rule fights correctness or clarity, deviate with a comment saying why. Never deviate
silently.

---

## 1. Gates every PR must pass

| Gate | Command | Notes |
|---|---|---|
| Custom lint | `python3 scripts/rust_lint.py` | SB rules below; ratcheted, runs on the host in about 1 s |
| Clippy | `scripts/rust-lint.sh` (Docker) | `[workspace.lints]` + `clippy.toml`; ratcheted |
| Tests | `scripts/rust-test.sh --cardscan-data <dir>` (Docker target `rust-test`) | needs the real cardscan indexes; fails without them, never skips |
| Format | `rustfmt --edition 2021 --check <changed files>` | changed files only, never `cargo fmt --all` |

`python3 scripts/rust_lint.py --update-baseline` rewrites the baseline. It refuses to raise
any count unless you pass `--allow-increase`, and an increase needs a written reason in the PR.

---

## 2. Errors, panics and safety (binding)

- **H-ERR-1 / G "Reporting errors".** Use `Option` when the cause of a failure is obvious,
  `Result` when it is recoverable, and `panic!` only for a bug (a violated invariant).
  Bad input, I/O, network, the DB and image data are never bugs. *(SB001, SB002)*
- **H-ERR-2 / G "Prefer expect over unwrap".** No `.unwrap()` in production code. A
  justified panic is `.expect("why")` with a `// INFALLIBLE: <reason>` line directly
  above it. *(SB001, SB002)*
- **G "Prefer pattern matching over check-then-unwrap".** Write `if let` / `let … else`,
  never `if x.is_some() { x.unwrap() }`. *(clippy `unnecessary_unwrap`)*
- **H-ERR-3.** Never swallow an error with `let _ = fallible();` or `.ok();` without a
  comment saying why that is safe. *(clippy `let_underscore_must_use`)*
- **G "Handling poison".** Never reach inside a poisoned mutex (`PoisonError::into_inner`).
  Make the panic impossible instead: keep critical sections tiny and panic-free, or use a
  lock that has no poisoning. *(SB017)*
- **G "Don't call catch_unwind".** Banned. tower's `CatchPanic` at the HTTP edge is the one
  defence-in-depth exception. *(SB013)*
- **G "Unsafe code".** Use `unsafe` only when there is no safe way to do the job. Wrap it in
  a small safe abstraction. Every block gets `// SAFETY:` explaining why it is sound.
  *(SB003, clippy `undocumented_unsafe_blocks`)*
- **G "Use context strings to clarify assertions".** Every `assert!` in production code
  carries a message. *(clippy `missing_assert_message`)*
- **No `static mut`, no code before `main()`.** *(SB014)*

## 3. Code organisation (binding)

- **G "Name source files after the primary item".** A file named `deck.rs` holds `Deck`.
- **G "Don't implement APIs in non-leaf modules".** A `mod.rs`, or a module that declares
  submodules, holds declarations, re-exports and at most a little glue.
- **H-SIZE.** Files stay at or under 800 lines; above 1,500 is a hard fail for new files. Functions stay at
  or under 60 lines and fail above 80. At most 5 parameters; at 4 or more, introduce a
  parameter struct. Nesting depth is at most 4. *(SB008, SB009, SB010, SB018, clippy thresholds)*
- **G "Don't use glob imports".** Only `use super::*;` inside `mod tests` is allowed.
  *(SB006)*
- **G "A use statement imports from one module".** Write `use a::b::{C, D};`, never
  `use a::{b::C, d::E};`. *(SB016)*
- **G "Qualify calls to top-level functions with a module name".** Write
  `collection::insert(..)`, not a bare `insert(..)` imported from somewhere else. Types are
  imported and used unqualified (`Regex`, not `regex::Regex`).
- **G "Prefer locally-scoped trait imports".** Import a trait inside the function unless the
  whole file uses it.

## 4. Functions, types and APIs

- **G "Accept flexible references".** Take `&str`, `&[T]`, `&T`, `Option<&T>`, never
  `&String`, `&Vec<T>`, `&Box<T>` or `&Option<T>`. *(SB015, clippy `ptr_arg`,
  `borrowed_box`, `ref_option`)*
- **G "Prefer enum over bool in APIs".** No `bool` parameters on functions with 2 or more
  parameters; use a two-variant enum (`Mode::Preview`/`Mode::Apply`). *(SB011,
  clippy `fn_params_excessive_bools`)*
- **G "Prefer named fields over tuples".** Tuple structs are only for single-field
  newtypes. Return a named struct, not `(i64, String, bool)`.
- **G "Newtypes versus type aliases".** Use a newtype for any domain value that can be
  mixed up with another: `UserId`, `DeckId`, `ScryfallId`, `Cents`.
- **G "Prefer borrows over deep copies" / "Avoid Rc and Arc".** Use `.clone()` only when
  you really need an owned copy. Shared state goes through `AppState`, never through a new
  global. *(clippy `redundant_clone`, `needless_pass_by_value`)*
- **G "Implement known standard library traits".** Use `FromStr`, `From`/`TryFrom`,
  `Display` and `Default` instead of bespoke `parse`/`to_x`/`new_default` methods. *(clippy
  `should_implement_trait`, `new_without_default`)*
- **G "Use #[derive()] if possible".** No hand-written `Debug`/`Clone`/`PartialEq` that a
  derive could produce. *(clippy `derivable_impls`)*
- **G "Implement expected API sets together".** `len` comes with `is_empty`. *(clippy)*
- **G "#[must_use]".** Pure functions and builder-style return values get `#[must_use]`.
  *(clippy `must_use_candidate`)*
- **G naming.** Constructors are `new`, `new_with_x`, or `try_new` when they return a
  `Result`. Conversions are `as_` (cheap borrow), `to_` (costly), `into_` (consumes). Getters
  are `x()`/`x_mut()`, setters `set_x`; there is no `get_x`. Extension traits end in `Ext`.
  Lifetimes in types get descriptive names. No abbreviations except widely known ones
  (`id`, `url`, `db`, `http`, `ocr`).
- **H-NAME.** Banned vague names: `data`, `info`, `helper`, `manager`, `util(s)`, `stuff`,
  `thing`, `tmp`. *(clippy `disallowed_names`)*

## 5. Readability (G "Implementation concerns")

- **Don't overuse type inference.** Annotate `.into()`, `.parse()` and the results of long
  iterator chains.
- **Combinator chains.** No `for x in a.iter().filter(..).map(..)`: bind the chain to a
  named variable first. Avoid `for_each`; use a `for` loop. A chain that mutates outside
  state becomes a loop.
- **Use `format!`/`write!`** to join more than two strings.
- **Comments say why, not what.** Delete commented-out code. Every `TODO` names an issue:
  `// TODO(#123): …`. *(SB007)*
- **Logging goes through `tracing`.** No `println!`/`eprintln!`/`dbg!` in server code;
  `src/bin/*` dev tools are exempt. *(SB012, clippy `print_stdout`, `dbg_macro`)*
- **Macros are a last resort.** Prefer functions, then `macro_rules!`; no new proc macros.

## 6. Design principles and patterns (Head First Design Patterns)

These are review rules. A linter cannot prove good design, but reviewers must check them.

| Principle | What it means in Scrybox |
|---|---|
| **P-1 Encapsulate what varies** | Put the part that changes (price source, scan stage, import format) behind a trait or enum so the stable code doesn't change with it. |
| **P-2 Program to an interface** | Handlers depend on small traits or concrete services in `AppState`, not on SQL strings spread through route code. |
| **P-3 Favour composition over inheritance** | Structs hold collaborators. Never use `Deref` to fake a parent class. |
| **P-4 Loose coupling** | Modules talk through types and channels, not shared mutable globals. |
| **P-5 Open/Closed** | Add a variant or an impl; don't edit a working `match` ladder in five places. |
| **P-6 Dependency inversion** | Domain logic (deck rules, pricing, scan scoring) has no I/O; adapters (SQLite, HTTP, Scryfall) implement its ports. |
| **P-7 Least knowledge** | No `a.b().c().d()` reaching through internals; ask the direct collaborator. |
| **P-8 Hollywood principle** | Low-level code never calls up into high-level code; the scheduler or router calls hooks. |
| **P-9 Single responsibility** | One reason to change per type and per file. A file over 800 lines is a strong sign it has more than one. |

**Pattern selection rule:**
- A closed set of variants is an `enum` + `match`.
- An open or plugin set is a trait object.
- A hot path fixed at compile time uses generics.
- A one-off injection is a closure.

Name the pattern in the type's doc comment (`/// Strategy: …`). Never add a pattern
speculatively (YAGNI).

| Pattern | Use it in Scrybox when | Rust shape |
|---|---|---|
| Strategy | swappable algorithm (price source, sort scheme, OCR engine) | `trait PriceSource` + generic field or `Box<dyn>` |
| Observer | notifying many listeners (job progress, cache invalidation) | `tokio::sync::broadcast` / `watch` channels |
| Decorator | adding behaviour around a call (auth, ETag, gzip, rate limit) | tower `Layer`, or a wrapper implementing the same trait |
| Factory | choosing an implementation from config | `fn from_config(&Config) -> Box<dyn T>` or enum + `match` |
| Singleton | **avoid.** Build once in `main` and inject through `AppState`; if unavoidable use `OnceLock`, never `static mut` |
| Command | queued, undoable or logged actions (bulk edits, undo) | `enum Command { … }` with `apply`/`undo` |
| Adapter | wrapping a foreign API (Moxfield, Manabox, Scryfall) in our types | newtype implementing our trait |
| Facade | one simple entry to a subsystem (scan engine, local-scryfall) | one pub struct; internals `pub(crate)` |
| Template Method | fixed algorithm with variable steps (import pipelines) | trait with a provided method calling hook methods |
| Iterator | walking our collections | `impl Iterator<Item = &T>`, not exposing the `Vec` |
| Composite | trees (query AST, deck sections) | recursive `enum` |
| State | lifecycles (job states, deck checkout) | `enum` + transitions, or typestate |
| Builder | 4 or more optional parameters | `XBuilder` with `build() -> Result<X, E>` |

**Anti-patterns rejected in review:**
- god files and functions
- `util.rs` grab-bags
- stringly-typed status fields
- boolean flag parameters
- the same SQL copy-pasted across handlers
- `clone()` to quiet the borrow checker
- `Deref` used to fake inheritance
- new globals

## 7. Lint rule reference (`scripts/rust_lint.py`)

Applies to production code only: everything in `server/crates/**/src` before the first
`#[cfg(test)]`. It excludes `tests/`, `benches/` and `examples/`; `src/bin/` is exempt
from SB001, SB002 and SB012.

| Rule | Check |
|---|---|
| SB001 | `.unwrap()` |
| SB002 | `.expect(`, `panic!`, `unreachable!`, `todo!`, `unimplemented!` without `// INFALLIBLE:` within the 3 lines above |
| SB003 | `unsafe` without `// SAFETY:` within the 3 lines above |
| SB004 | `#[allow(…)]` (use `#[expect(…, reason = "…")]`) |
| SB005 | `#[expect(…)]` without `reason =` |
| SB006 | glob import other than `use super::*` |
| SB007 | `TODO`/`FIXME`/`XXX` without `#<issue>` or a URL |
| SB008 | function longer than 80 lines |
| SB009 | file longer than 1,500 lines |
| SB010 | function with more than 5 parameters |
| SB011 | `bool` parameter on a function with 2 or more parameters |
| SB012 | `println!`/`eprintln!`/`print!`/`dbg!` outside `src/bin/` |
| SB013 | `catch_unwind` |
| SB014 | `static mut` |
| SB015 | `&String`, `&Vec<`, `&Box<`, `&Option<` in a parameter list |
| SB016 | nested path inside a `use {…}` group |
| SB017 | reaching into a poisoned lock (`into_inner()` on a lock error) |
| SB018 | nesting deeper than 6 levels (by indentation) |

Clippy enforces the rest (pedantic plus selected restriction lints) through
`[workspace.lints]` in `server/Cargo.toml`, with thresholds in `server/clippy.toml`.

## 8. Review checklist (paste into PRs)

- [ ] `rust_lint.py` is green and the baseline went down (or stayed flat with a reason)
- [ ] Clippy ratchet is green; Docker tests are green
- [ ] No new panics on fallible paths; every `expect` has `INFALLIBLE`; every `unsafe` has `SAFETY`
- [ ] Functions are small, take few parameters, and have no bool flags; files have one responsibility
- [ ] Names follow the G naming rules; no vague names
- [ ] Each pattern was chosen by the selection rule and is named in its doc comment
- [ ] Domain logic has no I/O; handlers are thin
- [ ] Behaviour is unchanged unless the PR says otherwise, with tests
