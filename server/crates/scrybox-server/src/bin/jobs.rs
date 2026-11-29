//! One-shot job runner for the DB-diff harness and ops (`scrybox-jobs`).
//!
//!   scrybox-jobs <sets-sync|price-sweep> [--force]
//!
//! Reads `SCRYBOX_DB_PATH` (the DB copy to work on) and the Scryfall env the
//! server uses (`LOCAL_SCRYFALL_*`, `SCRYFALL_BASE_URL` for harnesses,
//! `SCRYFALL_GAP_SCALE`). Prints a JSON summary line; exit 0 on success.

use rusqlite::Connection;
use scrybox_server::scry_jobs;
use scrybox_server::scryfall::Scry;
use scrybox_server::scryfall::ScryEnv;
use serde_json::Value;

/// The per-job summary JSON the runner prints on success.
enum JobOutcome {
    SetsSync(usize),
    PriceSweep(scry_jobs::SweepOutcome),
}

impl JobOutcome {
    fn report(&self) -> Value {
        match self {
            JobOutcome::SetsSync(sets) => serde_json::json!({ "job": "sets-sync", "sets": sets }),
            JobOutcome::PriceSweep(o) => serde_json::json!({
                "job": "price-sweep",
                "swept": o.swept,
                "asked": o.asked,
                "priced": o.priced,
                "not_found": o.not_found,
                "estimates_changed": o.estimates_changed,
                "floors_filled": o.floors_filled,
            }),
        }
    }
}

/// The two supported jobs; `--force` is read from the argv by the caller.
#[derive(Clone, Copy)]
enum Job {
    SetsSync,
    PriceSweep,
}

impl Job {
    fn parse(raw: &str) -> Option<Job> {
        match raw {
            "sets-sync" => Some(Job::SetsSync),
            "price-sweep" => Some(Job::PriceSweep),
            _ => None,
        }
    }
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    let prog = args.first().map(String::as_str).unwrap_or("scrybox-jobs");
    let raw_job = args.get(1).map(String::as_str).unwrap_or("");
    let Some(job) = Job::parse(raw_job) else {
        usage_fail(
            prog,
            &format!("unknown job {raw_job:?} (want sets-sync|price-sweep)"),
        );
    };
    let force = args.iter().any(|a| a == "--force");
    let db = std::env::var("SCRYBOX_DB_PATH").unwrap_or_else(|_| {
        usage_fail(prog, "SCRYBOX_DB_PATH is required");
    });
    let conn = Connection::open(&db).unwrap_or_else(|e| {
        usage_fail(prog, &format!("open {db}: {e}"));
    });
    #[expect( clippy::print_stderr, reason = "one-shot CLI binary: stderr is the human diagnostics channel (no subscriber); docs/RUST-STANDARDS.md exempts src/bin/*" )]
    if let Err(e) = conn.busy_timeout(std::time::Duration::from_millis(10_000)) {
        eprintln!("{prog}: busy_timeout: {e}");
    }
    let scry = Scry::new(ScryEnv::from_env());
    let outcome = match job {
        Job::SetsSync => match scry_jobs::fetch_and_cache_sets(&conn, &scry, force).await {
            Ok(n) => JobOutcome::SetsSync(n),
            Err(e) => fail(prog, &format!("sets-sync: {e}")),
        },
        Job::PriceSweep => match scry_jobs::update_collection_prices(&conn, &scry, force).await {
            Ok(o) => JobOutcome::PriceSweep(o),
            Err(e) => fail(prog, &format!("price-sweep: {e}")),
        },
    };
    #[expect( clippy::print_stdout, reason = "stdout is the machine-readable JSON summary line contract (parsed by the DB-diff harness)" )]
    println!("{}", outcome.report());
}

/// CLI diagnostics channel: this binary has no tracing subscriber and its
/// stdout is the JSON summary line contract, so errors go to stderr verbatim.
#[expect( clippy::print_stderr, reason = "one-shot CLI binary: stderr is the human diagnostics channel (no subscriber); docs/RUST-STANDARDS.md exempts src/bin/*" )]
fn exit_with(prog: &str, code: i32, msg: &str) -> ! {
    eprintln!("{prog}: {msg}");
    std::process::exit(code);
}

/// Job execution failure (historical exit code 1).
fn fail(prog: &str, msg: &str) -> ! {
    exit_with(prog, 1, msg)
}

/// Invocation/environment failure (historical exit code 2).
fn usage_fail(prog: &str, msg: &str) -> ! {
    exit_with(prog, 2, msg)
}
