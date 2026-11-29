//! Run the Rust migration ladder against an arbitrary DB file — the
//! DB-diff harness entry for unit 4 (Lane B brief): `cargo run --release
//! --example migrate-tool -- <db-path>` then dump/compare against the Node
//! twin (bench/mig-node-baseline.cjs) on a sibling copy.
//!
//! Env mirrors main.rs: `DEFAULT_ADMIN_PASSWORD`, `CV_MODEL_DIR`.

use std::io::Write;
use std::path::Path;
use std::path::PathBuf;

/// Migration options from the environment, mirroring main.rs.
fn build_opts() -> scrybox_server::migrations::MigOpts {
    scrybox_server::migrations::MigOpts {
        admin_password: std::env::var("DEFAULT_ADMIN_PASSWORD")
            .ok()
            .filter(|s| !s.is_empty()),
        model_dir: std::env::var_os("CV_MODEL_DIR").map(PathBuf::from),
        user_art_dir: None,
    }
}

/// One-line report of a completed migration ladder. Emitted raw on stdout
/// (not via tracing): the DB-diff harness against the Node twin
/// (bench/mig-node-baseline.cjs) compares this line verbatim, like
/// scanmatch's raw round lines.
fn log_report(rep: &scrybox_server::migrations::MigReport) {
    let line = format!(
        "migrations ok: skipped={} seeded_admin={} removed_models={} removed_art={}",
        rep.skipped, rep.seeded_admin, rep.removed_models, rep.removed_art
    );
    if let Err(e) = writeln!(std::io::stdout(), "{line}") {
        tracing::error!("cannot write report line: {e}");
        std::process::exit(4);
    }
}

fn main() {
    tracing_subscriber::fmt()
        .with_max_level(tracing::Level::INFO)
        .init();
    let Some(path) = std::env::args().nth(1) else {
        tracing::error!("usage: migrate-tool <db-path>");
        std::process::exit(2);
    };
    let opts = build_opts();
    match scrybox_server::migrations::run_boot_migration(Path::new(&path), &opts) {
        Ok(rep) => log_report(&rep),
        Err(e) => {
            tracing::error!("migrations failed: {e}");
            std::process::exit(3);
        }
    }
}
