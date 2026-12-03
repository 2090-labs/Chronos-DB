//! Latency of single operations, in process: p50, p99, p99.9 and max in microseconds, one case at a time.
//!
//!   ctest exec -- cargo build --release --example micro
//!   ctest exec -- sh -c 'uptime; ~/.cache/chronos-ctest/chronosdb-engine/target/release/examples/micro'
//!
//!   env: ITERS=operations per case (default 100000; merges and folder cases use a tenth),
//!        ONLY=comma-separated case names, JSON=1 prints one JSON line per case instead of the table
//!
//! The over-the-wire numbers are examples/sql.rs. This one is the engine alone, so a change to the engine shows up
//! here without the network's 30 µs on top. Run it on a quiet machine (load average under 1) and compare runs
//! interleaved: before, after, before, after (see docs/designs/speed-plan.md).

use chronos::sql::{Session, Value};
use chronos::{Db, Resolve, Setting, SyncCommit};
use std::hint::black_box;
use std::time::Instant;

fn iters() -> usize {
    std::env::var("ITERS").ok().and_then(|s| s.parse().ok()).unwrap_or(100_000)
}

fn wanted(name: &str) -> bool {
    std::env::var("ONLY").map_or(true, |o| o.split(',').any(|w| w == name))
}

/// Prints one case from its per-operation times in nanoseconds.
fn report(name: &str, mut ns: Vec<u64>) {
    ns.sort_unstable();
    let at = |p: f64| ns[((ns.len() - 1) as f64 * p) as usize] as f64 / 1000.0;
    let (p50, p99, p999, max) = (at(0.5), at(0.99), at(0.999), *ns.last().unwrap() as f64 / 1000.0);
    if std::env::var_os("JSON").is_some() {
        println!(
            "{{\"case\":\"{name}\",\"n\":{},\"p50_us\":{p50:.3},\"p99_us\":{p99:.3},\"p999_us\":{p999:.3},\"max_us\":{max:.3}}}",
            ns.len()
        );
    } else {
        println!("{name:<28} {:>8} {p50:>10.2} {p99:>10.2} {p999:>10.2} {max:>10.1}", ns.len());
    }
}

/// Runs `f` `n` times after a tenth as many warm-up calls, timing each call.
fn case(name: &str, n: usize, mut f: impl FnMut(usize)) {
    if !wanted(name) {
        return;
    }
    for i in 0..n / 10 {
        f(i);
    }
    let mut ns = Vec::with_capacity(n);
    for i in 0..n {
        let t = Instant::now();
        f(n / 10 + i);
        ns.push(t.elapsed().as_nanos() as u64);
    }
    report(name, ns);
}

fn seeded(db: &Db, rows: usize) {
    let kv: Vec<(String, String)> = (0..rows).map(|i| (format!("k/{i:08}"), format!("{i:0>100}"))).collect();
    for chunk in kv.chunks(10_000) {
        db.batch("main", &chunk.iter().map(|(k, v)| (k.as_str(), Some(v.as_str()))).collect::<Vec<_>>()).unwrap();
    }
}

fn kv(n: usize) {
    let db = Db::new();
    seeded(&db, 200_000);
    case("kv_get", n, |i| {
        black_box(db.get("main", &format!("k/{:08}", i * 7919 % 200_000)).unwrap());
    });
    db.fork("main", "w").unwrap();
    case("kv_put_mem", n, |i| {
        black_box(db.put("w", &format!("k/{:08}", i % 200_000), "v").unwrap());
    });
    case("fork", n / 10, |i| {
        db.fork("main", &format!("f{i}")).unwrap();
    });
    case("diff_1row", n / 10, |i| {
        let w = format!("d{i}");
        db.fork("main", &w).unwrap();
        db.put(&w, "k/00000001", "changed").unwrap();
        black_box(db.diff(&w).unwrap());
    });
    case("merge_1row", n / 10, |i| {
        let w = format!("m{i}");
        db.fork("main", &w).unwrap();
        db.put(&w, &format!("m/{i:08}"), "new").unwrap();
        db.merge(&w, Resolve::Fail).unwrap();
    });
    case("merge_1k", (n / 100).max(10), |i| {
        let w = format!("mk{i}");
        db.fork("main", &w).unwrap();
        let rows: Vec<(String, String)> = (0..1000).map(|j| (format!("mk/{i:06}/{j:04}"), "x".into())).collect();
        db.batch(&w, &rows.iter().map(|(k, v)| (k.as_str(), Some(v.as_str()))).collect::<Vec<_>>()).unwrap();
        db.merge(&w, Resolve::Fail).unwrap();
    });
}

fn sql(n: usize) {
    let db = Db::new();
    db.fork("main", "w").unwrap();
    let mut s = Session::new("w");
    // `t` takes the insert cases' rows, so the scans read a table of their own that stays at 200,000
    let scans = wanted("scan_count_200k") || wanted("groupby_200k");
    for table in if scans { &["t", "scan"][..] } else { &["t"][..] } {
        s.run(&db, &format!("create table {table} (id bigint primary key, name text not null, age integer)"), &[])
            .unwrap();
        for c in 0..20 {
            let values: Vec<String> =
                (c * 10_000..(c + 1) * 10_000).map(|i| format!("({i}, 'user {i}', {})", i % 90)).collect();
            s.run(&db, &format!("insert into {table} values {}", values.join(",")), &[]).unwrap();
        }
    }
    // (the parameters' types worked out once, as a Parse over the wire does: see `Session::params`)
    let point = s.parse(&db, "select name, age from t where id = $1").unwrap().remove(0);
    let point_types = s.params(&db, &point, &[None]).unwrap();
    case("sql_point_prepared", n, |i| {
        black_box(s.execute(&db, &point, &[Value::Int((i * 7919 % 200_000) as i64)], &point_types).unwrap());
    });
    case("sql_point_simple", n, |i| {
        black_box(s.run(&db, &format!("select name, age from t where id = {}", i * 7919 % 200_000), &[]).unwrap());
    });
    case("sql_select_1", n, |_| {
        black_box(s.run(&db, "select 1", &[]).unwrap());
    });
    let ins = s.parse(&db, "insert into t values ($1, $2, $3)").unwrap().remove(0);
    let ins_types = s.params(&db, &ins, &[None, None, None]).unwrap();
    case("sql_insert_autocommit", n, |i| {
        let id = 1_000_000 + i as i64;
        black_box(
            s.execute(&db, &ins, &[Value::Int(id), Value::Text(format!("u{id}")), Value::Int(1)], &ins_types).unwrap(),
        );
    });
    let upd = s.parse(&db, "update t set age = age + 1 where id = $1").unwrap().remove(0);
    let upd_types = s.params(&db, &upd, &[None]).unwrap();
    case("tx_3stmt", n / 10, |i| {
        let id = 2_000_000 + i as i64;
        s.run(&db, "begin", &[]).unwrap();
        s.execute(&db, &ins, &[Value::Int(id), Value::Text("t".into()), Value::Int(1)], &ins_types).unwrap();
        s.execute(&db, &upd, &[Value::Int(id)], &upd_types).unwrap();
        s.run(&db, "commit", &[]).unwrap();
    });
    case("scan_count_200k", 50, |_| {
        black_box(s.run(&db, "select count(*) from scan", &[]).unwrap());
    });
    case("groupby_200k", 20, |_| {
        black_box(s.run(&db, "select age, count(*) from scan group by age", &[]).unwrap());
    });
}

fn folder(n: usize) {
    for (name, mode) in [("kv_put_disk_off", SyncCommit::Off), ("kv_put_disk_full", SyncCommit::Full)] {
        // `reopen` opens the folder kv_put_disk_off wrote, so it needs that folder even when it runs alone
        let reopen = wanted("reopen") && mode == SyncCommit::Off;
        if !wanted(name) && !reopen {
            continue;
        }
        let dir = std::env::temp_dir().join(format!("chronos-micro-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let db = Db::open(&dir).unwrap();
        db.set_sync_commit(mode).unwrap();
        // only main's commits are synced: write main straight, as an app with protect_main off does
        db.set_setting(Setting::ProtectMain, 0).unwrap();
        let n = if mode == SyncCommit::Full { (n / 100).max(100) } else { n / 10 };
        if wanted(name) {
            case(name, n, |i| {
                black_box(db.put("main", &format!("k/{i:08}"), "v").unwrap());
            });
        } else {
            for i in 0..n {
                db.put("main", &format!("k/{i:08}"), "v").unwrap();
            }
        }
        drop(db);
        if reopen {
            case("reopen", 20, |_| {
                black_box(Db::open(&dir).unwrap());
            });
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}

fn main() {
    let n = iters();
    if std::env::var_os("JSON").is_none() {
        println!("{:<28} {:>8} {:>10} {:>10} {:>10} {:>10}", "case (µs)", "n", "p50", "p99", "p99.9", "max");
    }
    kv(n);
    sql(n);
    folder(n);
}
