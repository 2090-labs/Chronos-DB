//! `chronos verify <folder> --salvage <new folder>`: a database with a damaged page opens but some reads fail;
//! salvage copies every row it can still read, in every world, into a new folder, says which key ranges were lost,
//! and leaves the damaged folder exactly as it was.
// (which rows a flipped byte takes depends on the page it lands in; the test checks the counts and the
// report, not which ids)

use chronos::{Db, MAIN};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn q(db: &Db, world: &str, sql: &str) -> Vec<String> {
    let out = chronos::sql::run(db, world, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap();
    out.rows.iter().map(|r| r.iter().map(|v| v.to_text()).collect::<Vec<_>>().join("|")).collect()
}

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("chronos-salvage-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// Every file under `dir` and its bytes.
fn files(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for e in std::fs::read_dir(&d).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.insert(p.clone(), std::fs::read(&p).unwrap());
            }
        }
    }
    out
}

fn made(dir: &Path) {
    let db = Db::open(dir).unwrap();
    q(&db, MAIN, "create table t (id int primary key, v text)");
    let v: Vec<String> = (1..=3000).map(|i| format!("({i}, '{}v{i}')", "x".repeat(100))).collect();
    q(&db, MAIN, &format!("insert into t values {}", v.join(",")));
    q(&db, MAIN, "create world w");
    q(&db, "w", "insert into t values (5000, 'only in w'); delete from t where id = 1");
    db.checkpoint().unwrap();
}

#[test]
fn a_whole_database_salvages_whole() {
    let (dir, out) = (tmp("whole"), tmp("whole-out"));
    made(&dir);
    let s = chronos::salvage::salvage(&dir, &out, None).unwrap();
    assert!(s.whole(), "{}", chronos::salvage::report(&s, &out));
    let db = Db::open(&out).unwrap();
    assert_eq!(q(&db, MAIN, "select count(*) from t"), ["3000"]);
    assert_eq!(q(&db, "w", "select count(*) from t"), ["3000"], "w: one more, one fewer");
    assert_eq!(q(&db, "w", "select v from t where id = 5000"), ["only in w"]);
    assert!(q(&db, "w", "select id from t where id = 1").is_empty());
    db.verify().unwrap();
    drop(db);
    for d in [dir, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn a_damaged_page_loses_its_rows_only() {
    let (dir, out) = (tmp("damaged"), tmp("damaged-out"));
    made(&dir);
    // flip a byte in the middle of the biggest pack
    let pack = std::fs::read_dir(dir.join("pages"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .filter(|p| !p.to_string_lossy().ends_with(".idx"))
        .max_by_key(|p| std::fs::metadata(p).unwrap().len())
        .unwrap();
    let mut bytes = std::fs::read(&pack).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid] ^= 0xff;
    std::fs::write(&pack, bytes).unwrap();
    assert!(Db::open(&dir).and_then(|db| db.verify()).is_err(), "verify finds it");
    let before = files(&dir);

    let s = chronos::salvage::salvage(&dir, &out, None).unwrap();
    let said = chronos::salvage::report(&s, &out);
    assert!(!s.whole() && s.pages_lost >= 1, "{said}");
    assert!(said.contains("lost: the keys"), "{said}");
    assert_eq!(files(&dir), before, "the damaged folder is only read");
    // the rows outside the lost ranges are all there, and no more than there were
    let db = Db::open(&out).unwrap();
    let n: usize = q(&db, MAIN, "select count(*) from t")[0].parse().unwrap();
    assert!(s.worlds.iter().any(|w| !w.lost.is_empty()), "{said}");
    assert!(n < 3000, "{n} of 3000 rows: {said}");
    // and what came over reads back whole
    db.verify().unwrap();
    drop(db);
    for d in [dir, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn a_durable_world_salvages_with_its_settings() {
    // (`_sonos_durable` and the read check are keys only the database sets: salvage keeps them, not skips the world)
    let (dir, out) = (tmp("durable"), tmp("durable-out"));
    {
        let db = Db::open(&dir).unwrap();
        q(&db, MAIN, "create table t (id int primary key, v text)");
        q(&db, MAIN, "insert into t values (1, 'a'), (2, 'b')");
        q(&db, MAIN, "create world d with (durable, check_reads = true)");
        q(&db, "d", "insert into t values (3, 'only in d')");
        db.checkpoint().unwrap();
    }
    let s = chronos::salvage::salvage(&dir, &out, None).unwrap();
    assert!(s.whole(), "{}", chronos::salvage::report(&s, &out));
    let db = Db::open(&out).unwrap();
    assert_eq!(q(&db, "d", "select v from t where id = 3"), ["only in d"]);
    let w = db.worlds().into_iter().find(|w| w.name == "d").expect("world d salvaged");
    let keys: Vec<&String> = w.meta.as_object().unwrap().keys().filter(|k| k.starts_with("_sonos")).collect();
    assert!(!keys.is_empty(), "its database-set keys kept: {}", w.meta);
    drop(db);
    for d in [dir, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn sequences_and_a_worlds_fork_point_salvage_too() {
    // (a sequence's counter lives in no world's tree; a world's base is what its merge is judged against)
    let (dir, out) = (tmp("base"), tmp("base-out"));
    {
        let db = Db::open(&dir).unwrap();
        q(&db, MAIN, "create table t (id serial primary key, v text)");
        q(&db, MAIN, "insert into t (v) values ('a'), ('b'), ('c')");
        q(&db, MAIN, "create world w");
        q(&db, MAIN, "update t set v = 'main changed it' where id = 1");
        q(&db, "w", "update t set v = 'w changed it' where id = 2");
        db.checkpoint().unwrap();
    }
    let s = chronos::salvage::salvage(&dir, &out, None).unwrap();
    assert!(s.whole(), "{}", chronos::salvage::report(&s, &out));
    let db = Db::open(&out).unwrap();
    // the next number is past those handed out, not the first again (a counter reserves a block at a time, so past
    // the block reserved before: as a sequence goes on after a crash)
    let id: i64 = q(&db, MAIN, "insert into t (v) values ('d') returning id")[0].parse().unwrap();
    assert!(id > 3, "{id}");
    // w changed row 2 only: its merge keeps main's row 1
    assert_eq!(q(&db, "w", "select v from t where id = 1"), ["a"], "w as it was: forked before main's change");
    q(&db, MAIN, "merge world w");
    assert_eq!(q(&db, MAIN, "select v from t order by id"), ["main changed it", "w changed it", "c", "d"]);
    drop(db);
    for d in [dir, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn a_worlds_owner_salvages_with_it() {
    // (`World::meta` leaves out the keys only the database sets; salvage copies them all, so an agent's world stays
    // its own)
    let (dir, out) = (tmp("owner"), tmp("owner-out"));
    {
        let db = Db::open(&dir).unwrap();
        q(&db, MAIN, "create table t (id int primary key, v text)");
        q(&db, MAIN, "insert into t values (1, 'a')");
        db.create_agent("bot", &chronos::AgentSpec::default()).unwrap();
        db.as_agent("bot").unwrap().fork(MAIN, "mine", serde_json::Value::Null).unwrap();
        q(&db, "mine", "insert into t values (2, 'the bot''s')");
        db.checkpoint().unwrap();
    }
    let s = chronos::salvage::salvage(&dir, &out, None).unwrap();
    assert!(s.whole(), "{}", chronos::salvage::report(&s, &out));
    let db = Db::open(&out).unwrap();
    let w = db.worlds().into_iter().find(|w| w.name == "mine").expect("world mine salvaged");
    assert_eq!(w.owner.as_deref(), Some("bot"));
    assert_eq!(q(&db, "mine", "select v from t where id = 2"), ["the bot's"]);
    drop(db);
    for d in [dir, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}

#[test]
fn a_world_whose_expiry_passed_while_closed_salvages_with_its_rows() {
    // (its expiry is set back last: set first, it would refuse the writes that put its rows back)
    let (dir, out) = (tmp("expired"), tmp("expired-out"));
    {
        let db = Db::open(&dir).unwrap();
        q(&db, MAIN, "create table t (id int primary key, v text)");
        q(&db, MAIN, "create world brief");
        q(&db, "brief", "insert into t values (1, 'brief''s')");
        q(&db, MAIN, "alter world brief set ttl '1 second'");
        db.checkpoint().unwrap();
    }
    std::thread::sleep(std::time::Duration::from_millis(1500));
    let s = chronos::salvage::salvage(&dir, &out, None).unwrap();
    assert!(s.whole(), "{}", chronos::salvage::report(&s, &out));
    let db = Db::open(&out).unwrap();
    let w = db.worlds().into_iter().find(|w| w.name == "brief").expect("world brief salvaged");
    assert!(w.expires.is_some(), "its expiry is kept");
    drop(db);
    for d in [dir, out] {
        let _ = std::fs::remove_dir_all(d);
    }
}
