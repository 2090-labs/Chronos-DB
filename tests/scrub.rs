//! The background scrub (`scrub_interval`): a running database re-reads its pages and log, checks each against its
//! hash or checksum, and reports what's bad in `SHOW METRICS` and the log, without repairing anything.

use chronos::{Db, MAIN};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

fn q(db: &Db, sql: &str) -> Vec<String> {
    let out = chronos::sql::run(db, MAIN, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap();
    out.rows.iter().map(|r| r.iter().map(|v| v.to_text()).collect::<Vec<_>>().join("|")).collect()
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("chronos-scrub-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// The count `SHOW METRICS` gives `metric`.
fn metric(db: &Db, metric: &str) -> u64 {
    let rows = q(db, "show metrics");
    let row = rows.iter().find(|r| r.split('|').next() == Some(metric)).unwrap_or_else(|| panic!("no {metric}"));
    row.split('|').nth(1).unwrap().parse().unwrap()
}

fn filled(dir: &Path) -> Db {
    let db = Db::open(dir).unwrap();
    q(&db, "create table t (id int primary key, v text)");
    let v: Vec<String> = (1..=3000).map(|i| format!("({i}, '{}v{i}')", "x".repeat(100))).collect();
    q(&db, &format!("insert into t values {}", v.join(",")));
    db.checkpoint().unwrap();
    db
}

/// Flips a byte every 256 through every pack, in place (the running database keeps its files open): one byte in the
/// middle of one pack can land in a record's header, which reads go past (they find pages by the index), or in a page
/// no tree needs any more, which a scrub doesn't read.
fn flip(dir: &Path) {
    let packs = std::fs::read_dir(dir.join("pages"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && !p.to_string_lossy().ends_with(".idx"));
    for pack in packs {
        let mut f = std::fs::OpenOptions::new().read(true).write(true).open(&pack).unwrap();
        let len = f.metadata().unwrap().len();
        let mut b = [0u8];
        for at in (128..len).step_by(256) {
            f.seek(SeekFrom::Start(at)).unwrap();
            f.read_exact(&mut b).unwrap();
            f.seek(SeekFrom::Start(at)).unwrap();
            f.write_all(&[b[0] ^ 0xff]).unwrap();
        }
        f.sync_all().unwrap();
    }
}

/// Waits up to a minute for `ok`.
fn until(what: &str, mut ok: impl FnMut() -> bool) {
    let began = Instant::now();
    while !ok() {
        assert!(began.elapsed() < Duration::from_secs(60), "waited a minute for {what}");
        std::thread::sleep(Duration::from_millis(200));
    }
}

#[test]
fn a_scrub_finds_a_flipped_byte_and_says_so_in_metrics() {
    let dir = tmp("now");
    let db = filled(&dir);
    let clean = db.scrub().unwrap();
    assert!(clean.errors.is_empty(), "{:?}", clean.errors);
    assert!(clean.pages > 1, "{clean:?}");
    assert!(metric(&db, "scrub_last_run") > 0);
    assert_eq!(metric(&db, "scrub_errors"), 0);
    assert_eq!(metric(&db, "scrub_pages"), clean.pages as u64);

    flip(&dir);
    let bad = db.scrub().unwrap();
    assert!(!bad.errors.is_empty(), "the flipped byte is found: {bad:?}");
    assert_eq!(metric(&db, "scrub_errors"), bad.errors.len() as u64);
    assert!(db.verify().is_err(), "VERIFY DATABASE agrees");
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_background_scrub_runs_when_due_and_finds_corruption() {
    let dir = tmp("background");
    let db = filled(&dir);
    assert_eq!(q(&db, "show scrub_mb_per_sec"), ["10"], "the default rate");
    assert_eq!(metric(&db, "scrub_last_run"), 0, "off by default");
    q(&db, "alter system set scrub_interval = '1 second'");
    until("a first scrub", || metric(&db, "scrub_last_run") > 0);
    assert_eq!(metric(&db, "scrub_errors"), 0);

    // the last run is kept in the folder: a reopened database reports it, and scrubs again an interval after it
    drop(db);
    let db = Db::open(&dir).unwrap();
    let first = metric(&db, "scrub_last_run");
    assert!(first > 0, "kept across the restart");
    assert_eq!(metric(&db, "scrub_errors"), 0);

    flip(&dir);
    until("a scrub after the flip", || metric(&db, "scrub_last_run") > first && metric(&db, "scrub_running") == 0);
    until("the flipped byte found", || metric(&db, "scrub_errors") > 0);
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn scrub_settings_are_checked() {
    let dir = tmp("settings");
    let db = Db::open(&dir).unwrap();
    for bad in ["alter system set scrub_interval = 'often'", "alter system set scrub_mb_per_sec = 'fast'"] {
        assert!(chronos::sql::run(&db, MAIN, bad, &[]).is_err(), "{bad}");
    }
    q(&db, "alter system set scrub_interval = '7 days'");
    q(&db, "alter system set scrub_mb_per_sec = 50");
    assert_eq!(q(&db, "show scrub_mb_per_sec"), ["50"]);
    assert_ne!(q(&db, "show scrub_interval"), q(&db, "show world_idle_ttl"), "7 days, not 0");
    q(&db, "alter system set scrub_interval = 0");
    assert_eq!(q(&db, "show scrub_interval"), q(&db, "show world_idle_ttl"), "both 0 now");
    drop(db);
    let _ = std::fs::remove_dir_all(dir);
}

/// The scrub reads a log segment a bounded piece at a time, pacing between pieces (Codex P2 on #489): a segment of
/// several pieces, its records split across them, reads the same records `VERIFY DATABASE` does and finds nothing
/// wrong, in a plain folder and an encrypted one (whose records are sealed with their place in the segment).
#[test]
fn a_scrub_reads_a_big_log_segment_in_pieces() {
    for encrypted in [false, true] {
        let dir = tmp(if encrypted { "pieces-encrypted" } else { "pieces" });
        let db = if encrypted { Db::open_encrypted(&dir, &[7; 32]).unwrap() } else { Db::open(&dir).unwrap() };
        q(&db, "alter system set scrub_mb_per_sec = 1000");
        q(&db, "create table t (id int primary key, v text)");
        // about 3 MB of log, in records of uneven sizes, none checkpointed (text that doesn't compress)
        let mut x: u64 = 1;
        let mut noise = |n: usize| -> String {
            (0..n / 16 + 1)
                .map(|_| {
                    x = x.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                    format!("{x:016x}")
                })
                .collect()
        };
        for c in 0..40 {
            let v: Vec<String> =
                (0..100).map(|i| format!("({}, '{}')", c * 100 + i, noise(300 + (c * 37 + i) % 500))).collect();
            q(&db, &format!("insert into t values {}", v.join(",")));
        }
        let verified = db.verify().unwrap();
        let scrubbed = db.scrub().unwrap();
        assert!(scrubbed.errors.is_empty(), "{:?}", scrubbed.errors);
        assert!(verified.log_records >= 40, "{verified:?}");
        assert_eq!(scrubbed.log_records, verified.log_records, "encrypted: {encrypted}");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }
}
