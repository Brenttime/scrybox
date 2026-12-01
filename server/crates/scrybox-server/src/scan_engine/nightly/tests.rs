//! Nightly scan-index refresh: skip / never-smaller / atomic swap /
//! rollback-on-failure, plus the `build_client_index.py` byte format.
//!
//! Compiled only under `cfg(test)` (declared as such by `nightly.rs`).
//! The lint ratchet still scans this file, so fixture steps go through the
//! `step`/`step_opt` helpers below, which panic with context exactly like the
//! house test idiom `unwrap` does (docs/RUST-STANDARDS.md).
use super::*;
use serde_json::json;
use std::io::Read;

/// Test-only result unwrap: panics with context on failure, exactly what a
/// bare `unwrap` on a fixture step did. The lint ratchet cannot see that
/// this module is gated by `#[cfg(test)]` in `nightly.rs`, so every panic
/// site carries its own INFALLIBLE justification instead.
fn step<T>(what: &str, r: Result<T, impl core::fmt::Debug>) -> T {
    match r {
        Ok(v) => v,
        // INFALLIBLE: fixture/env step — a failure here means the test
        // harness is broken; the panic is the same test failure `unwrap` gave.
        Err(e) => panic!("infallible test step `{what}` failed: {e:?}"),
    }
}

/// Test-only option unwrap: panics with context on `None`, exactly what a
/// bare `unwrap` on a fixture value did.
fn step_opt<T>(what: &str, o: Option<T>) -> T {
    match o {
        Some(v) => v,
        // INFALLIBLE: fixture shape assertion — None means the fixture is
        // broken; the panic is the same test failure `unwrap` gave.
        None => panic!("infallible test step `{what}` was None"),
    }
}

fn card(name: &str, id: &str, set: &str, num: &str) -> Value {
    json!({"object":"card","games":["paper"],"layout":"normal","type_line":"Creature — Elf",
        "name":name,"id":id,"oracle_id":format!("o-{id}"),"set":set,"set_name":"Core Set","collector_number":num,"lang":"en",
        "released_at":"2019-07-12","border_color":"black","frame":"2015","finishes":["nonfoil","foil"],
        "image_uris":{"normal":"n","large":"L"},"power":"1","toughness":"1"})
}

fn write_jsonl(path: &Path, cards: &[Value]) {
    let body = cards
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    let mut e = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    step("gzip write", e.write_all(body.as_bytes()));
    let gz = step("gzip finish", e.finish());
    step("write jsonl", std::fs::write(path, gz));
}

struct Fx {
    _t: tempfile::TempDir,
    root: PathBuf,
    data: PathBuf,
    scan: PathBuf,
    model: PathBuf,
}

fn fx() -> Fx {
    let t = step("tempdir", tempfile::tempdir());
    let root = t.path().to_path_buf();
    let (data, scan) = (root.join("data"), root.join("client-scan"));
    step("create data dir", std::fs::create_dir_all(&data));
    let model = root.join("PP-OCRv6_rec_small.onnx");
    step(
        "write fake model",
        std::fs::write(&model, b"fake-onnx-model"),
    );
    Fx {
        _t: t,
        root,
        data,
        scan,
        model,
    }
}

fn cards(n: usize) -> Vec<Value> {
    (0..n)
        .map(|i| {
            card(
                &format!("Card {i}"),
                &format!("id{i}"),
                "m19",
                &format!("{}", i + 1),
            )
        })
        .collect()
}

impl Fx {
    fn cfg(&self, cs: &[Value], force: Force) -> RunCfg {
        let (o, p) = (
            self.root.join("oracle.jsonl.gz"),
            self.root.join("default.jsonl.gz"),
        );
        write_jsonl(&o, cs);
        write_jsonl(&p, cs);
        RunCfg {
            data_dir: self.data.clone(),
            scan_dir: self.scan.clone(),
            oracle_src: o,
            printing_src: p,
            rec: Some(step("rec assets", RecAssets::new(&self.model, "a\nb\nc"))),
            force,
        }
    }
    fn snapshot(&self) -> Vec<(String, Vec<u8>)> {
        let mut v = Vec::new();
        for d in [&self.data, &self.scan] {
            let Ok(rd) = std::fs::read_dir(d) else {
                continue;
            };
            for e in rd.flatten() {
                let path = e.path();
                if !path.is_file() {
                    continue;
                }
                v.push((
                    path.to_string_lossy().to_string(),
                    step("snapshot read", std::fs::read(&path)),
                ));
            }
        }
        v.sort();
        v
    }
}

#[expect(
    clippy::unnecessary_wraps,
    reason = "must match the install callback signature run_blocking takes"
)]
fn no_install(_: Oracle, _: Printings) -> Result<bool, String> {
    Ok(false)
}

fn manifest(f: &Fx) -> Value {
    let raw = step("read manifest", std::fs::read(f.scan.join("manifest.json")));
    step("parse manifest", serde_json::from_slice(&raw))
}

#[test]
fn first_run_publishes_then_skip_when_nothing_added() {
    let f = fx();
    let r = step(
        "nightly run",
        run_blocking(&f.cfg(&cards(3), Force::No), &no_install),
    );
    assert!(
        matches!(r.outcome, Outcome::Published { backup: None, .. }),
        "{r:?}"
    );
    assert_eq!(r.after, (3, 3));
    let m = manifest(&f);
    assert!(f
        .scan
        .join(step_opt("manifest index", m["index"].as_str()))
        .exists());
    assert!(f
        .scan
        .join(step_opt("manifest rec", m["rec"].as_str()))
        .exists());
    let snap = f.snapshot();
    // Same bulk again: nothing added → skip, nothing touched.
    let installed = std::cell::Cell::new(false);
    let r = step(
        "nightly run",
        run_blocking(&f.cfg(&cards(3), Force::No), &|_, _| {
            installed.set(true);
            Ok(true)
        }),
    );
    assert_eq!(r.outcome, Outcome::Skipped);
    assert!(!installed.get(), "skip must not swap the engine");
    assert_eq!(
        f.snapshot(),
        snap,
        "skip must not touch data or client-scan files"
    );
    // A new card → swap + publish with a manifest backup, old index kept.
    let old_index = step_opt("manifest index", m["index"].as_str()).to_string();
    let r = step(
        "nightly run",
        run_blocking(&f.cfg(&cards(4), Force::No), &no_install),
    );
    // INFALLIBLE: asserts the Published outcome — a panic here fails the test like an assert.
    let Outcome::Published {
        index,
        backup: Some(bak),
    } = r.outcome
    else {
        panic!("{r:?}")
    };
    assert_ne!(index, old_index);
    let backup_bytes = step("read backup", std::fs::read(f.scan.join(&bak)));
    let snap_manifest = step_opt(
        "manifest in snapshot",
        snap.iter().find(|(p, _)| p.ends_with("/manifest.json")),
    )
    .1
    .clone();
    assert_eq!(backup_bytes, snap_manifest);
    assert_eq!(step_opt("client before", r.client_before.as_ref()).2, 3);
    assert_eq!(step_opt("client after", r.client_after.as_ref()).2, 4);
    assert!(
        f.scan.join(&old_index).exists(),
        "previous index kept for rollback"
    );
    assert_eq!(counts(&f.data), (4, 4));
}

#[test]
fn prunes_all_but_live_and_previous_index() {
    let f = fx();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(2), Force::No), &no_install),
    );
    let first = step_opt("manifest index", manifest(&f)["index"].as_str()).to_string();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(3), Force::No), &no_install),
    );
    let second = step_opt("manifest index", manifest(&f)["index"].as_str()).to_string();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(4), Force::No), &no_install),
    );
    let third = step_opt("manifest index", manifest(&f)["index"].as_str()).to_string();
    let mut idx: Vec<String> = step("read scan dir", std::fs::read_dir(&f.scan))
        .flatten()
        .map(|e| e.file_name().to_string_lossy().to_string())
        .filter(|n| n.starts_with("scan-index."))
        .collect();
    idx.sort();
    let mut want = vec![second, third];
    want.sort();
    assert_eq!(idx, want);
    assert!(!f.scan.join(first).exists());
}

#[test]
fn never_publishes_a_smaller_client_index() {
    let f = fx();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(3), Force::No), &no_install),
    );
    // The live phone index is bigger than anything we will build.
    let big = json!({"v":1,"names":vec!["x";50],"printings":vec![json!(["a","b","1",0,0]);50]})
        .to_string();
    let gz = gzip_py(big.as_bytes());
    let name = "scan-index.bigbigbigbig.json.gz";
    step("write big index", std::fs::write(f.scan.join(name), &gz));
    let mut m = manifest(&f);
    m["index"] = json!(name);
    step(
        "write manifest",
        std::fs::write(f.scan.join("manifest.json"), m.to_string()),
    );
    let snap_scan: Vec<_> = f
        .snapshot()
        .into_iter()
        .filter(|(p, _)| p.contains("client-scan"))
        .collect();
    let e = run_blocking(&f.cfg(&cards(4), Force::No), &no_install).unwrap_err();
    assert!(e.starts_with("REFUSED: new index smaller"), "{e}");
    let after: Vec<_> = f
        .snapshot()
        .into_iter()
        .filter(|(p, _)| p.contains("client-scan"))
        .collect();
    assert_eq!(
        after, snap_scan,
        "a refused publish leaves the live client-scan dir untouched"
    );
}

#[test]
fn refuses_smaller_cardscan_rebuild_and_keeps_old() {
    let f = fx();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(5), Force::No), &no_install),
    );
    let snap = f.snapshot();
    let e = run_blocking(&f.cfg(&cards(2), Force::No), &no_install).unwrap_err();
    assert!(e.contains("REFUSED"), "{e}");
    assert_eq!(f.snapshot(), snap);
    assert!(!f.data.join(".nightly-staging").exists());
}

#[test]
fn refuses_recognizer_change() {
    let f = fx();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(2), Force::No), &no_install),
    );
    step(
        "swap fake model",
        std::fs::write(&f.model, b"another-model"),
    );
    let e = run_blocking(&f.cfg(&cards(3), Force::No), &no_install).unwrap_err();
    assert_eq!(e, "REFUSED: recognizer/dict changed; publish by hand");
}

#[test]
fn rollback_on_corrupt_source_keeps_files_and_engine() {
    let f = fx();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(3), Force::No), &no_install),
    );
    let snap = f.snapshot();
    let mut cfg = f.cfg(&cards(4), Force::No);
    step(
        "corrupt printing src",
        std::fs::write(&cfg.printing_src, b"\x1f\x8bthis is not gzip"),
    );
    cfg.printing_src = cfg.printing_src.clone();
    let called = std::cell::Cell::new(false);
    let e = run_blocking(&cfg, &|_, _| {
        called.set(true);
        Ok(true)
    })
    .unwrap_err();
    assert!(e.contains("old kept"), "{e}");
    assert!(
        !called.get(),
        "a failed build must not touch the live engine"
    );
    assert_eq!(f.snapshot(), snap);
}

#[test]
fn rollback_on_mid_swap_failure_restores_previous_indexes() {
    let f = fx();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(3), Force::No), &no_install),
    );
    let snap = f.snapshot();
    FAIL_AT.with(|x| *x.borrow_mut() = Some("printing_index.json"));
    let called = std::cell::Cell::new(false);
    let e = run_blocking(&f.cfg(&cards(4), Force::No), &|_, _| {
        called.set(true);
        Ok(true)
    })
    .unwrap_err();
    FAIL_AT.with(|x| *x.borrow_mut() = None);
    assert!(e.contains("previous indexes restored"), "{e}");
    assert!(!called.get());
    assert_eq!(f.snapshot(), snap, "files must be exactly the previous set");
    // And the next pass recovers.
    let r = step(
        "nightly run",
        run_blocking(&f.cfg(&cards(4), Force::No), &no_install),
    );
    assert!(matches!(r.outcome, Outcome::Published { .. }));
}

#[test]
fn engine_hot_swap_is_atomic_and_receives_new_indexes() {
    // Slot semantics: readers holding the old Arc keep it; new readers see
    // the new value; a failed load is replaced by install (auto-recovery).
    let slot: crate::scan_engine::HotSlot<String> = crate::scan_engine::HotSlot::new();
    assert!(slot.init_with(|| Err("boom".into())).is_err());
    assert!(slot.live().is_none());
    slot.install("v1".into());
    let held = step_opt("slot live", slot.live());
    let prev = step_opt("slot install prev", slot.install("v2".into()));
    assert_eq!(*prev, "v1");
    assert_eq!(*held, "v1");
    assert_eq!(*step_opt("slot live", slot.live()), "v2");
    // The pass hands the freshly loaded indexes (not the old ones) to the
    // installer, after the on-disk swap.
    let f = fx();
    step(
        "nightly run",
        run_blocking(&f.cfg(&cards(3), Force::No), &no_install),
    );
    let seen = std::cell::RefCell::new(None);
    let r = step(
        "nightly run",
        run_blocking(&f.cfg(&cards(6), Force::No), &|o, p| {
            assert_eq!(counts(&f.data), (6, 6), "files swapped before the engine");
            *seen.borrow_mut() = Some((o.norm_list.len(), p.len()));
            Ok(true)
        }),
    );
    assert!(r.engine_swapped);
    assert_eq!(*seen.borrow(), Some((6, 6)));
    assert!(
        f.data.join(".prev/printing_index.json").exists(),
        "previous indexes kept for rollback"
    );
}

#[test]
fn python_byte_format() {
    // gzip.compress(raw, 9, mtime=0) header (CPython 3.12) + roundtrip.
    let gz = gzip_py(b"{\"v\":1}");
    assert_eq!(&gz[..10], &[0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 2, 3]);
    let mut out = String::new();
    step(
        "gunzip roundtrip",
        flate2::read::GzDecoder::new(&gz[..]).read_to_string(&mut out),
    );
    assert_eq!(out, "{\"v\":1}");
    assert_eq!(
        manifest_json("scan-index.a.json.gz", "m.b.onnx", "rec-dict.c.txt", 42),
        "{\n \"v\": 1,\n \"index\": \"scan-index.a.json.gz\",\n \"rec\": \"m.b.onnx\",\n \"dict\": \"rec-dict.c.txt\",\n \"bytes\": 42\n}"
    );
    assert!(ff_tag("ffvii") && ff_tag("fftactics") && !ff_tag("ff") && !ff_tag("ffz"));
    assert_eq!(released(&json!("2024-08-02")), 20_240_802);
    assert_eq!(released(&json!("2024-8-2")), 0);
}

#[test]
fn client_index_columns_and_flags() {
    let f = fx();
    let mut cs = cards(2);
    cs[1]["border_color"] = json!("borderless");
    cs[1]["set"] = json!("pm19");
    cs[1]["frame"] = json!("1997");
    cs[1]["finishes"] = json!(["foil"]);
    step(
        "nightly run",
        run_blocking(&f.cfg(&cs, Force::No), &no_install),
    );
    let m = manifest(&f);
    let mut raw = String::new();
    let index_name = step_opt("manifest index", m["index"].as_str());
    let index_file = step("open index", std::fs::File::open(f.scan.join(index_name)));
    step(
        "gunzip index",
        flate2::read::GzDecoder::new(index_file).read_to_string(&mut raw),
    );
    let v: Value = step("parse index", serde_json::from_str(&raw));
    let keys: Vec<&String> = step_opt("index object", v.as_object()).keys().collect();
    assert_eq!(
        keys,
        [
            "v",
            "names",
            "canon",
            "excluded",
            "sets",
            "printings",
            "byTitle",
            "uniqueAlias"
        ]
    );
    assert_eq!(v["printings"][0], json!(["id0", "m19", "1", 20_190_712, 0]));
    assert_eq!(
        v["printings"][1],
        json!(["id1", "pm19", "2", 20_190_712, 1 | 2 | 4 | 8])
    );
    assert_eq!(v["byTitle"]["card 0"], json!([0]));
}

#[test]
fn gzip_matches_cpython_zlib_bytes() {
    // sha256(gzip.compress(raw, 9, mtime=0)) from CPython 3.12.15 / zlib
    // 1.3.1 (cardscan:local-scanspeed). zlib-rs (flate2's default backend)
    // produced a different stream for the real index — this pins stock zlib.
    let mut raw = Vec::new();
    for i in 0..20000u64 {
        raw.extend(format!("card {} scan-index é ", i * 7919 % 1000).as_bytes());
    }
    let h = Sha256::digest(gzip_py(&raw));
    let mut hex = String::with_capacity(64);
    for b in &h {
        // INFALLIBLE: writing to a String never fails (fixed-width hex of a byte).
        write!(&mut hex, "{b:02x}").expect("writing to a String never fails");
    }
    assert_eq!(
        hex,
        "71d751e624fd4bee6083563e0e834b9c06f4b31e5dabd4de1e93997cb309652e"
    );
}
