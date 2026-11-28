//! Small differences from Postgres users ran into (CHRONOS-290): arrays compare element by element, as Postgres's
//! array_cmp does, not as their text; a world statement refused inside a transaction says how to get autocommit; a
//! temporary table made or changed after a savepoint is taken back by ROLLBACK TO it.

use chronos::sql::{Session, run};
use chronos::{Db, MAIN};

fn one(db: &Db, sql: &str) -> String {
    run(db, MAIN, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap().rows[0][0].to_text()
}

#[test]
fn arrays_compare_element_by_element() {
    let db = Db::new();
    // as text, '{10}' < '{9}'; as arrays, 10 > 9
    assert_eq!(one(&db, "select array[10] < array[9]"), "false");
    assert_eq!(one(&db, "select array[1, 2] < array[1, 10]"), "true");
    assert_eq!(one(&db, "select array[1, 2] < array[1, 2, 0]"), "true", "the shorter first");
    run(&db, MAIN, "create table a (v int[]); insert into a values ('{10}'), ('{9}'), ('{9,1}')", &[]).unwrap();
    let rows = run(&db, MAIN, "select v from a order by v", &[]).unwrap().pop().unwrap().rows;
    let order: Vec<String> = rows.iter().map(|r| r[0].to_text()).collect();
    assert_eq!(order, ["{9}", "{9,1}", "{10}"]);
}

#[test]
fn a_world_statement_in_a_transaction_says_how_to_get_autocommit() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    s.run(&db, "begin", &[]).unwrap();
    let e = s.run(&db, "create world w", &[]).unwrap_err();
    assert_eq!(e.code, "25001");
    let hint = e.info.and_then(|i| i.hint).unwrap_or_default();
    assert!(hint.contains("autocommit") && hint.contains("psycopg") && hint.contains("JDBC"), "{hint}");
    s.run(&db, "rollback", &[]).unwrap();
}

#[test]
fn rollback_to_takes_back_temporary_tables() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    // made after the savepoint: gone
    s.run(&db, "begin; savepoint a; create temp table t1 (id int); insert into t1 values (1); rollback to a", &[])
        .unwrap();
    assert!(s.run(&db, "select * from t1", &[]).is_err(), "t1 was made after the savepoint");
    s.run(&db, "commit", &[]).unwrap();
    // made before it: its rows written since go, the table stays
    s.run(&db, "create temp table t2 (id int); insert into t2 values (1)", &[]).unwrap();
    s.run(&db, "begin; savepoint b; insert into t2 values (2); rollback to b; commit", &[]).unwrap();
    let n = s.run(&db, "select count(*) from t2", &[]).unwrap().pop().unwrap().rows[0][0].to_text();
    assert_eq!(n, "1");
}
