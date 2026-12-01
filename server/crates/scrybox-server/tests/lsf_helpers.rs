//! Pure helpers of the in-process local-Scryfall wiring (`lsf.rs`,
//! `lsf_data.rs`): sentinel URL/URI recognition, bulk-file integrity check,
//! data fingerprint and the env-driven routing decisions. No network.
#![expect(
    clippy::unwrap_used,
    reason = "integration test crate: unwrap/panic is the assertion (RUST-STANDARDS tests policy)"
)]

use std::io::Write;

use axum::http::Uri;
use flate2::write::GzEncoder;
use flate2::Compression;

use scrybox_server::lsf::{self, INPROC_BASE};
use scrybox_server::lsf_data::gzip_ok;

#[test]
fn inproc_url_needs_the_exact_sentinel_authority() {
    for (url, want) in [
        ("http://scryfall-local.inproc", true),
        ("http://scryfall-local.inproc/cards/search?q=x", true),
        ("http://scryfall-local.inproc?q=x", true),
        // a longer host that merely starts with the sentinel is not it
        ("http://scryfall-local.inproc.evil.test/cards", false),
        ("http://scryfall-local.inprocx", false),
        ("http://scryfall-local:8420/cards/search", false),
        ("https://api.scryfall.com/cards/search", false),
        ("", false),
    ] {
        assert_eq!(lsf::is_inproc_url(url), want, "{url:?}");
    }
    for (uri, want) in [
        ("http://scryfall-local.inproc/x", true),
        ("http://SCRYFALL-LOCAL.INPROC/x", true),
        ("http://scryfall-local:8420/x", false),
        ("/cards/search", false),
    ] {
        assert_eq!(
            lsf::is_inproc_uri(&uri.parse::<Uri>().unwrap()),
            want,
            "{uri}"
        );
    }
}

#[test]
fn gzip_ok_rejects_missing_and_truncated_streams() {
    let dir = tempfile::tempdir().unwrap();
    let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
    enc.write_all(&b"{\"name\":\"Island\"}\n".repeat(2000))
        .unwrap();
    let good = enc.finish().unwrap();

    let ok = dir.path().join("ok.jsonl.gz");
    std::fs::write(&ok, &good).unwrap();
    assert!(gzip_ok(&ok));

    let cut = dir.path().join("cut.jsonl.gz");
    std::fs::write(&cut, &good[..good.len() / 2]).unwrap();
    assert!(
        !gzip_ok(&cut),
        "a truncated download must not reach the loader"
    );

    let junk = dir.path().join("junk.jsonl.gz");
    std::fs::write(&junk, b"not gzip at all").unwrap();
    assert!(!gzip_ok(&junk));

    assert!(!gzip_ok(&dir.path().join("missing.gz")));
}

#[test]
fn fingerprint_lists_only_present_index_inputs() {
    let dir = tempfile::tempdir().unwrap();
    assert!(lsf::fingerprint(dir.path()).is_empty());
    std::fs::write(dir.path().join("default-cards.jsonl.gz"), b"12345").unwrap();
    std::fs::write(dir.path().join("oracle-tags.jsonl.gz"), b"1").unwrap();
    // files that do not shape the index are ignored
    std::fs::write(dir.path().join("unrelated.gz"), b"xxxxxxxx").unwrap();
    let fp = lsf::fingerprint(dir.path());
    let mut got: Vec<(String, u64)> = fp
        .iter()
        .map(|(p, len, _)| (p.file_name().unwrap().to_string_lossy().into_owned(), *len))
        .collect();
    // which inputs are listed matters, not their enumeration order
    got.sort();
    assert_eq!(
        got,
        [
            ("default-cards.jsonl.gz".to_string(), 5),
            ("oracle-tags.jsonl.gz".to_string(), 1)
        ]
    );
    assert!(fp.iter().all(|(_, _, mtime)| *mtime > 0));
    // unchanged inputs -> same fingerprint (no spurious hot reload)
    assert_eq!(lsf::fingerprint(dir.path()), fp);
    // a changed file changes the fingerprint (drives the hot reload)
    std::fs::write(dir.path().join("oracle-tags.jsonl.gz"), b"12").unwrap();
    assert_ne!(lsf::fingerprint(dir.path()), fp);
}

/// One function: these helpers read process-global env.
#[test]
fn env_routing_decisions() {
    for k in [
        "SCRYBOX_LSF",
        "SCRYBOX_LSF_DATA_DIR",
        "SCRYFALL_DATA_DIR",
        "LOCAL_SCRYFALL_URL",
        "SCRYBOX_LSF_HOST",
    ] {
        std::env::remove_var(k);
    }
    // nothing configured: no engine, compose default, no sidecar walk base
    assert_eq!(lsf::configured_data_dir(), None);
    assert_eq!(lsf::local_scryfall_url(), "http://scryfall-local:8420");
    assert_eq!(lsf::resolve_sidecar_url(None), None);
    assert_eq!(lsf::inproc_host_header(), "scryfall-local:8420");

    // the sidecar's own env enables the engine
    std::env::set_var("SCRYFALL_DATA_DIR", "/data/b");
    assert_eq!(
        lsf::configured_data_dir().unwrap().to_str(),
        Some("/data/b")
    );
    // SCRYBOX_LSF_DATA_DIR wins over it
    std::env::set_var("SCRYBOX_LSF_DATA_DIR", "  /data/a  ");
    assert_eq!(
        lsf::configured_data_dir().unwrap().to_str(),
        Some("/data/a")
    );
    assert_eq!(lsf::local_scryfall_url(), INPROC_BASE);
    assert_eq!(lsf::resolve_sidecar_url(None).as_deref(), Some(INPROC_BASE));
    // an explicit sidecar URL keeps the HTTP fallback
    assert_eq!(
        lsf::resolve_sidecar_url(Some("http://side:8420".into())).as_deref(),
        Some("http://side:8420")
    );
    std::env::set_var("LOCAL_SCRYFALL_URL", "http://elsewhere:9000/");
    assert_eq!(lsf::local_scryfall_url(), "http://elsewhere:9000");

    // every off spelling disables the engine despite a data dir
    for off in ["off", "0", "false", "none"] {
        std::env::set_var("SCRYBOX_LSF", off);
        assert_eq!(lsf::configured_data_dir(), None, "{off}");
        assert!(!lsf::inproc_configured(), "{off}");
    }
    std::env::set_var("SCRYBOX_LSF", "on");
    assert!(lsf::inproc_configured());

    std::env::set_var("SCRYBOX_LSF_HOST", "portal.test:1");
    assert_eq!(lsf::inproc_host_header(), "portal.test:1");
    // blank values count as unset
    std::env::set_var("SCRYBOX_LSF_HOST", "   ");
    assert_eq!(lsf::inproc_host_header(), "scryfall-local:8420");
}
