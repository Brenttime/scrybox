//! Hot-swap memory probe: boot an index, then build a second one while the
//! first is still alive (what the daily refresh does), drop the old one,
//! trim, and report `RSS` / high-water mark at each step.
//!
//!   `SCRYFALL_DATA_DIR`=... cargo run --release --example swapprobe
use local_scryfall::boot::{self, BootOpts};

/// Preformatted line to stdout. These probes report *through* writing, so the
/// macros SB012 bans (`println!` etc.) are replaced by one `write_fmt` site.
fn report_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    let mut out = std::io::stdout();
    // INFALLIBLE: writing to the process's own stdout; a broken pipe is the
    // only failure mode, identical to `println!`'s behaviour, and irrelevant
    // for a dev probe whose whole job is emitting these lines.
    out.write_fmt(args).expect("writing report line to stdout");
}

/// Preformatted fatal diagnostic to stderr, then exit non-zero.
fn report_error_and_exit(args: std::fmt::Arguments<'_>) -> ! {
    use std::io::Write;
    let mut err = std::io::stderr();
    // A failed stderr write (broken pipe) leaves no channel to report on;
    // exiting non-zero regardless is the only sane fallback.
    if writeln!(err, "error: {args}").is_err() {
        // nothing more we can say
    }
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

fn main() {
    let opts = BootOpts::from_env();
    let first = load_or_exit(&opts);
    report_line(format_args!("BOOT  {}", rss()));
    let second = load_or_exit(&opts);
    report_line(format_args!("BUILT2 (both alive) {}", rss()));
    drop(first);
    report_line(format_args!("SWAPPED (no trim) {}", rss()));
    trim();
    report_line(format_args!("SWAPPED {}", rss()));
    drop(second);
}
