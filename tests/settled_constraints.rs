//! A row both sides changed, settled by a merge or a rebase: the rows behind its UNIQUE and FOREIGN KEY constraints
//! match what it ends as, whichever side won and however it was settled. Before, they were merged key by key, so a
//! row settled as ours kept the parent's: its own value could be taken twice, and one nobody had was refused.

use chronos::sql::run;
use chronos::{Db, MAIN};
use std::collections::BTreeMap;

fn go(db: &Db, world: &str, sql: &str) {
    run(db, world, sql, &[]).unwrap_or_else(|e| panic!("{world}: {sql}: {} {}", e.code, e.message));
}

fn one(db: &Db, world: &str, sql: &str) -> String {
    run(db, world, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {}", e.message)).pop().unwrap().rows[0][0].to_text()
}

fn shop(db: &Db) {
    go(
        db,
        MAIN,
        "create table p (id int primary key, v text);
         insert into p values (1, 'x'), (2, 'x'), (3, 'x'), (4, 'x');
         create table u (id int primary key, email text unique, n int, p int references p(id), unique (n, p));
         insert into u values (1, 'a', 1, 1), (9, 'z', 9, 1)",
    );
}

/// The unique and reference rows of `u` in `world`.
fn kept(db: &Db, world: &str) -> BTreeMap<String, String> {
    let v = db.view_tx(world).unwrap();
    let mut out = BTreeMap::new();
    for p in ["_sonos_uniq/u/", "_sonos_ref/u/"] {
        out.extend(v.prefix(p).unwrap().map(|r| r.unwrap()).map(|(k, v)| (k, v.to_string())));
    }
    out
}

/// What `world` keeps behind `u`'s constraints is what its rows need, no more and no less.
fn sound(db: &Db, world: &str, what: &str) {
    let mut want = BTreeMap::new();
    for r in &run(db, world, "select id, email, n, p from u", &[]).unwrap()[0].rows {
        let v: Vec<String> = r.iter().map(|v| v.to_text()).collect();
        let null = |i: usize| r[i] == chronos::sql::Value::Null;
        let id = format!("\u{1}i{:016x}", v[0].parse::<u64>().unwrap() | 1 << 63); // an int key, as rows keep it
        if !null(1) {
            want.insert(format!("_sonos_uniq/u/u_email_key/[\"{}\"]", v[1]), id.clone());
        }
        if !null(2) && !null(3) {
            want.insert(format!("_sonos_uniq/u/u_n_p_key/[{},{}]", v[2], v[3]), id.clone());
        }
        if !null(3) {
            want.insert(format!("_sonos_ref/u/u_p_fkey/{}/{id}", v[3]), String::new());
        }
    }
    assert_eq!(kept(db, world), want, "{what}: {world}");
    assert_eq!(db.constraint_violations().unwrap(), [], "{what}");
}

#[test]
fn a_row_settled_as_ours_keeps_its_own_unique_value() {
    let db = Db::new();
    go(&db, MAIN, "create table u (id int primary key, email text unique, n int); insert into u values (1, 'a', 1)");
    go(&db, MAIN, "create world w");
    go(&db, "w", "update u set n = 5 where id = 1");
    go(&db, MAIN, "update u set email = 'c' where id = 1");
    go(&db, MAIN, "merge world w using ours");
    assert_eq!(one(&db, MAIN, "select email || n from u"), "a5");
    let e = run(&db, MAIN, "insert into u values (2, 'a', 2)", &[]).unwrap_err();
    assert_eq!(e.code, "23505", "row 1 has 'a': {}", e.message);
    go(&db, MAIN, "insert into u values (3, 'c', 3)"); // no row has it
    assert_eq!(db.constraint_violations().unwrap(), []);
}

/// Every way to settle a row, for changes that move its unique values and its reference on one side, the other or
/// both; merged into the parent, rebased onto it and then merged, and merged into another world.
#[test]
fn every_way_to_settle_a_row_leaves_its_constraint_rows_right() {
    let changes = [
        ("n = 5", "email = 'c', p = 2"),
        ("email = 'b', p = 3", "n = 6"),
        ("email = 'b', p = 3", "email = 'c', p = 2"),
        ("email = 'b', p = 3", "email = 'b', p = 3"),
        ("email = null, p = null", "email = 'c', p = 2"),
        ("email = 'b', n = 5", "email = null, p = null"),
    ];
    let hows = [
        "using ours",
        "using theirs",
        "by columns using ours",
        "by columns using theirs",
        "resolve ('u/1' = ours)",
        "resolve ('u/1' = theirs)",
        "resolve ('u/1' = delete)",
        r#"resolve ('u/1' = '{"id": 1, "email": "k", "n": 7, "p": 4}')"#,
    ];
    for (ours, theirs) in changes {
        for how in hows {
            for path in ["merge", "rebase", "into", "keys"] {
                let what = format!("w: {ours}; parent: {theirs}; {path} {how}");
                let db = Db::new();
                shop(&db);
                go(&db, MAIN, "create world other; create world w");
                go(&db, "w", &format!("update u set {ours} where id = 1"));
                let target = if path == "into" { "other" } else { MAIN };
                go(&db, target, &format!("update u set {theirs} where id = 1"));
                match path {
                    "merge" => go(&db, MAIN, &format!("merge world w {how}")),
                    "into" => go(&db, MAIN, &format!("merge world w into other {how}")),
                    "keys" => go(&db, MAIN, &format!("merge world w only keys ('u/1') {how}")),
                    _ => {
                        go(&db, MAIN, &format!("rebase world w {how}"));
                        sound(&db, "w", &what);
                        go(&db, MAIN, "merge world w");
                    }
                }
                sound(&db, target, &what);
                // the values the row ended without are free, and those it has are taken
                for (i, email) in ["a", "b", "c", "k"].into_iter().enumerate() {
                    let held = one(&db, target, &format!("select count(*) from u where email = '{email}'")) == "1";
                    let r = run(&db, target, &format!("insert into u values ({}, '{email}', 100, null)", 20 + i), &[]);
                    assert_eq!(r.is_err(), held, "{what}: '{email}'");
                }
                sound(&db, target, &what);
            }
        }
    }
}

/// A value the settled row gave up, taken by another row on either side, stays that row's; one both end up with is
/// refused.
#[test]
fn a_value_that_moved_to_another_row_stays_there() {
    // the parent moved 'a' on to row 2, and the world changed row 1's away too
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w");
    go(&db, "w", "update u set email = 'b' where id = 1");
    go(&db, MAIN, "update u set email = 'c' where id = 1; insert into u values (2, 'a', 2, 2)");
    go(&db, MAIN, "merge world w using ours");
    sound(&db, MAIN, "ours, the parent's row 2 took it");
    // the world moved it on, and its row 1 loses
    go(&db, MAIN, "create world w");
    go(&db, "w", "update u set email = 'd' where id = 1; insert into u values (3, 'b', 3, 3)");
    go(&db, MAIN, "update u set email = 'e' where id = 1");
    go(&db, MAIN, "merge world w using theirs");
    sound(&db, MAIN, "theirs, the world's row 3 took it");
    assert_eq!(one(&db, MAIN, "select string_agg(id || email, ',' order by id) from u"), "1e,2a,3b,9z");
    // settled as the parent has it, row 1 keeps the value the world gave row 4
    go(&db, MAIN, "create world w");
    go(&db, "w", "update u set email = 'f' where id = 1; insert into u values (4, 'e', 4, 3)");
    go(&db, MAIN, "update u set n = 50 where id = 1");
    let before = kept(&db, MAIN);
    assert_eq!(run(&db, MAIN, "merge world w using theirs", &[]).unwrap_err().code, "23505");
    assert_eq!(kept(&db, MAIN), before, "nothing was merged");
    let plan = db.merge_preview("w", &chronos::MergeOptions { how: chronos::Resolve::Theirs, ..Default::default() });
    assert!(plan.unwrap().blocked.is_some());
    go(&db, MAIN, "merge world w using ours");
    sound(&db, MAIN, "ours");
}

/// A row settled as the parent has it keeps its reference: the world can't delete what it references.
#[test]
fn a_settled_rows_reference_holds_what_it_references() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "insert into u values (2, 'b', 2, 2); create world w");
    go(&db, "w", "update u set p = 3 where id = 2; delete from p where id = 2");
    go(&db, MAIN, "update u set n = 20 where id = 2");
    assert_eq!(run(&db, MAIN, "merge world w using theirs", &[]).unwrap_err().code, "23503");
    go(&db, MAIN, "merge world w using ours");
    sound(&db, MAIN, "ours");
    assert_eq!(run(&db, MAIN, "delete from p where id = 3", &[]).unwrap_err().code, "23503");
}

/// Unique values from two columns, one changed on each side: the row combined has a pair neither side had.
#[test]
fn a_row_combined_by_columns_has_its_own_pair() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w");
    go(&db, "w", "update u set n = 5 where id = 1");
    go(&db, MAIN, "update u set p = 2 where id = 1");
    go(&db, MAIN, "merge world w by columns");
    sound(&db, MAIN, "by columns");
    assert_eq!(run(&db, MAIN, "insert into u values (2, 'b', 5, 2)", &[]).unwrap_err().code, "23505");
    go(&db, MAIN, "insert into u values (2, 'b', 1, 1)");
}

/// The world added a UNIQUE constraint and a column; the row both changed gets its entries as it ends.
#[test]
fn a_constraint_the_world_added_follows_the_settled_row() {
    for how in ["using ours", "using theirs"] {
        let db = Db::new();
        shop(&db);
        go(
            &db,
            MAIN,
            "create table t (id int primary key, v text, n int); insert into t values (1, 'a', 1), (2, 'b', 2)",
        );
        go(&db, MAIN, "create world w");
        go(&db, "w", "alter table t add column m int; alter table t add constraint t_v unique (v)");
        go(&db, "w", "update t set v = 'w', m = 1 where id = 1");
        go(&db, MAIN, "update t set v = 'm' where id = 1");
        go(&db, MAIN, &format!("merge world w {how}"));
        let (has, free) = if how == "using ours" { ("w", "m") } else { ("m", "w") };
        assert_eq!(one(&db, MAIN, "select v from t where id = 1"), has);
        assert_eq!(run(&db, MAIN, &format!("insert into t values (3, '{has}')"), &[]).unwrap_err().code, "23505");
        go(&db, MAIN, &format!("insert into t values (4, '{free}'), (5, 'a')"));
        assert_eq!(db.constraint_violations().unwrap(), []);
    }
}

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("chronos-settled-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

/// A merge logged as what it did (not as the rows it set) comes back with the same constraint rows, and one an older
/// Chronos logged comes back as that left it: what was written after it was accepted on that state.
#[test]
fn a_replayed_merge_is_as_it_was_made() {
    for old in [false, true] {
        let dir = tmp(if old { "old" } else { "new" });
        let made = || {
            let db = Db::open(&dir).unwrap();
            shop(&db);
            go(&db, MAIN, "insert into u values (2, 'b', 2, 2)");
            go(&db, MAIN, "create world other; create world w; create world r; create world o");
            for w in ["w", "r", "o"] {
                go(&db, w, "update u set n = 5 where id = 1");
                if !old {
                    go(&db, w, "update u set email = 'y', p = 3 where id = 2"); // (an old merge was refused)
                }
            }
            for w in [MAIN, "other"] {
                go(&db, w, "update u set email = 'c', p = 2 where id = 1");
                if !old {
                    go(&db, w, "update u set n = 7 where id = 2");
                }
            }
            chronos::test_log_logical(true);
            go(&db, MAIN, "merge world o into other using theirs");
            go(&db, MAIN, "rebase world r using ours");
            let how = if old { "using ours" } else { "resolve ('u/1' = ours, 'u/2' = theirs)" };
            go(&db, MAIN, &format!("merge world w {how}"));
            chronos::test_log_logical(false);
            if old {
                go(&db, MAIN, "insert into u values (3, 'a', 3, 3)"); // accepted then, though row 1 has it
            }
            [MAIN, "other", "r"]
                .map(|w| (kept(&db, w), one(&db, w, "select string_agg(u::text, ',' order by id) from u")))
        };
        let want = if old { chronos::merge_rechecks_off(made) } else { made() };
        let db = Db::open(&dir).unwrap();
        let now = [MAIN, "other", "r"]
            .map(|w| (kept(&db, w), one(&db, w, "select string_agg(u::text, ',' order by id) from u")));
        assert_eq!(now, want, "old: {old}");
        assert_eq!(db.constraint_violations().unwrap().is_empty(), !old);
        if !old {
            for w in [MAIN, "other", "r"] {
                sound(&db, w, "replayed");
            }
        }
        drop(db);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}

/// Random changes on both sides, settled at random: a merge that goes through leaves constraint rows that match.
#[test]
fn random_settled_merges_stay_sound() {
    let mut seed = 0x2545_f491_4f6c_dd1d_u64;
    let mut pick = |n: u64| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed % n
    };
    let mut merged = 0;
    for round in 0..300 {
        let db = Db::new();
        shop(&db);
        go(&db, MAIN, "insert into u values (2, 'b', 2, 2), (3, 'c', 3, 3); create world w");
        let mut log = vec![];
        for _ in 0..8 {
            let world = if pick(2) == 0 { MAIN } else { "w" };
            let (id, email, n, p) = (pick(5) + 1, ["a", "b", "c", "d", "e"][pick(5) as usize], pick(4), pick(4) + 1);
            let sql = match pick(6) {
                0 => format!("delete from u where id = {id}"),
                1 => format!("insert into u values ({id}, '{email}', {n}, {p})"),
                2 => format!("update u set n = {n} where id = {id}"),
                3 => format!("update u set p = {p} where id = {id}"),
                _ => format!("update u set email = '{email}' where id = {id}"),
            };
            let ok = run(&db, world, &sql, &[]).is_ok(); // (a constraint may refuse it)
            log.push(format!("{world}: {sql}: {ok}"));
        }
        let how = ["using ours", "using theirs", "by columns using ours", "by columns using theirs"][pick(4) as usize];
        let what = format!("round {round}: {log:#?} {how}");
        if pick(2) == 0 && run(&db, MAIN, &format!("rebase world w {how}"), &[]).is_ok() {
            sound(&db, "w", &what);
        }
        merged += run(&db, MAIN, &format!("merge world w {how}"), &[]).is_ok() as usize;
        sound(&db, MAIN, &what);
    }
    assert!(merged > 100, "{merged} of 300 merged");
}

/// What a merge by an older Chronos left wrong: VERIFY DATABASE lists it, and making the constraint again puts it
/// right.
#[test]
fn wrong_entries_an_older_merge_left_are_listed_and_can_be_remade() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w");
    go(&db, "w", "update u set n = 5 where id = 1");
    go(&db, MAIN, "update u set email = 'c', p = 2 where id = 1");
    chronos::merge_rechecks_off(|| go(&db, MAIN, "merge world w using ours"));
    let found = run(&db, MAIN, "verify database", &[]).unwrap().pop().unwrap();
    let found: Vec<String> = found.rows.iter().map(|r| r.last().unwrap().to_text()).collect();
    let has = |s: &str| assert!(found.iter().any(|f| f.starts_with(s)), "{s}: {found:#?}");
    has("u/1: its values for unique constraint \"u_email_key\" aren't kept as taken");
    has("u/1: unique constraint \"u_email_key\" keeps [\"c\"] as its values, which it doesn't have");
    has("u/1: its reference by foreign key u_p_fkey isn't kept");
    has("u/1: foreign key u_p_fkey keeps a reference it doesn't have");
    go(
        &db,
        MAIN,
        "alter table u drop constraint u_email_key; alter table u add constraint u_email_key unique (email);
         alter table u drop constraint u_n_p_key; alter table u add constraint u_n_p_key unique (n, p);
         alter table u drop constraint u_p_fkey;
         alter table u add constraint u_p_fkey foreign key (p) references p (id)",
    );
    sound(&db, MAIN, "made again");
}
