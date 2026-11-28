//! Soak: hours of mixed work on one folder, not run with the suite (`#[ignore]`). Forks, writes in worlds and on
//! main, merges (some conflicting), undoing merges, checkpoints, discards, and a clean restart every few minutes;
//! at the end `VERIFY DATABASE`, every world's rows as the model says, and memory and open files no higher than a
//! bound over where they settled. A failure names the round and the seed.
//!
//!     CHRONOS_SOAK_SECS=600 ctest exec -- cargo test --release --test soak -- --ignored
//!
//! CHRONOS_SOAK_SECS (default 600) is how long it runs, CHRONOS_SOAK_SEED (default 1) the generator's seed,
//! CHRONOS_SOAK_RESTART_SECS (default 120) how often the folder is closed and opened again. It works in a temporary
//! folder and deletes it.

use chronos::sql::run;
use chronos::{Db, MAIN, Resolve};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

/// xorshift64*: small, seeded, the same on every machine.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

fn env(name: &str, default: u64) -> u64 {
    std::env::var(name).ok().and_then(|v| v.parse().ok()).unwrap_or(default)
}

fn sql(db: &Db, world: &str, q: &str) {
    run(db, world, q, &[]).unwrap_or_else(|e| panic!("{world}: {q}: {e}"));
}

/// The rows of `t` in `world`, id -> v.
fn rows(db: &Db, world: &str) -> BTreeMap<i64, i64> {
    let o = run(db, world, "select id, v from t", &[]).unwrap().pop().unwrap();
    o.rows.iter().map(|r| (r[0].to_text().parse().unwrap(), r[1].to_text().parse().unwrap())).collect()
}

/// This process's resident memory in KB (ps), and its open files.
fn usage() -> (u64, usize) {
    let out = std::process::Command::new("ps").args(["-o", "rss=", "-p", &std::process::id().to_string()]).output();
    let rss = out.ok().and_then(|o| String::from_utf8_lossy(&o.stdout).trim().parse().ok()).unwrap_or(0);
    let fds = std::fs::read_dir("/dev/fd").map(|d| d.count()).unwrap_or(0);
    (rss, fds)
}

/// An open world and what its rows should be.
struct World {
    name: String,
    /// main's rows when it forked
    base: BTreeMap<i64, i64>,
    rows: BTreeMap<i64, i64>,
}

#[test]
#[ignore]
fn mixed_work_for_hours_stays_correct_and_bounded() {
    let secs = env("CHRONOS_SOAK_SECS", 600);
    let seed = env("CHRONOS_SOAK_SEED", 1);
    let restart = Duration::from_secs(env("CHRONOS_SOAK_RESTART_SECS", 120));
    let dir = std::env::temp_dir().join(format!("chronos-soak-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut r = Rng(seed.max(1));
    let mut db = Db::open(&dir).unwrap();
    sql(&db, MAIN, "create table t (id bigint primary key, v bigint not null)");
    sql(&db, MAIN, "insert into t select g, 0 from generate_series(1, 1000) g");
    let mut main: BTreeMap<i64, i64> = (1..=1000).map(|i| (i, 0)).collect();
    let mut worlds: Vec<World> = vec![];
    let (start, mut last_restart) = (Instant::now(), Instant::now());
    let mut settled: Option<(u64, usize)> = None;
    let (mut round, mut next) = (0u64, 0u64);
    while start.elapsed() < Duration::from_secs(secs) {
        round += 1;
        let at = |what: &str| format!("seed {seed}, round {round}: {what}");
        match r.below(100) {
            // fork
            0..=9 if worlds.len() < 20 => {
                next += 1;
                let name = format!("w{next}");
                sql(&db, MAIN, &format!("create world {name}"));
                worlds.push(World { name, base: main.clone(), rows: main.clone() });
            }
            // a write in a world
            10..=49 if !worlds.is_empty() => {
                let i = r.below(worlds.len() as u64) as usize;
                let w = &mut worlds[i];
                let id = 1 + r.below(1200) as i64;
                let v = r.below(1_000_000) as i64;
                sql(&db, &w.name, &format!("insert into t values ({id}, {v}) on conflict (id) do update set v = {v}"));
                w.rows.insert(id, v);
            }
            // a write on main
            50..=64 => {
                let id = 1 + r.below(1200) as i64;
                let v = r.below(1_000_000) as i64;
                sql(&db, MAIN, &format!("insert into t values ({id}, {v}) on conflict (id) do update set v = {v}"));
                main.insert(id, v);
            }
            // merge a world: where both changed a row, the world's wins (Resolve::Ours)
            65..=79 if !worlds.is_empty() => {
                let w = worlds.swap_remove(r.below(worlds.len() as u64) as usize);
                let before = main.clone();
                db.merge(&w.name, Resolve::Ours).unwrap_or_else(|e| panic!("{}: {e:?}", at("merge")));
                for (id, v) in &w.rows {
                    if w.base.get(id) != Some(v) {
                        main.insert(*id, *v);
                    }
                }
                assert_eq!(rows(&db, MAIN), main, "{}", at("main after merging"));
                // and now and then, undo it: nothing changed since, so main is as it was before
                if r.below(4) == 0 {
                    db.undo_merge(&w.name, true).unwrap_or_else(|e| panic!("{}: {e:?}", at("undo merge")));
                    main = before;
                    assert_eq!(rows(&db, MAIN), main, "{}", at("main after undoing the merge"));
                }
            }
            // discard a world
            80..=84 if !worlds.is_empty() => {
                let w = worlds.swap_remove(r.below(worlds.len() as u64) as usize);
                sql(&db, MAIN, &format!("drop world {}", w.name));
            }
            // checkpoint
            85..=87 => db.checkpoint().unwrap_or_else(|e| panic!("{}: {e}", at("checkpoint"))),
            _ => {}
        }
        // every world reads as the model says, now and then
        if round % 500 == 0 {
            assert_eq!(rows(&db, MAIN), main, "{}", at("main"));
            // (a world sees the rows it forked with and its own writes, not main's since)
            for w in &worlds {
                assert_eq!(rows(&db, &w.name), w.rows, "{}", at(&w.name));
            }
        }
        // a clean restart
        if last_restart.elapsed() >= restart {
            drop(db);
            db = Db::open(&dir).unwrap_or_else(|e| panic!("{}: {e:?}", at("reopen")));
            assert_eq!(rows(&db, MAIN), main, "{}", at("main after reopening"));
            last_restart = Instant::now();
            // memory and files after the first restart are the baseline; later ones may not grow past it much
            let now = usage();
            match settled {
                None => settled = Some(now),
                Some((rss, fds)) => {
                    assert!(now.0 <= rss * 3 + 200_000, "{}: memory {} KB, settled at {rss} KB", at("rss"), now.0);
                    assert!(now.1 <= fds + 64, "{}: {} open files, settled at {fds}", at("fds"), now.1);
                }
            }
        }
    }
    sql(&db, MAIN, "verify database");
    assert_eq!(rows(&db, MAIN), main, "seed {seed}: main at the end");
    eprintln!("soak: {round} rounds in {:?}, {} worlds open, usage {:?}", start.elapsed(), worlds.len(), usage());
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}
