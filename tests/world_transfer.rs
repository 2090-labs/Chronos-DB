//! TRANSFER WORLD w TO agent: the world gets a new owner and its lease epoch goes up by one; the old owner is fenced
//! (its writes and merges there get 55P03, lease lost). Only the owner or an admin transfers, and only to an agent whose
//! rights cover the world.

use chronos::sql::{Session, run};
use chronos::{Db, MAIN};

fn setup(db: &Db) {
    run(
        db,
        MAIN,
        "create table t (id int primary key, v text); insert into t values (1, 'a');
         create agent a with (can = 'read,fork,write_own,merge_own,write');
         create agent b with (can = 'read,fork,write_own,merge_own');
         create agent reader with (can = 'read');
         create agent tenanted with (can = 'read,fork,write_own', tenant = 'id = 1')",
        &[],
    )
    .unwrap();
}

fn agent(name: &str, world: &str) -> Session {
    let mut s = Session::new(world);
    s.agent = Some(name.into());
    s
}

fn code(r: Result<Vec<chronos::sql::Output>, chronos::sql::SqlError>) -> &'static str {
    match r {
        Ok(_) => panic!("went through"),
        Err(e) => e.code,
    }
}

#[test]
fn transfer_fences_old_owner() {
    let db = Db::new();
    setup(&db);
    let mut a = agent("a", MAIN);
    a.run(&db, "create world w; use world w; insert into t values (2, 'a')", &[]).unwrap();
    assert_eq!(db.world_epoch("w").unwrap(), 0);
    // not to an agent whose rights don't cover it, nor by one that doesn't own it
    assert_eq!(code(a.run(&db, "transfer world w to reader", &[])), "42501");
    assert_eq!(code(a.run(&db, "transfer world w to tenanted", &[])), "42501");
    assert_eq!(code(agent("b", MAIN).run(&db, "transfer world w to b", &[])), "42501");
    let out = a.run(&db, "transfer world w to b", &[]).unwrap();
    assert_eq!(out[0].rows[0][1].to_text(), "b");
    assert_eq!(out[0].rows[0][2].to_text(), "1");
    let w = db.world("w").unwrap();
    assert_eq!((w.owner.as_deref(), db.world_epoch("w").unwrap()), (Some("b"), 1));

    // a, still in w with a session, is fenced though it has 'write'
    assert_eq!(code(a.run(&db, "insert into t values (3, 'a')", &[])), "55P03");
    assert_eq!(code(agent("a", MAIN).run(&db, "merge world w into main", &[])), "55P03");
    assert_eq!(code(agent("a", MAIN).run(&db, "transfer world w to a", &[])), "42501");
    agent("b", "w").run(&db, "insert into t values (4, 'b')", &[]).unwrap();
    let audit: Vec<String> = db.security_events(20).into_iter().map(|e| format!("{} {}", e.action, e.target)).collect();
    assert!(audit.iter().any(|x| x.starts_with("transfer world") && x.contains("epoch 1")), "{audit:?}");

    // back to a by the database's own user: a is no longer fenced, b is
    run(&db, MAIN, "transfer world w to a", &[]).unwrap();
    assert_eq!(db.world_epoch("w").unwrap(), 2);
    agent("a", "w").run(&db, "insert into t values (5, 'a')", &[]).unwrap();
    assert_eq!(code(agent("b", "w").run(&db, "insert into t values (6, 'b')", &[])), "55P03");
    assert_eq!(code(run(&db, MAIN, "transfer world main to a", &[])), "42501");
}

#[test]
fn transfer_survives_restart() {
    let dir = std::env::temp_dir().join(format!("chronos-world-transfer-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = Db::open(&dir).unwrap();
        setup(&db);
        agent("a", MAIN).run(&db, "create world w", &[]).unwrap();
        agent("a", MAIN).run(&db, "transfer world w to b", &[]).unwrap();
        agent("b", MAIN).run(&db, "grant write on world w to reader", &[]).unwrap();
    }
    let db = Db::open(&dir).unwrap();
    let w = db.world("w").unwrap();
    assert_eq!((w.owner.as_deref(), db.world_epoch("w").unwrap()), (Some("b"), 1));
    assert_eq!(code(agent("a", "w").run(&db, "insert into t values (2, 'a')", &[])), "55P03");
    agent("b", "w").run(&db, "insert into t values (3, 'b')", &[]).unwrap();
    agent("reader", "w").run(&db, "insert into t values (4, 'r')", &[]).unwrap(); // the grant came back too
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A merge keeps to the world's merge policy, not to whoever merges it: an agent held to max_rows = 2 can't hand its
/// 10-row world to an agent with no policy (or a laxer one) and have that agent merge it into main unchecked.
#[test]
fn a_transferred_world_keeps_its_owners_merge_policy() {
    let db = Db::new();
    setup(&db);
    run(
        &db,
        MAIN,
        "create merge policy small with (max_rows = 2); create merge policy big with (max_rows = 1000);
         create agent ruled with (can = 'read,fork,write_own,merge_own,write_main', policy = 'small');
         create agent free with (can = 'read,fork,write_own,merge_own,write_main');
         create agent lax with (can = 'read,fork,write_own,merge_own,write_main', policy = 'big')",
        &[],
    )
    .unwrap();
    let count = |db: &Db| run(db, MAIN, "select count(*) from t", &[]).unwrap().pop().unwrap().rows[0][0].to_text();
    for (to, w) in [("free", "w1"), ("lax", "w2")] {
        let mut r = agent("ruled", MAIN);
        r.run(
            &db,
            &format!("create world {w}; use world {w}; insert into t select g, 'x' from generate_series(10, 19) g"),
            &[],
        )
        .unwrap();
        r.run(&db, &format!("use world main; transfer world {w} to {to}"), &[]).unwrap();
        let mut f = agent(to, MAIN);
        let e = f.run(&db, &format!("merge world {w} into main"), &[]).expect_err(to);
        assert!(e.message.contains("small") || e.message.contains("at most 2"), "{to}: {}", e.message);
        assert_eq!(count(&db), "1", "{to}: nothing merged");
    }
    // a person merges it, as always
    run(&db, MAIN, "merge world w1 into main", &[]).unwrap();
    assert_eq!(count(&db), "11");
}

/// The other way: a world given to an agent under a stricter policy keeps to every rule of that one too, not only its
/// row limits: `review_every` still sends its merge to a person.
#[test]
fn a_transferred_world_keeps_its_new_owners_whole_policy_too() {
    let db = Db::new();
    setup(&db);
    run(
        &db,
        MAIN,
        "create merge policy big with (max_rows = 1000); create merge policy every with (review_every = true);
         create agent lax with (can = 'read,fork,write_own,merge_own,write_main', policy = 'big');
         create agent strict with (can = 'read,fork,write_own,merge_own,write_main', policy = 'every')",
        &[],
    )
    .unwrap();
    let mut l = agent("lax", MAIN);
    l.run(&db, "create world w3; use world w3; insert into t select g, 'x' from generate_series(10, 19) g", &[])
        .unwrap();
    l.run(&db, "use world main; transfer world w3 to strict", &[]).unwrap();
    let mut s = agent("strict", MAIN);
    let e = s.run(&db, "merge world w3 into main", &[]).expect_err("held for review");
    assert!(e.message.contains("review_every"), "{}", e.message);
    let n = run(&db, MAIN, "select count(*) from t", &[]).unwrap().pop().unwrap().rows[0][0].to_text();
    assert_eq!(n, "1", "nothing merged");
}

/// A transferred world's merge counts toward the merging agent's own policy's shared hourly limit too, so a stream of
/// worlds handed over under another policy can't go past it.
#[test]
fn a_transferred_worlds_merge_counts_toward_the_mergers_shared_limit() {
    let db = Db::new();
    setup(&db);
    run(
        &db,
        MAIN,
        "create merge policy big with (max_rows = 1000); create merge policy capped with (all_rows_per_hour = 12);
         create agent lax with (can = 'read,fork,write_own,merge_own,write_main', policy = 'big');
         create agent capper with (can = 'read,fork,write_own,merge_own,write_main', policy = 'capped')",
        &[],
    )
    .unwrap();
    let count = |db: &Db| run(db, MAIN, "select count(*) from t", &[]).unwrap().pop().unwrap().rows[0][0].to_text();
    let mut l = agent("lax", MAIN);
    let mut c = agent("capper", MAIN);
    for (w, from) in [("w4", 10), ("w5", 20)] {
        l.run(
            &db,
            &format!("create world {w}; use world {w}; insert into t select g, 'x' from generate_series({from}, {from} + 9) g"),
            &[],
        )
        .unwrap();
        l.run(&db, &format!("use world main; transfer world {w} to capper"), &[]).unwrap();
    }
    c.run(&db, "merge world w4 into main", &[]).unwrap();
    assert_eq!(count(&db), "11");
    // 10 more would make 20 in the hour, past capped's 12
    c.run(&db, "merge world w5 into main", &[]).expect_err("past the shared hourly limit");
    assert_eq!(count(&db), "11");
}

/// A transferred world's merge is noted in what the merging agent's own policy usually changes too, so an agent that
/// only merges worlds handed to it builds the history `max_unusual` judges by, and a far bigger one waits for review.
#[test]
fn a_transferred_worlds_merge_counts_toward_the_mergers_usual_size() {
    let db = Db::new();
    setup(&db);
    run(
        &db,
        MAIN,
        "create merge policy big with (max_rows = 1000); create merge policy drift with (max_unusual = 3);
         create agent lax with (can = 'read,fork,write_own,merge_own,write_main', policy = 'big');
         create agent merger with (can = 'read,fork,write_own,merge_own,write_main', policy = 'drift')",
        &[],
    )
    .unwrap();
    let mut l = agent("lax", MAIN);
    let mut m = agent("merger", MAIN);
    let mut hand = |w: &str, from: i64, rows: i64| {
        l.run(
            &db,
            &format!(
                "create world {w}; use world {w}; insert into t select g, 'x' from generate_series({from}, {}) g",
                from + rows - 1
            ),
            &[],
        )
        .unwrap();
        l.run(&db, &format!("use world main; transfer world {w} to merger"), &[]).unwrap();
    };
    // ten one-row merges: drift's usual is one row
    for i in 0..10 {
        hand(&format!("w{i}"), 100 + i, 1);
        m.run(&db, &format!("merge world w{i} into main"), &[]).unwrap();
    }
    // ten rows is more than three times that
    hand("huge", 200, 10);
    let e = m.run(&db, "merge world huge into main", &[]).expect_err("far bigger than drift's merges usually are");
    assert!(e.message.contains("usually change"), "{}", e.message);
    let n = run(&db, MAIN, "select count(*) from t", &[]).unwrap().pop().unwrap().rows[0][0].to_text();
    assert_eq!(n, "11");
}
