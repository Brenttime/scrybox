//! Hot-swap memory probe: boot an index, then build a second one while the
//! first is still alive (what the daily refresh does), drop the old one,
//! trim, and report `RSS` / high-water mark at each step.
//!
//!   `SCRYFALL_DATA_DIR`=... cargo run --release --example swapprobe
use local_scryfall::boot::{self, BootOpts};

/// One newline-terminated line to stdout. These probes report *through*
/// writing, so the macros SB012 bans (`println!` etc.) are replaced by one
/// `writeln!` site; the newline that `println!` used to add is explicit here.
/// A failed write (e.g. broken pipe when piping to `head`) is surfaced by
/// `main` as a non-zero exit.
fn report_line(args: std::fmt::Arguments<'_>) -> std::io::Result<()> {
    use std::io::Write;
    writeln!(std::io::stdout(), "{args}")
}

/// Preformatted fatal diagnostic to stderr, then exit non-zero.
fn report_error_and_exit(args: std::fmt::Arguments<'_>) -> ! {
    use std::io::Write;
    // The diagnostic may legitimately be lost (closed stderr, broken pipe);
    // there is no channel left to report that through, so the non-zero exit
    // code is the only remaining signal and is emitted regardless.
    #[expect(
        clippy::let_underscore_must_use,
        reason = "deliberately discarding the stderr write result: no channel left to report a lost diagnostic"
    )]
    #[expect(
        let_underscore_drop,
        reason = "same: the discarded IoResult has a destructor but is intentionally unobserved"
    )]
    let _ = writeln!(std::io::stderr(), "error: {args}");
    std::process::exit(1);
}

fn rss() -> String {
    std::fs::read_to_string("/proc/self/status")
        .unwrap_or_default()
        .lines()
        .filter(|line| line.starts_with("VmRSS") || line.starts_with("VmHWM"))
        .map(|line| {
            line.split_whitespace()
                .take(2)
                .collect::<Vec<_>>()
                .join(" ")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn trim() {
    extern "C" {
        fn malloc_trim(pad: usize) -> i32;
    }
    // SAFETY: glibc malloc_trim has no preconditions.
    unsafe {
        malloc_trim(0);
    }
}

fn load_or_exit(opts: &BootOpts) -> local_scryfall::index::Index {
    let Some(index) = boot::load_index(opts) else {
        report_error_and_exit(format_args!("card data not found — set SCRYFALL_DATA_DIR"));
    };
    index
}

fn main() -> std::io::Result<()> {
    let opts = BootOpts::from_env();
    let first = load_or_exit(&opts);
    report_line(format_args!("BOOT  {}", rss()))?;
    let second = load_or_exit(&opts);
    report_line(format_args!("BUILT2 (both alive) {}", rss()))?;
    drop(first);
    report_line(format_args!("SWAPPED (no trim) {}", rss()))?;
    trim();
    report_line(format_args!("SWAPPED {}", rss()))?;
    drop(second);
    Ok(())
}
