//! CHECK constraints: every write and every merge keeps them, as Postgres does.

use chronos::sql::{Output, Value, run};
use chronos::{Db, MAIN, Resolve};

fn on(db: &Db, branch: &str, q: &str) -> Output {
    run(db, branch, q, &[]).unwrap_or_else(|e| panic!("{q}: {e}")).pop().unwrap()
}

fn sql(db: &Db, q: &str) -> Output {
    on(db, MAIN, q)
}

fn fails(db: &Db, q: &str) -> (&'static str, String) {
    let e = run(db, MAIN, q, &[]).expect_err(q);
    (e.code, e.message)
}

fn count(db: &Db, q: &str) -> i64 {
    match sql(db, q).rows[0][0] {
        Value::Int(n) => n,
        ref v => panic!("{q}: {v:?}"),
    }
}

fn items() -> Db {
    let db = Db::new();
    sql(
        &db,
        "create table items (
            id int primary key,
            name text check (length(name) > 0),
            price int constraint price_positive check (price >= 0),
            status text default 'new',
            lo int, hi int,
            check (lo <= hi),
            check (status in ('new', 'it''s done'))
        )",
    );
    db
}

#[test]
fn rows_must_pass_their_checks() {
    let db = items();
    sql(&db, "insert into items (id, name, price, lo, hi) values (1, 'a', 5, 1, 2)");
    let (code, msg) = fails(&db, "insert into items (id, name, price) values (2, '', 5)");
    assert_eq!(code, "23514");
    assert!(msg.contains("items_name_check"), "{msg}"); // Postgres's default name
    assert!(fails(&db, "insert into items (id, name, price) values (2, 'b', -1)").1.contains("price_positive"));
    assert!(fails(&db, "insert into items (id, lo, hi) values (2, 5, 1)").1.contains("items_check"));
    assert!(fails(&db, "insert into items (id, status) values (2, 'lost')").1.contains("items_status_check")); // a table check that reads one column is named for it, as Postgres names it
    // null makes a check neither true nor false, so it passes
    sql(&db, "insert into items (id, name, price, lo, hi, status) values (3, null, null, null, 1, 'it''s done')");
    assert_eq!(fails(&db, "update items set price = -5 where id = 1").0, "23514");
    assert_eq!(fails(&db, "update items set lo = 9").0, "23514", "one row failing stops the whole statement");
    assert_eq!(count(&db, "select count(*) from items where lo = 9"), 0);
    // JSON writes keep them too
    assert!(db.put(MAIN, "items/7", r#"{"name": "", "price": 1}"#).is_err());
    db.put(MAIN, "items/7", r#"{"name": "x", "price": 1}"#).unwrap();
    // a check with a subquery isn't allowed, as in Postgres
    assert_eq!(fails(&db, "create table bad (id int primary key, n int check (n > (select 1)))").0, "0A000");
    assert_eq!(fails(&db, "create table bad (id int primary key, n int check (nope > 1))").0, "42703");
}

#[test]
fn alter_table_and_checks() {
    let db = items();
    sql(&db, "insert into items (id, name, price, lo, hi) values (1, 'a', 5, 1, 2), (2, 'b', 50, 1, 2)");
    // adding a check tests the rows already there
    assert_eq!(fails(&db, "alter table items add constraint cheap check (price < 10)").0, "23514");
    sql(&db, "delete from items where id = 2");
    sql(&db, "alter table items add constraint cheap check (price < 10)");
    assert_eq!(fails(&db, "insert into items (id, price) values (3, 11)").0, "23514");
    assert_eq!(fails(&db, "alter table items add constraint cheap check (price < 20)").0, "42710");
    sql(&db, "alter table items drop constraint cheap");
    sql(&db, "insert into items (id, price) values (3, 11)");
    // a renamed column is renamed inside its checks
    sql(&db, "alter table items rename column price to cost");
    assert_eq!(fails(&db, "update items set cost = -1 where id = 3").0, "23514");
    // a dropped column takes its checks with it
    sql(&db, "alter table items drop column lo");
    sql(&db, "insert into items (id, hi) values (4, -100)");
    assert_eq!(fails(&db, "alter table items drop constraint items_check").0, "42704", "it went with lo");
}

#[test]
fn merges_keep_checks() {
    let db = items();
    sql(&db, "insert into items (id, price) values (1, 5)");
    // the branch adds a check; meanwhile main adds a row that breaks it
    db.fork(MAIN, "x").unwrap();
    on(&db, "x", "alter table items add constraint small check (price < 100)");
    sql(&db, "insert into items (id, price) values (2, 500)");
    let e = db.merge("x", Resolve::Fail).expect_err("the merged table would break its check");
    assert!(e.to_string().contains("small"), "{e}");
    assert_eq!(count(&db, "select count(*) from items"), 2, "nothing was merged");
    db.discard("x").unwrap();
    // an ordinary merge of rows that pass
    db.fork(MAIN, "y").unwrap();
    on(&db, "y", "insert into items (id, price) values (3, 7)");
    db.merge("y", Resolve::Fail).unwrap();
    assert_eq!(count(&db, "select count(*) from items"), 3);
}

#[test]
fn checks_survive_a_reopen() {
    let dir = std::env::temp_dir().join(format!("chronos-check-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = Db::open(&dir).unwrap();
        sql(&db, "create table t (id int primary key, n int check (n between 1 and 10), s text check (s <> 'a\"b'))");
    }
    let db = Db::open(&dir).unwrap();
    assert_eq!(fails(&db, "insert into t values (1, 11, 'x')").0, "23514");
    assert_eq!(fails(&db, "insert into t values (1, 5, 'a\"b')").0, "23514");
    sql(&db, "insert into t values (1, 5, 'x')");
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

/// H2: a world adds a UNIQUE constraint while main inserts a row duplicating a value: the merge brings the constraint
/// to rows it never checked, so the whole table is checked and the merge refused. Without a duplicate it merges, and
/// main's own rows are in the constraint's index from then on.
#[test]
fn world_adds_unique_main_duplicates_refused() {
    let db = Db::new();
    sql(&db, "create table u (id int primary key, email text)");
    sql(&db, "insert into u values (1, 'a@x')");
    db.fork(MAIN, "w").unwrap();
    on(&db, "w", "alter table u add constraint u_email unique (email)");
    sql(&db, "insert into u values (2, 'a@x')");
    let (code, msg) = fails(&db, "merge world w");
    assert_eq!(code, "23505", "{msg}");
    assert_eq!(count(&db, "select count(*) from u"), 2, "nothing merged");
    // no duplicate: merged, and main's row added meanwhile holds its value under the constraint
    sql(&db, "delete from u where id = 2");
    sql(&db, "insert into u values (3, 'b@x')");
    sql(&db, "merge world w");
    let (code, msg) = fails(&db, "insert into u values (4, 'b@x')");
    assert_eq!(code, "23505", "{msg}");
}

/// H2b: a world adds a FOREIGN KEY while main inserts a row that references nothing: refused. Without one it merges,
/// and main's referencing rows hold their parents from then on.
#[test]
fn world_adds_fk_main_orphan_refused() {
    let db = Db::new();
    sql(&db, "create table p (id int primary key)");
    sql(&db, "create table c (id int primary key, pid int)");
    sql(&db, "insert into p values (1), (2)");
    sql(&db, "insert into c values (1, 1)");
    db.fork(MAIN, "w").unwrap();
    on(&db, "w", "alter table c add constraint c_p foreign key (pid) references p (id)");
    sql(&db, "insert into c values (2, 99)");
    let (code, msg) = fails(&db, "merge world w");
    assert_eq!(code, "23503", "{msg}");
    sql(&db, "delete from c where id = 2");
    sql(&db, "insert into c values (3, 2)");
    sql(&db, "merge world w");
    let (code, msg) = fails(&db, "delete from p where id = 2");
    assert_eq!(code, "23503", "{msg}");
}

/// H3: a world sets NOT NULL while main inserts a null: refused.
#[test]
fn world_sets_not_null_main_null_refused() {
    let db = Db::new();
    sql(&db, "create table n (id int primary key, v text)");
    sql(&db, "insert into n values (1, 'a')");
    db.fork(MAIN, "w").unwrap();
    on(&db, "w", "alter table n alter column v set not null");
    sql(&db, "insert into n values (2, null)");
    let (code, msg) = fails(&db, "merge world w");
    assert_eq!(code, "23502", "{msg}");
    sql(&db, "update n set v = 'b' where id = 2");
    sql(&db, "merge world w");
    assert_eq!(fails(&db, "insert into n values (3, null)").0, "23502");
}

/// A world adds a function and a CHECK that calls it while main inserts a row breaking it: the merge checks main's
/// rows calling the function as the world merged has it (main hasn't got it yet), so the merge is refused for the
/// row, not for a function it can't find. Without the row it merges.
#[test]
fn world_adds_check_calling_its_own_function() {
    let db = Db::new();
    sql(&db, "create table f (id int primary key, v int)");
    sql(&db, "insert into f values (1, 5)");
    db.fork(MAIN, "w").unwrap();
    on(
        &db,
        "w",
        "create function positive(n int) returns bool language sql immutable as $$ select n > 0 $$;
         alter table f add constraint f_positive check (positive(v))",
    );
    sql(&db, "insert into f values (2, -1)");
    let (code, msg) = fails(&db, "merge world w");
    assert_eq!(code, "23514", "{msg}");
    sql(&db, "update f set v = 1 where id = 2");
    sql(&db, "merge world w");
    assert_eq!(fails(&db, "insert into f values (3, -2)").0, "23514");
}

/// Main replaces a function a CHECK calls after a world forks (`positive` now asks for more than 10), and the world,
/// which didn't touch the function, inserts a row its old body takes: the merge checks the row with the function as
/// the merged state has it (main's), and refuses it. And a function and CHECK only main made are found by the merge
/// of a world that hasn't got them. (Codex P1 on #513)
#[test]
fn merge_checks_call_the_merged_states_functions() {
    let db = Db::new();
    sql(
        &db,
        "create function positive(n int) returns bool language sql immutable as $$ select n > 0 $$;
         create table g (id int primary key, v int, constraint g_positive check (positive(v)))",
    );
    db.fork(MAIN, "w").unwrap();
    sql(&db, "create or replace function positive(n int) returns bool language sql immutable as $$ select n > 10 $$");
    on(&db, "w", "insert into g values (1, 5)");
    let (code, msg) = fails(&db, "merge world w");
    assert_eq!(code, "23514", "{msg}");
    on(&db, "w", "update g set v = 50 where id = 1");
    sql(&db, "merge world w");
    // a function and a CHECK main made after the fork
    db.fork(MAIN, "x").unwrap();
    sql(
        &db,
        "create function small(n int) returns bool language sql immutable as $$ select n < 100 $$;
         alter table g add constraint g_small check (small(v))",
    );
    on(&db, "x", "insert into g values (2, 500)");
    let (code, msg) = fails(&db, "merge world x");
    assert_eq!(code, "23514", "{msg}");
    on(&db, "x", "update g set v = 20 where id = 2");
    sql(&db, "merge world x");
    assert_eq!(count(&db, "select sum(v) from g"), 70);
}

/// Both sides change functions: main replaces the one a CHECK calls (`positive` now asks for more than 10) and the
/// world another (`other`). The merged state has main's `positive` and the world's `other`, neither side's set whole,
/// and the CHECK calls the merged state's: the world's row its old body takes is refused (TODOS: "A merge's CHECKs
/// when both sides changed functions").
#[test]
fn merge_checks_call_the_merged_states_functions_when_both_sides_changed_them() {
    let db = Db::new();
    sql(
        &db,
        "create function positive(n int) returns bool language sql immutable as $$ select n > 0 $$;
         create function other(n int) returns int language sql immutable as $$ select n $$;
         create table g (id int primary key, v int, constraint g_positive check (positive(v)))",
    );
    db.fork(MAIN, "w").unwrap();
    sql(&db, "create or replace function positive(n int) returns bool language sql immutable as $$ select n > 10 $$");
    on(&db, "w", "create or replace function other(n int) returns int language sql immutable as $$ select n + 1 $$");
    on(&db, "w", "insert into g values (1, 5)");
    let (code, msg) = fails(&db, "merge world w");
    assert_eq!(code, "23514", "{msg}");
    on(&db, "w", "update g set v = 50 where id = 1");
    sql(&db, "merge world w");
    assert_eq!(count(&db, "select other(1)"), 2);
}
