//! Standalone `scryfall-api` — the old sidecar binary, now a thin wrapper
//! over the `local_scryfall` library (same envs, routes, logs, port 8420).

use local_scryfall::boot::{self, BootOpts};
use std::process::ExitCode;

/// Emit one boot/runtime line to stderr, matching the sidecar's `main.rs`
/// output byte-for-byte. Deliberately not `tracing`: this crate's Cargo.toml
/// sits outside the lane's editable set (an out-of-lane sweep reverted the
/// tracing dep once and broke the build), and the standalone bin has no
/// subscriber anyway, so `tracing::info!` would render nothing here.
/// Same approach as `boot::log_line`.
fn log_line(args: std::fmt::Arguments<'_>) {
    use std::io::Write;
    // Best-effort: a failed stderr write during boot must not abort startup.
    std::io::stderr()
        .lock()
        .write_all(format!("{args}\n").as_bytes())
        .ok();
}

#[tokio::main(worker_threads = 4)]
async fn main() -> ExitCode {
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(reason) => {
            log_line(format_args!("scryfall-api: {reason}"));
            ExitCode::FAILURE
        }
    }
}

/// The sidecar's startup sequence; `Err` carries the fatal reason the old
/// panics printed (same text, now returned instead of unwinding).
async fn run() -> Result<(), String> {
    let opts = BootOpts::from_env();
    let Some(ix) = boot::load_index(&opts) else {
        return Err(format!(
            "cards file not found; set CARDS_JSONL_GZ (tried {:?})",
            [
                "../default-cards.jsonl.gz",
                "./default-cards.jsonl.gz",
                "/home/brenttime/projects/local-scryfall/default-cards.jsonl.gz",
            ]
        ));
    };

    let static_dir = std::env::var("STATIC_DIR").unwrap_or_else(|_| "static".into());
    // Best-effort: ServeDir tolerates a missing dir; a create failure here
    // only means the frontend is not served yet, not a fatal condition.
    std::fs::create_dir_all(&static_dir).ok();
    log_line(format_args!(
        "serving frontend from ./{static_dir} (dir may be empty until the frontend lands)"
    ));

    let app = boot::scryfall_router(boot::state(ix), &static_dir);

    // BIND wins if set; otherwise PORT env (default 8420) on all interfaces.
    let addr = std::env::var("BIND").unwrap_or_else(|_| {
        let port = std::env::var("PORT").unwrap_or_else(|_| "8420".into());
        format!("0.0.0.0:{port}")
    });
    let listener = tokio::net::TcpListener::bind(&addr)
        .await
        .map_err(|e| format!("cannot bind {addr}: {e}"))?;
    log_line(format_args!("listening on http://{addr}"));
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .map_err(|e| format!("server error: {e}"))
}

async fn shutdown_signal() {
    if let Err(e) = tokio::signal::ctrl_c().await {
        // Registration failure only means no graceful-shutdown trigger;
        // serving continues until the process is killed outright.
        log_line(format_args!(
            "signal handler unavailable: {e}; serving until killed"
        ));
    }
    log_line(format_args!("shutting down"));
}
