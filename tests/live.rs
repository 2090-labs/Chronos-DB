//! Live worlds (`WITH (live = true)`): a world that follows its parent as it moves, its own changes kept on top. A row
//! both sides changed stays as the world has it and in conflict, whatever moves after: no merge writes over the
//! parent's change unless someone says so. The parent never changes. (Beside a Postgres: tests/attach_live.rs.)

use chronos::sql::{Session, run};
use chronos::{Db, MAIN};
use serde_json::Value as Json;

fn one(db: &Db, world: &str, sql: &str) -> String {
    run(db, world, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {}", e.message)).pop().unwrap().rows[0][0].to_text()
}

fn go(db: &Db, world: &str, sql: &str) {
    run(db, world, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {}", e.message));
}

fn refused(db: &Db, world: &str, sql: &str) -> (String, String) {
    let e = run(db, world, sql, &[]).map(|_| ()).expect_err(sql);
    (e.code.to_string(), e.message)
}

fn shop(db: &Db) {
    go(
        db,
        MAIN,
        "create table t (id int primary key, v text, n int); insert into t values (1, 'a', 1), (2, 'b', 2), (3, 'c', 3);
         create table u (id int primary key, email text unique, n int); insert into u values (1, 'a@x', 1)",
    );
}

const ROWS: &str = "select string_agg(id || v || n, ',' order by id) from t";

/// The rows of live world `w` in conflict, by key.
fn conflicts(db: &Db, w: &str) -> Vec<String> {
    let s = db.live_status(w, true).unwrap();
    s["conflicts"].as_array().unwrap().iter().map(|c| c["key"].as_str().unwrap().to_string()).collect()
}

fn state(db: &Db, w: &str) -> String {
    db.live_status(w, false).unwrap()["state"].as_str().unwrap().to_string()
}

/// Brings live worlds up, none of them refused.
fn keep(db: &Db) {
    for (w, r) in db.keep_live() {
        r.unwrap_or_else(|e| panic!("{w}: {e}"));
    }
}

fn dir(tag: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!("chronos-live-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

#[test]
fn inserts_updates_and_deletes_come_in_and_the_worlds_own_stay() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w with (live = true); create world still");
    go(&db, "w", "update t set v = 'mine' where id = 1; insert into t values (50, 'own', 50)");
    let version = db.world("w").unwrap().version;
    go(&db, MAIN, "insert into t values (4, 'd', 4); update t set n = 20 where id = 2; delete from t where id = 3");
    assert_eq!(state(&db, "w"), "behind");
    assert_eq!(db.keep_live(), vec![("w".to_string(), Ok(3))]);
    assert_eq!(one(&db, "w", ROWS), "1mine1,2b20,4d4,50own50");
    assert_eq!(state(&db, "w"), "current");
    assert!(conflicts(&db, "w").is_empty());
    // what is its own is its diff, at the version someone may have looked at; the parent and other worlds are as they were
    assert_eq!(db.diff("w").unwrap().iter().filter(|c| c.key.starts_with("t/")).count(), 2);
    assert_eq!(db.world("w").unwrap().version, version);
    assert_eq!(one(&db, MAIN, ROWS), "1a1,2b20,4d4");
    assert_eq!(one(&db, "still", ROWS), "1a1,2b2,3c3");
    // nothing moved: nothing done
    assert!(db.keep_live().is_empty());
    go(&db, MAIN, "merge world w");
    assert_eq!(one(&db, MAIN, ROWS), "1mine1,2b20,4d4,50own50");
}

#[test]
fn a_row_both_changed_is_a_conflict_until_someone_settles_it() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w with (live = true)");
    go(&db, "w", "update t set n = 100 where id = 1; delete from t where id = 2; insert into t values (9, 'w', 9)");
    go(&db, MAIN, "update t set n = 7 where id = 1; update t set n = 8 where id = 2; insert into t values (9, 'm', 9)");
    go(&db, MAIN, "update t set n = 30 where id = 3");
    keep(&db);
    // the world's stay, the rest came in past them
    assert_eq!(one(&db, "w", ROWS), "1a100,3c30,9w9");
    assert_eq!(conflicts(&db, "w"), ["t/1", "t/2", "t/9"]);
    let s = db.live_status("w", true).unwrap();
    let c = &s["conflicts"][0];
    assert_eq!((&c["base"]["n"], &c["ours"]["n"], &c["theirs"]["n"]), (&1.into(), &100.into(), &7.into()), "{s}");
    assert!(c["detail"].as_str().unwrap().contains("both changed n"), "{s}");
    assert_eq!(db.live_status("w", false).unwrap()["conflicts"][0].get("ours"), None);
    // still conflicts after the parent moves on, against its newest row
    go(&db, MAIN, "update t set n = 70 where id = 1; insert into t values (5, 'e', 5)");
    keep(&db);
    assert_eq!(one(&db, "w", ROWS), "1a100,3c30,5e5,9w9");
    assert_eq!(db.live_status("w", true).unwrap()["conflicts"][0]["theirs"]["n"], Json::from(70));
    // so no merge writes over the parent's change
    let before = one(&db, MAIN, ROWS);
    let (code, m) = refused(&db, MAIN, "merge world w");
    assert_eq!(code, "40001", "{m}");
    assert!(m.contains("t/1"), "{m}");
    assert_eq!(one(&db, MAIN, ROWS), before);
    // settled in the world: one each way
    go(&db, MAIN, "rebase world w resolve ('t/1' = ours, 't/2' = theirs, 't/9' = theirs)");
    assert!(conflicts(&db, "w").is_empty());
    assert_eq!(one(&db, "w", ROWS), "1a100,2b8,3c30,5e5,9m9");
    // and it goes on following
    go(&db, MAIN, "update t set n = 80 where id = 2");
    keep(&db);
    assert_eq!(one(&db, "w", ROWS), "1a100,2b80,3c30,5e5,9m9");
    go(&db, MAIN, "merge world w");
    assert_eq!(one(&db, MAIN, ROWS), "1a100,2b80,3c30,5e5,9m9");
}

#[test]
fn a_conflict_ends_when_the_two_sides_agree_again() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w with (live = true)");
    go(&db, "w", "update t set n = 100 where id = 1; update t set n = 200 where id = 2");
    go(&db, MAIN, "update t set n = 5 where id = 1; update t set n = 5 where id = 2");
    keep(&db);
    assert_eq!(conflicts(&db, "w"), ["t/1", "t/2"]);
    // the parent goes back to what both started from; and to what the world has
    go(&db, MAIN, "update t set n = 1 where id = 1; update t set n = 200 where id = 2");
    keep(&db);
    assert!(conflicts(&db, "w").is_empty());
    assert_eq!(one(&db, "w", ROWS), "1a100,2b200,3c3");
    assert_eq!(db.diff("w").unwrap().iter().filter(|c| c.key.starts_with("t/")).count(), 1, "t/1 alone is its own");
    // the world undoing its change takes the parent's at the next move
    go(&db, MAIN, "update t set n = 6 where id = 1");
    keep(&db);
    go(&db, "w", "update t set n = 1 where id = 1");
    go(&db, MAIN, "update t set n = 31 where id = 3");
    keep(&db);
    assert_eq!(one(&db, "w", ROWS), "1a6,2b200,3c31");
    go(&db, MAIN, "merge world w");
}

#[test]
fn tables_set_to_merge_by_columns_combine_here_too() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "alter table t set (merge_by_columns = true); create world w with (live = true)");
    go(&db, "w", "update t set n = 100 where id = 1; update t set n = 200 where id = 2");
    go(&db, MAIN, "update t set v = 'm' where id = 1; update t set n = 5 where id = 2");
    keep(&db);
    assert_eq!(one(&db, "w", ROWS), "1m100,2b200,3c3");
    assert_eq!(conflicts(&db, "w"), ["t/2"], "the same column");
}

/// Combined by columns too when the parent's table has other columns by then: the world's change and the parent's, to a
/// column that was there, both.
#[test]
fn rows_combine_when_the_parents_columns_changed_too() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world s with (sandbox = true, live = true)");
    go(&db, "s", "update t set n = 100 where id = 1; update t set n = 200 where id = 2");
    go(&db, MAIN, "alter table t add column tag text; update t set tag = 'k', v = 'm' where id = 1; update t set n = 5 where id = 2");
    keep(&db);
    assert_eq!(one(&db, "s", ROWS), "1m100,2b200,3c3");
    assert_eq!(one(&db, "s", "select tag from t where id = 1"), "k");
    assert_eq!(conflicts(&db, "s"), ["t/2"], "the same column");
    // and the parent's table as the world has it again: nothing left of it but the world's own
    go(&db, MAIN, "update t set v = 'z' where id = 1");
    keep(&db);
    assert_eq!(one(&db, "s", ROWS), "1z100,2b200,3c3");
}

/// A NOT NULL one side made holds for the rows the other brings: a live world is blocked, a merge refused.
#[test]
fn a_not_null_made_on_one_side_holds_for_the_others_rows() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world s with (sandbox = true, live = true)");
    go(&db, "s", "alter table t alter column n set not null, add column note text not null default 'x'");
    go(&db, MAIN, "insert into t values (4, 'd', 4)");
    keep(&db);
    assert_eq!(one(&db, "s", "select n || note from t where id = 4"), "4x");
    for bad in ["insert into t values (5, 'e', null)", "update t set n = null where id = 1"] {
        go(&db, MAIN, bad);
        let done = db.keep_live();
        assert!(done.iter().all(|d| d.1.is_err()), "{bad}: {done:?}");
        assert_eq!(state(&db, "s"), "blocked", "{bad}");
        assert_eq!(one(&db, "s", "select count(*) from t where n is null"), "0", "{bad}");
        go(&db, MAIN, "delete from t where id = 5; update t set n = 1 where n is null");
        keep(&db);
        assert_eq!(state(&db, "s"), "current", "{bad}");
    }
    assert_eq!(db.world_violations("s").unwrap(), Vec::<String>::new());
    // an ordinary merge, the parent's NOT NULL newer than the world
    go(&db, MAIN, "create world w");
    go(&db, "w", "insert into t values (9, null, 9)");
    go(&db, MAIN, "alter table t alter column v set not null");
    let (code, said) = refused(&db, MAIN, "merge world w");
    assert!(code == "23502" && said.contains("t/9"), "{code} {said}");
    assert_eq!(one(&db, MAIN, "select count(*) from t where v is null"), "0");
}

/// A generated column one side has is worked out for the rows the other brings, new or changed, by either way of
/// following, and by an ordinary merge whichever side made it.
#[test]
fn a_generated_column_is_worked_out_for_the_other_sides_rows() {
    let twice = "select string_agg(id || ':' || coalesce(twice::text, '-'), ',' order by id) from t";
    for whole in [false, true] {
        let db = Db::new();
        shop(&db);
        db.live_whole(whole);
        go(&db, MAIN, "create world s with (sandbox = true, live = true)");
        go(&db, "s", "alter table t add column twice int generated always as (n * 2) stored; create index t_twice on t (twice)");
        go(&db, MAIN, "insert into t values (4, 'd', 4); update t set n = 20 where id = 2");
        keep(&db);
        assert_eq!(one(&db, "s", twice), "1:2,2:40,3:6,4:8", "{whole}");
        assert_eq!(one(&db, "s", "select id from t where twice = 8"), "4", "{whole}");
        // the same rows again, and one gone
        go(&db, MAIN, "update t set n = 5 where id in (2, 4); delete from t where id = 3");
        keep(&db);
        assert_eq!(one(&db, "s", twice), "1:2,2:10,4:10", "{whole}");
        assert!(conflicts(&db, "s").is_empty(), "{whole}: {:?}", conflicts(&db, "s"));
        assert_eq!(db.world_violations("s").unwrap(), Vec::<String>::new(), "{whole}");
    }
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world made; create world row");
    go(&db, "made", "alter table t add column twice int generated always as (n * 2) stored");
    go(&db, "row", "insert into t values (5, 'e', 5)");
    go(&db, MAIN, "insert into t values (4, 'd', 4); merge world made");
    assert_eq!(one(&db, MAIN, twice), "1:2,2:4,3:6,4:8");
    go(&db, MAIN, "merge world row");
    assert_eq!(one(&db, MAIN, twice), "1:2,2:4,3:6,4:8,5:10");
}

/// A length or a precision one side gave a column holds for the other's rows: one too long is refused, a number rounded.
#[test]
fn a_columns_limits_hold_for_the_other_sides_rows() {
    for whole in [false, true] {
        let db = Db::new();
        go(&db, MAIN, "create table e (id int primary key, v text, x numeric); insert into e values (1, 'a', 1.25)");
        db.live_whole(whole);
        go(&db, MAIN, "create world s with (sandbox = true, live = true)");
        go(&db, "s", "alter table e alter column v type varchar(3), alter column x type numeric(6, 1)");
        go(&db, "s", "alter table e add column twice numeric generated always as (x * 2) stored");
        go(&db, MAIN, "insert into e values (2, 'abc', 2.26)");
        keep(&db);
        assert_eq!(one(&db, "s", "select twice from e where id = 2"), "4.6", "from the value as rounded: {whole}");
        assert_eq!(one(&db, "s", "select string_agg(id || v || x, ',' order by id) from e"), "1a1.3,2abc2.3", "{whole}");
        go(&db, MAIN, "insert into e values (3, 'abcd', 3)");
        let done = db.keep_live();
        assert!(done[0].1.as_ref().unwrap_err().contains("e/3"), "{whole}: {done:?}");
        assert_eq!(state(&db, "s"), "blocked", "{whole}");
        go(&db, MAIN, "update e set v = 'abd' where id = 3");
        keep(&db);
        assert_eq!(one(&db, "s", "select v from e where id = 3"), "abd", "{whole}");
    }
    let db = Db::new();
    go(&db, MAIN, "create table e (id int primary key, v text); create world w; create world short");
    go(&db, "w", "insert into e values (1, 'abcd')");
    go(&db, "short", "alter table e alter column v type varchar(3)");
    go(&db, MAIN, "merge world short");
    assert_eq!(refused(&db, MAIN, "merge world w").0, "22001");
    go(&db, "w", "update e set v = 'abc'");
    go(&db, MAIN, "merge world w");
    assert_eq!(one(&db, MAIN, "select v from e"), "abc");
}

/// A UNIQUE or foreign key the parent made since the fork holds for the rows a world brings: two of one value are
/// refused, and one that goes in is held to it from then on. On a plain column and on a generated one.
#[test]
fn a_constraint_the_parent_made_holds_for_the_rows_a_world_brings() {
    for (n, made) in [
        "alter table e add constraint e_n unique (n)",
        "alter table e add column g int generated always as (n * 2) stored unique",
    ]
    .iter()
    .enumerate()
    {
        let db = Db::new();
        go(&db, MAIN, "create table e (id int primary key, n int); create world two; create world one");
        go(&db, "two", "insert into e values (1, 7), (2, 7)");
        go(&db, "one", "insert into e values (3, 7)");
        go(&db, MAIN, made);
        assert_eq!(refused(&db, MAIN, "merge world two").0, "23505", "{made}");
        assert_eq!(one(&db, MAIN, "select count(*) from e"), "0", "{made}");
        go(&db, MAIN, "merge world one");
        assert_eq!(refused(&db, MAIN, "insert into e (id, n) values (4, 7)").0, "23505", "{made}");
        assert_eq!(refused(&db, MAIN, "merge world two").0, "23505", "{made}");
        assert_eq!(db.world_violations(MAIN).unwrap(), Vec::<String>::new(), "{made}");
        if n == 1 {
            // worked out otherwise since: the old values are free, the new ones held
            go(&db, MAIN, "insert into e (id, n) values (5, 1); create world other");
            go(&db, "other", "alter table e drop column g; alter table e add column g int generated always as (n * 3) stored unique");
            go(&db, MAIN, "insert into e (id, n) values (6, 2); merge world other");
            assert_eq!(one(&db, MAIN, "select string_agg(id || ':' || g, ',' order by id) from e"), "3:21,5:3,6:6");
            assert_eq!(db.world_violations(MAIN).unwrap(), Vec::<String>::new());
        }
    }
    let db = Db::new();
    go(&db, MAIN, "create table p (id int primary key); insert into p values (1); create table c (id int primary key, p int)");
    go(&db, MAIN, "create world w");
    go(&db, "w", "insert into c values (1, 1)");
    go(&db, MAIN, "alter table c add constraint c_p foreign key (p) references p (id); merge world w");
    assert_eq!(refused(&db, MAIN, "delete from p where id = 1").0, "23503");
    assert_eq!(db.world_violations(MAIN).unwrap(), Vec::<String>::new());
}

/// A column a sandbox gave another type: the parent's rows come in as that type, by either way of following.
#[test]
fn a_column_a_sandbox_retyped_takes_the_parents_rows() {
    for whole in [false, true] {
        let db = Db::new();
        shop(&db);
        db.live_whole(whole);
        go(&db, MAIN, "create world s with (sandbox = true, live = true)");
        go(&db, "s", "alter table t alter column n type text using 'n' || n");
        go(&db, MAIN, "insert into t values (4, 'd', 4); update t set n = 20 where id = 2");
        keep(&db);
        assert_eq!(one(&db, "s", "select pg_typeof(n)::text from t where id = 4"), "text", "{whole}");
        assert_eq!(one(&db, "s", "select count(*) from t where n = '4' and n || 'x' = '4x'"), "1", "{whole}");
        assert_eq!(one(&db, "s", "select n from t where id = 1"), "n1", "{whole}");
        assert_eq!(db.world_violations("s").unwrap(), Vec::<String>::new(), "{whole}");
    }
}

/// The index rows behind a row in conflict stay its own: a UNIQUE value is taken or free as the world's rows say.
#[test]
fn unique_values_follow_the_row_kept() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create index on u (email); create world w with (live = true); create world x with (live = true)");
    go(&db, "w", "update u set n = 5 where id = 1");
    go(&db, "x", "update u set email = 'x@x' where id = 1");
    go(&db, MAIN, "update u set email = 'c@x' where id = 1");
    keep(&db);
    for (w, has) in [("w", "a@x"), ("x", "x@x")] {
        assert_eq!(conflicts(&db, w), ["u/1"]);
        assert_eq!(db.world_violations(w).unwrap(), Vec::<String>::new());
        assert_eq!(one(&db, w, &format!("select count(*) from u where email = '{has}'")), "1");
        assert_eq!(one(&db, w, "select count(*) from u where email = 'c@x'"), "0");
        assert_eq!(refused(&db, w, &format!("insert into u values (7, '{has}', 0)")).0, "23505");
        go(&db, w, "insert into u values (8, 'c@x', 0)");
        assert_eq!(db.world_violations(w).unwrap(), Vec::<String>::new());
    }
    // the parent's row, taken: its values with it
    go(&db, "w", "delete from u where id = 8");
    go(&db, MAIN, "rebase world w using theirs");
    assert_eq!(one(&db, "w", "select email || n from u"), "c@x1");
    assert_eq!(refused(&db, "w", "insert into u values (7, 'c@x', 0)").0, "23505");
    go(&db, "w", "insert into u values (7, 'a@x', 0)");
    assert_eq!(db.world_violations("w").unwrap(), Vec::<String>::new());
}

#[test]
fn a_parents_new_columns_come_in_under_the_worlds_changes() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w with (live = true)");
    go(&db, "w", "update t set v = 'mine' where id = 1; insert into t values (50, 'own', 50)");
    // a column added and filled, one renamed, one retyped: the world changed none of what the parent did
    go(&db, MAIN, "alter table t add column tag text; update t set tag = 'k' || id");
    keep(&db);
    assert!(conflicts(&db, "w").is_empty(), "{:?}", conflicts(&db, "w"));
    assert_eq!(
        one(&db, "w", "select string_agg(v || coalesce(tag, '-'), ',' order by id) from t"),
        "minek1,bk2,ck3,own-"
    );
    go(&db, MAIN, "alter table t rename column v to name");
    go(&db, MAIN, "alter table t alter column n type bigint; update t set n = 5000000000 where id = 2");
    keep(&db);
    assert!(conflicts(&db, "w").is_empty(), "{:?}", conflicts(&db, "w"));
    assert_eq!(one(&db, "w", "select string_agg(name || n, ',' order by id) from t"), "mine1,b5000000000,c3,own50");
    // a column the world changed too: a conflict, its value kept under the column's new name
    go(&db, "w", "update t set tag = 'w' where id = 3");
    go(&db, MAIN, "alter table t rename column tag to label; update t set label = 'm' where id = 3");
    keep(&db);
    assert_eq!(conflicts(&db, "w"), ["t/3"]);
    assert_eq!(one(&db, "w", "select label from t where id = 3"), "w");
    // dropped: gone here too, and with it the conflict
    go(&db, MAIN, "alter table t drop column label");
    keep(&db);
    assert!(conflicts(&db, "w").is_empty(), "{:?}", conflicts(&db, "w"));
    go(&db, MAIN, "merge world w");
    assert_eq!(one(&db, MAIN, "select string_agg(name || n, ',' order by id) from t"), "mine1,b5000000000,c3,own50");
}

#[test]
fn what_cant_be_brought_up_says_why_and_goes_on_once_it_can() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w with (live = true)");
    go(&db, "w", "insert into u values (2, 'new@x', 2)");
    go(&db, MAIN, "insert into u values (3, 'new@x', 3); update t set n = 9 where id = 1");
    let done = db.keep_live();
    assert!(done[0].1.as_ref().unwrap_err().contains("same values for unique constraint"), "{done:?}");
    let s = db.live_status("w", false).unwrap();
    assert_eq!(s["state"], "blocked", "{s}");
    assert!(s["reason"].as_str().unwrap().contains("u/2"), "{s}");
    assert_eq!(one(&db, "w", ROWS), "1a1,2b2,3c3", "as it was");
    assert!(db.keep_live().is_empty(), "said once, and not tried again with nothing moved");
    // the world lets the value go: followed again
    go(&db, "w", "update u set email = 'other@x' where id = 2");
    keep(&db);
    assert_eq!(state(&db, "w"), "current");
    assert_eq!(one(&db, "w", ROWS), "1a9,2b2,3c3");
    assert_eq!(one(&db, "w", "select string_agg(email, ',' order by id) from u"), "a@x,other@x,new@x");
    // a table each side gave a column of its own: both; one both gave the same name, of two types: neither
    go(&db, "w", "alter table t add column a int");
    go(&db, MAIN, "alter table t add column b int");
    keep(&db);
    assert_eq!(one(&db, "w", "select count(*) from t where a is null and b is null"), "3");
    go(&db, "w", "alter table t add column c int");
    go(&db, MAIN, "alter table t add column c text");
    let done = db.keep_live();
    assert!(done[0].1.as_ref().unwrap_err().contains("both sides changed table t"), "{done:?}");
}

/// Reads it decided on that changed come in, and hold its merge as they would have.
#[test]
fn reads_that_went_stale_still_hold_the_merge() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w with (live = true, check_reads = true)");
    assert_eq!(one(&db, "w", "select n from t where id = 2"), "2");
    go(&db, "w", "update t set n = 100 where id = 1");
    go(&db, MAIN, "update t set n = 20 where id = 2");
    keep(&db);
    assert_eq!(one(&db, "w", "select n from t where id = 2"), "20");
    let s = db.live_status("w", false).unwrap();
    assert!(s["stale_reads"][0].as_str().unwrap().contains("t/2"), "{s}");
    assert!(one(&db, "w", "check reads").contains("main"));
    let (code, m) = refused(&db, MAIN, "merge world w");
    assert!(code == "40001" && m.contains("t/2"), "{m}");
    // later moves don't lose it, nor pile it up
    for n in 21..24 {
        go(&db, MAIN, &format!("update t set n = {n} where id = 2"));
        keep(&db);
    }
    assert_eq!(db.live_status("w", false).unwrap()["stale_reads"].as_array().unwrap().len(), 1);
    // a person's way past it, as for any world
    go(&db, MAIN, "alter world w set (check_reads = false)");
    go(&db, MAIN, "merge world w");
    assert_eq!(one(&db, MAIN, ROWS), "1a100,2b23,3c3");
}

#[test]
fn a_world_held_for_a_person_stays_as_they_see_it() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create merge policy small with (max_rows = 1)");
    go(&db, MAIN, "create agent bot with (can = 'read,fork,write_own,write_main,merge_own', policy = 'small')");
    let mut bot = Session::new(MAIN);
    bot.agent = Some("bot".into());
    bot.run(&db, "create world w with (live = true); use world w; update t set n = n + 100 where id < 3", &[]).unwrap();
    let e = bot.run(&db, "merge world w", &[]).unwrap_err();
    assert!(e.message.contains("SHOW REVIEWS"), "{}", e.message);
    let version = db.world("w").unwrap().version;
    go(&db, MAIN, "update t set n = 30 where id = 3; update t set n = 9 where id = 1");
    db.keep_live();
    assert_eq!(state(&db, "w"), "paused");
    assert_eq!(one(&db, "w", ROWS), "1a101,2b102,3c3");
    // approved: the row main changed meanwhile is a conflict, as it is for any world
    let (code, m) = refused(&db, MAIN, &format!("merge world w at version {version}"));
    assert!(code == "40001" && m.contains("t/1"), "{m}");
    go(&db, MAIN, &format!("merge world w at version {version} using ours"));
    assert_eq!(one(&db, MAIN, ROWS), "1a101,2b102,3c30");
}

/// An agent can't settle a conflict its own way in the world, where its merge policy would have a person look.
#[test]
fn an_agent_cant_settle_an_overwrite_past_its_policy() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create merge policy careful");
    go(&db, MAIN, "create agent bot with (can = 'read,fork,write_own,write_main,merge_own', policy = 'careful')");
    let mut bot = Session::new(MAIN);
    bot.agent = Some("bot".into());
    bot.run(&db, "create world w with (live = true); use world w; update t set n = 100 where id = 1", &[]).unwrap();
    go(&db, MAIN, "update t set n = 7 where id = 1");
    keep(&db);
    assert_eq!(conflicts(&db, "w"), ["t/1"]);
    let e = bot.run(&db, "rebase world w using ours", &[]).unwrap_err();
    assert!(e.code == "42501" && e.message.contains("overwrite"), "{}", e.message);
    assert_eq!(conflicts(&db, "w"), ["t/1"]);
    let e = bot.run(&db, "merge world w", &[]).unwrap_err();
    assert!(e.code == "40001" && e.message.contains("t/1"), "{} {}", e.code, e.message);
    assert_eq!(one(&db, MAIN, "select n from t where id = 1"), "7");
    bot.run(&db, "rebase world w using theirs", &[]).unwrap();
    assert!(conflicts(&db, "w").is_empty());
}

/// Through a restart: from the log alone, and from a checkpoint.
#[test]
fn conflicts_survive_a_restart() {
    for checkpoint in [false, true] {
        let d = dir(&format!("restart-{checkpoint}"));
        let version = {
            let db = Db::open(&d).unwrap();
            shop(&db);
            go(&db, MAIN, "create world w with (live = true, durable = true)");
            go(&db, "w", "update t set n = 100 where id = 1; update u set n = 5 where id = 1");
            go(&db, MAIN, "update t set n = 7 where id = 1; update u set email = 'c@x' where id = 1");
            keep(&db);
            go(&db, MAIN, "update t set n = 20 where id = 2; insert into t values (4, 'd', 4)");
            keep(&db);
            go(&db, "w", "update t set v = 'after' where id = 3");
            assert_eq!(conflicts(&db, "w"), ["t/1", "u/1"]);
            if checkpoint {
                db.checkpoint().unwrap();
            }
            db.world("w").unwrap().version
        };
        let db = Db::open(&d).unwrap();
        assert_eq!(db.world("w").unwrap().version, version);
        assert_eq!(conflicts(&db, "w"), ["t/1", "u/1"], "checkpoint: {checkpoint}");
        assert_eq!(one(&db, "w", ROWS), "1a100,2b20,3after3,4d4");
        assert_eq!(db.world_violations("w").unwrap(), Vec::<String>::new());
        assert_eq!(refused(&db, MAIN, "merge world w").0, "40001");
        // still live
        go(&db, MAIN, "delete from t where id = 4");
        keep(&db);
        assert_eq!(one(&db, "w", ROWS), "1a100,2b20,3after3");
        let what = run(&db, MAIN, "show history for world w", &[]).unwrap().pop().unwrap();
        assert!(what.rows.iter().any(|r| r[2].to_text() == "followed main"), "{:?}", what.rows);
        drop(db);
        std::fs::remove_dir_all(&d).unwrap();
    }
}

/// A client's transaction open in the world while its parent's changes come in: its other rows go through; a row that
/// moved under it is refused, to try again, never written over unseen.
#[test]
fn a_transaction_open_in_the_world_is_told_when_its_row_moved() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world w with (live = true)");
    let mut s = Session::new("w");
    s.run(&db, "begin; update t set n = 100 where id = 1", &[]).unwrap();
    go(&db, MAIN, "update t set n = 20 where id = 2");
    keep(&db);
    s.run(&db, "commit", &[]).unwrap();
    assert_eq!(one(&db, "w", ROWS), "1a100,2b20,3c3");
    s.run(&db, "begin; update t set n = 300 where id = 3", &[]).unwrap();
    go(&db, MAIN, "update t set n = 7 where id = 3");
    keep(&db);
    let e = s.run(&db, "commit", &[]).unwrap_err();
    assert_eq!(e.code, "40001", "{}", e.message);
    let _ = s.run(&db, "rollback", &[]);
    assert_eq!(one(&db, "w", ROWS), "1a100,2b20,3c7");
}

#[test]
fn live_is_set_and_unset_and_main_has_none() {
    let db = Db::new();
    shop(&db);
    assert!(run(&db, MAIN, "create world w with (live = 'often')", &[]).is_err());
    go(&db, MAIN, "create world w");
    assert_eq!(state(&db, "w"), "off");
    go(&db, MAIN, "update t set n = 9 where id = 1");
    assert!(db.keep_live().is_empty());
    go(&db, MAIN, "alter world w set (live = true)");
    keep(&db);
    assert_eq!(one(&db, "w", ROWS), "1a9,2b2,3c3");
    assert_eq!(db.live_worlds(), ["w"]);
    go(&db, MAIN, "alter world w set (live = false); update t set n = 10 where id = 1");
    assert!(db.keep_live().is_empty());
    assert_eq!(one(&db, "w", ROWS), "1a9,2b2,3c3");
    assert!(db.set_meta(MAIN, serde_json::json!({ "live": true })).is_err());
    // a live world of a live world: each follows its own parent, in one go
    go(&db, MAIN, "alter world w set (live = true); create world kid from w with (live = true)");
    go(&db, "kid", "update t set n = 33 where id = 3");
    go(&db, MAIN, "update t set n = 11 where id = 1");
    keep(&db);
    assert_eq!(one(&db, "kid", ROWS), "1a11,2b2,3c33");
}

/// A sandbox never merges, nor does a world forked from it; it takes table changes, and goes on following its parent.
#[test]
fn a_sandbox_never_merges() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world s with (sandbox = true); create world plain");
    go(&db, "s", "update t set n = 100 where id = 1");
    go(&db, MAIN, "create world kid from s; create world grandkid from kid; create world other with (sandbox = true)");
    go(&db, "kid", "update t set n = 5 where id = 2");
    for sql in [
        "merge world s",
        "merge world s dry run",
        "merge world s using ours",
        "merge world s only tables (t)",
        "merge world s only keys ('t/1')",
        "merge world s into plain",
        "merge world kid into main",
        "merge world kid into plain",
        "merge world grandkid into main",
        "propose merge of world s",
        "consolidate main only children (s)",
        "alter world s set (sandbox = false)",
    ] {
        assert!(run(&db, MAIN, sql, &[]).is_err(), "{sql}");
    }
    assert!(refused(&db, MAIN, "merge world s").1.contains("never merges"));
    assert!(run(&db, MAIN, "create world x with (sandbox = 1)", &[]).is_err());
    assert_eq!((one(&db, MAIN, ROWS), one(&db, "plain", ROWS)), ("1a1,2b2,3c3".into(), "1a1,2b2,3c3".into()));
    // forked by its ID, by the agent whose it is: a sandbox too
    let can = Some(vec![chronos::Can::Read, chronos::Can::Fork, chronos::Can::WriteOwn]);
    db.create_agent("bot", &chronos::AgentSpec { can, ..Default::default() }).unwrap();
    let bot = db.as_agent("bot").unwrap();
    let id = bot.fork(MAIN, "its_own", serde_json::json!({ "sandbox": true })).unwrap().id;
    bot.fork(&id, "by_agent", Json::Null).unwrap();
    go(&db, "by_agent", "update t set n = 7 where id = 3");
    let (code, said) = refused(&db, MAIN, "merge world by_agent into main");
    assert!(code == "0A000" && said.contains("never merges"), "{code} {said}");
    // among sandboxes, as any worlds
    go(&db, MAIN, "merge world grandkid; merge world kid");
    assert_eq!(one(&db, "s", ROWS), "1a100,2b5,3c3");
}

/// An app's migration in a live sandbox: a column added and filled in every row, an index, a table of its own. Its
/// parent's changes go on coming in under it, to the very rows it filled.
#[test]
fn a_live_sandbox_goes_on_following_after_a_migration() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world s with (sandbox = true, live = true)");
    go(
        &db,
        "s",
        "alter table t add column note text; update t set note = 'n' || id; create index t_note on t (note);
         create table extra (id int primary key, t_id int references t (id)); insert into extra values (1, 1);
         alter table t alter column n type bigint; alter table t add constraint t_un unique (note)",
    );
    go(&db, MAIN, "update t set n = 20 where id = 2; insert into t values (4, 'd', 4); delete from t where id = 3");
    keep(&db);
    let all = "select string_agg(id || v || n || coalesce(note, '-'), ',' order by id) from t";
    assert_eq!(one(&db, "s", all), "1a1n1,2b20n2,4d4-");
    assert!(conflicts(&db, "s").is_empty(), "{:?}", conflicts(&db, "s"));
    assert_eq!(one(&db, "s", "select id from t where note = 'n2'"), "2");
    go(&db, "s", "insert into t values (30, 'x', 0, 'n3'); delete from t where id = 30"); // free again: row 3 is gone
    assert_eq!(db.world_violations("s").unwrap(), Vec::<String>::new());
    // the same column changed on both: the sandbox's stays, said
    go(&db, "s", "update t set n = 1000 where id = 1; update t set n = 2000 where id = 2");
    go(&db, MAIN, "update t set n = 7, v = 'A' where id = 1; delete from t where id = 2");
    keep(&db);
    assert_eq!(one(&db, "s", "select n || note from t where id = 1"), "1000n1");
    assert_eq!(one(&db, "s", "select n || note from t where id = 2"), "2000n2", "deleted there, changed here");
    assert_eq!(conflicts(&db, "s"), ["t/1", "t/2"]);
    // the parent gets another column meanwhile: both are there
    go(&db, "s", "drop index t_note");
    go(&db, MAIN, "alter table u add column seen int; update u set seen = 3");
    go(&db, "s", "alter table u add column mine int; update u set mine = 9");
    keep(&db);
    assert_eq!(one(&db, "s", "select email || seen || mine from u"), "a@x39");
    go(&db, MAIN, "update u set seen = 4");
    keep(&db);
    assert_eq!(one(&db, "s", "select email || seen || mine from u"), "a@x49");
    assert_eq!(db.world_violations("s").unwrap(), Vec::<String>::new());
}

/// The migration tried in the sandbox, then run on its parent: the two agree, and the sandbox goes on.
#[test]
fn a_migration_tried_first_then_made_in_the_parent_is_taken_as_one() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world s with (sandbox = true, live = true)");
    go(
        &db,
        "s",
        "alter table t add column note text; create index t_note on t (note); update t set note = 'mine' where id = 1",
    );
    go(
        &db,
        MAIN,
        "alter table t add column note text; update t set note = 'real'; insert into t values (4, 'd', 4, 'real')",
    );
    keep(&db);
    let notes = "select string_agg(note, ',' order by id) from t";
    assert_eq!(one(&db, "s", notes), "mine,real,real,real");
    assert_eq!(conflicts(&db, "s"), ["t/1"]);
    assert_eq!(one(&db, "s", "select count(*) from t where note = 'real'"), "3", "by its index, kept");
    assert_eq!(db.world_violations("s").unwrap(), Vec::<String>::new());
    go(&db, MAIN, "update t set v = 'z' where id = 2");
    keep(&db);
    assert_eq!(one(&db, "s", "select v from t where id = 2"), "z");
}

#[test]
fn a_table_a_live_sandbox_dropped_stays_dropped() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "create world s with (sandbox = true, live = true)");
    go(&db, "s", "drop table u; update t set n = 5 where id = 1");
    go(
        &db,
        MAIN,
        "insert into u values (2, 'b@x', 2); update u set n = 9 where id = 1; update t set n = 20 where id = 2",
    );
    keep(&db);
    assert_eq!(refused(&db, "s", "select * from u").0, "42P01");
    assert_eq!(one(&db, "s", ROWS), "1a5,2b20,3c3");
    assert!(conflicts(&db, "s").is_empty());
    // made again: empty, whatever its parent has under that name
    go(&db, "s", "create table u (id int primary key, email text unique)");
    assert_eq!(one(&db, "s", "select count(*) from u"), "0");
    go(&db, "s", "insert into u values (1, 'b@x')");
}

/// Masked columns stay masked through any table change an agent may make in a sandbox.
#[test]
fn a_migration_never_shows_a_masked_value() {
    let db = Db::new();
    shop(&db);
    go(&db, MAIN, "alter table u alter column email set masked with null");
    go(&db, MAIN, "create agent dev with (can = 'read_main,read_own,fork,write_own')");
    let mut dev = Session::new(MAIN);
    dev.agent = Some("dev".into());
    dev.run(&db, "create world s with (sandbox = true, live = true); use world s", &[]).unwrap();
    for ok in [
        "alter table u add column note text default 'x'",
        "create index u_note on u (note)",
        "alter table u add constraint u_n unique (n)",
        "alter table u rename column email to mail",
        "alter table u alter column n type bigint",
    ] {
        dev.run(&db, ok, &[]).unwrap_or_else(|e| panic!("{ok}: {}", e.message));
    }
    for bad in [
        "alter table u alter column mail drop masked",
        "alter table u alter column mail drop masked, add column z int",
        "alter table u add column copy text generated always as (mail) stored",
        "alter table u alter column mail type varchar(3)",
        "alter table u alter column n type text using mail",
        "alter table u alter column mail set not null",
        "alter table u add constraint c check (mail <> 'a@x')",
        "alter table u add column q int check (mail <> 'a@x')",
        "alter table u add constraint uq unique (mail)",
        "alter table u rename column mail to shown, add unique (shown)",
        "alter table u rename column mail to shown, alter column shown set not null",
        "create index u_mail on u (mail)",
        "create unique index u_low on u (lower(mail))",
        "create index u_part on u (n) where mail = 'a@x'",
        "create table spy (id int, m text); create function f() returns trigger language plpgsql as \
         $$ begin insert into spy values (new.id, new.mail); return new; end $$; \
         create trigger tr after update on u for each row execute function f()",
    ] {
        assert!(dev.run(&db, bad, &[]).is_err(), "{bad}");
    }
    let seen = |dev: &mut Session, sql: &str| {
        let r = dev.run(&db, sql, &[]).unwrap().pop().unwrap();
        r.rows.iter().flatten().map(|v| v.to_text()).collect::<Vec<_>>().join("|")
    };
    for sql in ["select * from u", "select mail from u", "select to_json(u) from u", "table u"] {
        assert!(!seen(&mut dev, sql).contains("a@x"), "{sql}");
    }
    dev.run(&db, "create table copied as select * from u; create view w as select mail from u", &[]).unwrap();
    assert!(
        !seen(&mut dev, "select * from copied").contains("a@x") && !seen(&mut dev, "select * from w").contains("a@x")
    );
    // a mask set in the parent after: here too, at the next move, whatever this side did to the table
    go(&db, MAIN, "alter table t alter column v set masked with null");
    dev.run(&db, "alter table t add column more int", &[]).unwrap();
    keep(&db);
    assert!(!seen(&mut dev, "select * from t").contains('a'));
}

/// The same history, random, through both ways a live world is brought up (by the parent's changes; merged whole): the
/// worlds, their conflicts and what their indexes find are the same after each step, and hold every constraint.
#[test]
fn both_ways_of_following_give_the_same_world() {
    for seed in 1..=12u64 {
        let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        let mut roll = move |n: u64| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x % n
        };
        let d = dir(&format!("both-{seed}"));
        let dbs = [Db::open(&d).unwrap(), Db::new()];
        dbs[1].live_whole(true);
        let all = |sql: &str, w: &str| {
            let r: Vec<Result<(), String>> =
                dbs.iter().map(|db| run(db, w, sql, &[]).map(|_| ()).map_err(|e| e.code.to_string())).collect();
            assert_eq!(r[0], r[1], "seed {seed}, in {w}: {sql}");
        };
        all(
            "create table p (id int primary key, code text unique);
             create table t (id int primary key, a int, b text unique, p int references p (id), check (a < 1000));
             create index t_a on t (a);
             insert into p select g, 'c' || g from generate_series(1, 6) g;
             insert into t select g, g, 'b' || g, 1 + g % 6 from generate_series(1, 12) g;
             create world w with (live = true); create world s with (live = true, sandbox = true)",
            MAIN,
        );
        all("alter table t add column note text; update t set note = 'n' || id; create index t_note on t (note)", "s");
        for step in 0..70 {
            let w = [MAIN, MAIN, "w", "s"][roll(4) as usize];
            let (id, n) = (1 + roll(16), roll(9));
            let sql = match roll(12) {
                0 | 1 => format!("update t set a = {} where id = {id}", n * 3),
                2 => format!("update t set b = 'x{n}' where id = {id}"),
                3 => format!("insert into t values ({id}, {n}, 'i{n}', {})", 1 + n % 6),
                4 | 5 => format!("delete from t where id = {id}"),
                6 => format!("update t set p = {} where id = {id}", 1 + n),
                7 => format!("update p set code = 'k{n}' where id = {}", 1 + n),
                8 => format!("delete from p where id = {}", 1 + n),
                9 => format!("insert into p values ({}, 'c{n}')", 1 + n),
                10 if w == "s" => format!("update t set note = 'z{n}' where id = {id}"),
                10 => format!("update t set a = a + 1, b = 'y{n}' where id = {id}"),
                _ if step % 23 == 7 && w == MAIN => format!("alter table t add column m{step} int default {n}"),
                _ => format!("update t set a = {n}, b = 'b{id}' where id = {id}"),
            };
            all(&sql, w);
            if roll(3) == 0 {
                continue;
            }
            for db in &dbs {
                db.keep_live();
            }
            for w in ["w", "s"] {
                let see = |db: &Db| {
                    let st = db.live_status(w, true).unwrap();
                    let rows = one(db, w, "select coalesce(json_agg(t order by id)::text, '') from t")
                        + &one(db, w, "select coalesce(json_agg(p order by id)::text, '') from p");
                    let found: String =
                        (0..9).map(|n| one(db, w, &format!("select count(*) from t where a = {n}")) + ",").collect();
                    let diff: Vec<String> = db.diff(w).unwrap().into_iter().map(|c| c.key).collect();
                    format!("{}\n{}\n{rows}\n{found}\n{diff:?}", st["state"], st["conflicts"])
                };
                assert_eq!(see(&dbs[0]), see(&dbs[1]), "seed {seed}, step {step}, {w}, after: {sql}");
                for db in &dbs {
                    assert_eq!(
                        db.world_violations(w).unwrap(),
                        Vec::<String>::new(),
                        "seed {seed}, step {step}: {sql}"
                    );
                }
            }
        }
        // through the log too
        let [disk, _] = dbs;
        let see = |db: &Db, w: &str| {
            (one(db, w, "select coalesce(json_agg(t order by id)::text, '') from t"), conflicts(db, w))
        };
        let was = ["w", "s"].map(|w| see(&disk, w));
        drop(disk);
        let disk = Db::open(&d).unwrap();
        assert_eq!(["w", "s"].map(|w| see(&disk, w)), was, "seed {seed}: after a restart");
        for w in ["w", "s"] {
            assert_eq!(disk.world_violations(w).unwrap(), Vec::<String>::new());
        }
        drop(disk);
        std::fs::remove_dir_all(&d).unwrap();
    }
}

/// What following costs with many live worlds open, on disk, each with a row of its own: one change in the parent, and
/// every world brought up to it. A measurement, run by hand: `LIVE_WORLDS=100000 ... -- --ignored`.
#[test]
#[ignore = "a measurement"]
fn many_live_worlds() {
    let n: usize = std::env::var("LIVE_WORLDS").ok().and_then(|v| v.parse().ok()).unwrap_or(10_000);
    let d = dir("many");
    let db = Db::open(&d).unwrap();
    shop(&db);
    for i in 0..n {
        db.fork_with(MAIN, &format!("w{i}"), serde_json::json!({ "live": true })).unwrap();
        go(&db, &format!("w{i}"), &format!("insert into t values ({}, 'own', {i})", 1000 + i));
    }
    for round in 0..3 {
        go(&db, MAIN, &format!("update t set n = {round} + 50 where id = 2"));
        let began = std::time::Instant::now();
        let done = db.keep_live();
        let took = began.elapsed();
        assert_eq!(done.iter().filter(|(_, r)| *r == Ok(1)).count(), n);
        eprintln!("SCALE {n} live worlds, one change: {took:?}, {:?} each", took / n as u32);
    }
    let began = std::time::Instant::now();
    assert!(db.keep_live().is_empty());
    eprintln!("SCALE {n} live worlds, nothing changed: {:?}", began.elapsed());
    drop(db);
    std::fs::remove_dir_all(&d).unwrap();
}

/// What a parent's one-row change costs a live sandbox once a migration gave a big table a column and an index. A
/// measurement: `LIVE_ROWS=1000000 ... -- --ignored`, and with `LIVE_WHOLE=1` the slow way.
#[test]
#[ignore = "a measurement"]
fn a_big_migrated_table() {
    let n: usize = std::env::var("LIVE_ROWS").ok().and_then(|v| v.parse().ok()).unwrap_or(100_000);
    let d = dir("big");
    let db = Db::open(&d).unwrap();
    db.live_whole(std::env::var("LIVE_WHOLE").is_ok()); // (merged whole each time: what following by changes saves)
    go(
        &db,
        MAIN,
        &format!(
            "create table t (id int primary key, v text, n int); insert into t select g, 'v' || g, g from generate_series(1, {n}) g"
        ),
    );
    go(&db, MAIN, "create world plain with (live = true); create world s with (sandbox = true, live = true)");
    go(&db, "s", "alter table t add column note text; create index t_note on t (note)");
    for (what, more) in [("no backfill", ""), ("every row filled", "update t set note = 'n' || id")] {
        if !more.is_empty() {
            go(&db, "s", more);
        }
        for round in 0..2 {
            go(&db, MAIN, &format!("update t set v = 'r{round}{}' where id = 5", more.len()));
            let began = std::time::Instant::now();
            let done = db.keep_live();
            assert!(done.iter().all(|(_, r)| *r == Ok(1)), "{done:?}");
            eprintln!("BIG {n} rows, {what}: {:?} for a one-row change", began.elapsed());
        }
    }
    drop(db);
    std::fs::remove_dir_all(&d).unwrap();
}
