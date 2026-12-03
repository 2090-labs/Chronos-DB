//! ALTER TABLE ... DROP COLUMN of a primary key column drops the key with it, as in Postgres (Rails' migrations
//! `remove_column :t, :id`): the rows stay, the foreign keys that reference the key keep it (2BP01) unless CASCADE
//! takes them too.

use chronos::sql::{Session, Value};
use chronos::{Db, MAIN};

fn run(db: &Db, s: &mut Session, q: &str) -> Vec<Vec<String>> {
    let out = s.run(db, q, &[]).unwrap_or_else(|e| panic!("{q}: {} {}", e.code, e.message));
    out.last().unwrap().rows.iter().map(|r| r.iter().map(Value::to_text).collect()).collect()
}

#[test]
fn the_key_goes_with_its_column() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    run(
        &db,
        &mut s,
        "CREATE TABLE t (id int4 PRIMARY KEY, name text); INSERT INTO t VALUES (1, 'a'), (2, 'b');
         ALTER TABLE t DROP COLUMN id",
    );
    assert_eq!(run(&db, &mut s, "SELECT name FROM t ORDER BY name"), [["a"], ["b"]]);
    assert_eq!(run(&db, &mut s, "SELECT count(*) FROM pg_constraint WHERE conrelid = 't'::regclass"), [["0"]]);
    // a table without a key takes any rows, the same twice too
    run(&db, &mut s, "INSERT INTO t VALUES ('a')");
    assert_eq!(run(&db, &mut s, "SELECT count(*) FROM t WHERE name = 'a'"), [["2"]]);
    // a column of a key of several
    run(&db, &mut s, "CREATE TABLE p (a int4, b int4, PRIMARY KEY (a, b)); INSERT INTO p VALUES (1, 1), (1, 2)");
    run(&db, &mut s, "ALTER TABLE p DROP COLUMN b; INSERT INTO p VALUES (1)");
    assert_eq!(run(&db, &mut s, "SELECT count(*) FROM p WHERE a = 1"), [["3"]]);
}

#[test]
fn a_referenced_key_needs_cascade() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    run(
        &db,
        &mut s,
        "CREATE TABLE t (id int4 PRIMARY KEY); CREATE TABLE c (tid int4 REFERENCES t); INSERT INTO t VALUES (1);
         INSERT INTO c VALUES (1)",
    );
    let e = s.run(&db, "ALTER TABLE t DROP COLUMN id", &[]).unwrap_err();
    assert_eq!(
        (e.code, e.message.as_str()),
        ("2BP01", "cannot drop column id of table t because other objects depend on it")
    );
    run(&db, &mut s, "ALTER TABLE t DROP COLUMN id CASCADE; INSERT INTO c VALUES (5)");
    assert_eq!(run(&db, &mut s, "SELECT count(*) FROM pg_constraint WHERE contype = 'f'"), [["0"]]);
}

#[test]
fn cascade_takes_the_keys_and_the_uniques_references_together() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    run(
        &db,
        &mut s,
        "CREATE TABLE p (a int4 UNIQUE, b int4, PRIMARY KEY (a, b)); INSERT INTO p VALUES (1, 1);
         CREATE TABLE c (x int4, y int4, FOREIGN KEY (x, y) REFERENCES p, FOREIGN KEY (x) REFERENCES p (a));
         ALTER TABLE p DROP COLUMN a CASCADE",
    );
    assert_eq!(run(&db, &mut s, "SELECT count(*) FROM pg_constraint WHERE conrelid = 'c'::regclass"), [["0"]]);
    run(&db, &mut s, "INSERT INTO c VALUES (5, 5)");
}

#[test]
fn a_foreign_key_of_its_own_on_the_column_goes_with_it() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    run(
        &db,
        &mut s,
        "CREATE TABLE t (id int4 PRIMARY KEY, payload text, FOREIGN KEY (id) REFERENCES t (id));
         INSERT INTO t VALUES (1, 'a'); ALTER TABLE t DROP COLUMN id",
    );
    assert_eq!(run(&db, &mut s, "SELECT payload FROM t"), [["a"]]);
    assert_eq!(run(&db, &mut s, "SELECT count(*) FROM pg_constraint WHERE conrelid = 't'::regclass"), [["0"]]);
}

/// The keys kept for `table`'s index or UNIQUE constraint `name` (its B-tree entries and its unique rows).
fn kept(db: &Db, table: &str, name: &str) -> usize {
    let at = |kind: &str| db.prefix(MAIN, &format!("{kind}/{table}/{name}/")).unwrap().len();
    at("_sonos_idx") + at("_sonos_uniq")
}

/// The UNIQUE constraints and unique indexes a dropped column takes with it (on it, reading it in an expression,
/// INCLUDE-ing it, or through CASCADE) leave none of their rows behind, and the others keep theirs (TODOS: "DROP
/// COLUMN doesn't delete the stored unique-key rows of the UNIQUE constraints it drops"). Stale rows would be found
/// by a constraint made again under the same name: the same values again would fail 23505.
#[test]
fn the_uniques_a_column_takes_leave_no_rows() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    run(
        &db,
        &mut s,
        "CREATE TABLE u (id int4, a int4 CONSTRAINT u_a_key UNIQUE, b int4, c int4,
                         CONSTRAINT u_ab UNIQUE (a, b), CONSTRAINT u_ci UNIQUE (c) INCLUDE (a));
         CREATE UNIQUE INDEX u_b ON u (b);
         CREATE UNIQUE INDEX u_sum ON u ((a + b));
         INSERT INTO u VALUES (1, 1, 1, 1), (2, 2, 3, 2)",
    );
    for n in ["u_a_key", "u_ab", "u_ci", "u_b", "u_sum"] {
        assert_ne!(kept(&db, "u", n), 0, "{n}");
    }
    run(&db, &mut s, "ALTER TABLE u DROP COLUMN a");
    for n in ["u_a_key", "u_ab", "u_ci", "u_sum"] {
        assert_eq!(kept(&db, "u", n), 0, "{n}");
    }
    assert_ne!(kept(&db, "u", "u_b"), 0);
    // made again under its name, the same values go in again
    run(
        &db,
        &mut s,
        "ALTER TABLE u ADD COLUMN a int4 CONSTRAINT u_a_key UNIQUE; UPDATE u SET a = id;
         INSERT INTO u (id, a) VALUES (3, 3)",
    );
    assert_eq!(run(&db, &mut s, "SELECT a FROM u ORDER BY a"), [["1"], ["2"], ["3"]]);
    // a referenced one, with CASCADE
    run(
        &db,
        &mut s,
        "CREATE TABLE p (id int4, k int4 CONSTRAINT p_k_key UNIQUE); CREATE TABLE r (k int4 REFERENCES p (k));
         INSERT INTO p VALUES (1, 1), (2, 2); INSERT INTO r VALUES (1);
         ALTER TABLE p DROP COLUMN k CASCADE;
         ALTER TABLE p ADD COLUMN k int4 CONSTRAINT p_k_key UNIQUE; UPDATE p SET k = id",
    );
    assert_eq!(kept(&db, "p", "p_k_key"), 2);
    assert_eq!(run(&db, &mut s, "SELECT k FROM p ORDER BY k"), [["1"], ["2"]]);
}
