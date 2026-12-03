//! SERIALIZABLE (docs/designs/qm-fit.md, section 6): REPEATABLE READ's one snapshot, and at COMMIT what the
//! transaction read is checked: if a transaction that committed since it began changed any of it, COMMIT is 40001
//! and nothing lands. A transaction that wrote nothing commits as it is. Hermitage's anomaly scripts at SERIALIZABLE,
//! beside Postgres's, are in tests/hermitage.rs.

use chronos::sql::{Output, Session, Value};
use chronos::{Db, MAIN};

fn rows(o: &Output) -> Vec<String> {
    o.rows
        .iter()
        .map(|r| {
            r.iter().map(|v| if *v == Value::Null { "null".into() } else { v.to_text() }).collect::<Vec<_>>().join("|")
        })
        .collect()
}

fn q(db: &Db, s: &mut Session, sql: &str) -> Vec<String> {
    rows(&s.run(db, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap())
}

fn fails(db: &Db, s: &mut Session, sql: &str) -> (&'static str, String) {
    let e = s.run(db, sql, &[]).expect_err(sql);
    (e.code, e.message)
}

fn db(setup: &str) -> Db {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    s.run(&db, setup, &[]).unwrap();
    db
}

const DOCTORS: &str = "create table doctors (name text primary key, on_call bool not null);
    insert into doctors values ('alice', true), ('bob', true)";

/// Each of two doctors checks someone else is on call, then goes off: at REPEATABLE READ both commit and no one is
/// left (write skew); at SERIALIZABLE the second COMMIT is 40001, and its retry sees it may not go.
#[test]
fn write_skew_is_refused_and_the_retry_sees_why() {
    let db = db(DOCTORS);
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    for s in [&mut a, &mut b] {
        q(&db, s, "begin isolation level serializable");
        assert_eq!(q(&db, s, "select count(*) from doctors where on_call"), ["2"]);
    }
    q(&db, &mut a, "update doctors set on_call = false where name = 'alice'");
    q(&db, &mut b, "update doctors set on_call = false where name = 'bob'");
    q(&db, &mut a, "commit");
    let (code, message) = fails(&db, &mut b, "commit");
    assert_eq!(code, "40001", "{message}");
    assert!(
        message.contains("could not serialize access due to read/write dependencies among transactions"),
        "{message}"
    );
    assert_eq!(b.status(), b'I', "it was rolled back");
    assert_eq!(q(&db, &mut b, "select name from doctors where on_call"), ["bob"]);
    // the retry: Alice is off now, so Bob stays
    q(&db, &mut b, "begin isolation level serializable");
    assert_eq!(q(&db, &mut b, "select count(*) from doctors where on_call"), ["1"]);
    q(&db, &mut b, "commit");
    assert_eq!(q(&db, &mut b, "select name from doctors where on_call"), ["bob"]);
}

/// A SERIALIZABLE transaction big enough for the big-transaction merge (it adds many rows) is still checked against
/// what it began on: its write skew is refused as a small one's is.
#[test]
fn a_big_serializable_transactions_write_skew_is_refused_too() {
    let db = db(&format!("{DOCTORS}; create table log (id int primary key, note text)"));
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    for s in [&mut a, &mut b] {
        q(&db, s, "begin isolation level serializable");
        assert_eq!(q(&db, s, "select count(*) from doctors where on_call"), ["2"]);
    }
    q(&db, &mut a, "update doctors set on_call = false where name = 'alice'");
    q(&db, &mut b, "update doctors set on_call = false where name = 'bob'");
    q(&db, &mut b, "insert into log select g, 'off' from generate_series(1, 12000) g");
    q(&db, &mut a, "commit");
    let (code, message) = fails(&db, &mut b, "commit");
    assert_eq!(code, "40001", "{message}");
    assert_eq!(q(&db, &mut b, "select name from doctors where on_call"), ["bob"]);
    assert_eq!(q(&db, &mut b, "select count(*) from log"), ["0"], "nothing of it landed");
}

/// The same at REPEATABLE READ: both commit, as in Postgres.
#[test]
fn write_skew_still_commits_at_repeatable_read() {
    let db = db(DOCTORS);
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    for s in [&mut a, &mut b] {
        q(&db, s, "begin isolation level repeatable read");
        assert_eq!(q(&db, s, "select count(*) from doctors where on_call"), ["2"]);
    }
    q(&db, &mut a, "update doctors set on_call = false where name = 'alice'");
    q(&db, &mut b, "update doctors set on_call = false where name = 'bob'");
    q(&db, &mut a, "commit");
    q(&db, &mut b, "commit");
    assert_eq!(q(&db, &mut a, "select count(*) from doctors where on_call"), ["0"]);
}

/// A predicate read (`count(*) where ...`) is invalidated by a row another transaction inserts that it would have
/// counted; one it wouldn't have counted changes nothing.
#[test]
fn a_predicate_read_is_invalidated_by_an_insert_it_would_have_seen() {
    let db = db("create table jobs (id int primary key, queue text not null, n int not null);
                 create table runs (id int primary key, jobs bigint)");
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    q(&db, &mut a, "begin isolation level serializable");
    assert_eq!(q(&db, &mut a, "select count(*) from jobs where queue = 'turn'"), ["0"]);
    q(&db, &mut a, "insert into runs values (1, 0)");
    q(&db, &mut b, "insert into jobs values (1, 'turn', 1)");
    assert_eq!(fails(&db, &mut a, "commit").0, "40001");
    assert_eq!(q(&db, &mut a, "select count(*) from runs"), ["0"]);
}

/// Two transactions that read and write rows apart both commit: only what one read is checked.
#[test]
fn transactions_on_different_rows_both_commit() {
    let db = db("create table accounts (id int primary key, balance int not null);
                 insert into accounts select g, 100 from generate_series(1, 4) g");
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    q(&db, &mut a, "begin isolation level serializable");
    q(&db, &mut b, "begin isolation level serializable");
    assert_eq!(q(&db, &mut a, "select balance from accounts where id = 1"), ["100"]);
    assert_eq!(q(&db, &mut b, "select balance from accounts where id = 2"), ["100"]);
    q(&db, &mut a, "update accounts set balance = balance - 10 where id = 1");
    q(&db, &mut b, "update accounts set balance = balance - 20 where id = 2");
    q(&db, &mut a, "commit");
    q(&db, &mut b, "commit");
    assert_eq!(q(&db, &mut a, "select id, balance from accounts order by id"), ["1|90", "2|80", "3|100", "4|100"]);
}

/// The read-only anomaly (Fekete, O'Neil and O'Neil): a report that sees a deposit but not the withdrawal decided
/// before it would show a state no serial order gives. The withdrawal read the savings balance the deposit changed,
/// so it is the one refused; the report, which wrote nothing, commits as it read.
#[test]
fn the_read_only_anomaly_refuses_the_writer_not_the_report() {
    let db = db("create table bank (acct text primary key, balance int not null);
                 insert into bank values ('checking', 0), ('savings', 0)");
    let (mut withdraw, mut deposit, mut report) = (Session::new(MAIN), Session::new(MAIN), Session::new(MAIN));
    q(&db, &mut withdraw, "begin isolation level serializable");
    assert_eq!(q(&db, &mut withdraw, "select sum(balance) from bank"), ["0"]);
    q(&db, &mut deposit, "begin isolation level serializable");
    assert_eq!(q(&db, &mut deposit, "select balance from bank where acct = 'savings'"), ["0"]);
    q(&db, &mut deposit, "update bank set balance = balance + 20 where acct = 'savings'");
    q(&db, &mut deposit, "commit");
    q(&db, &mut report, "begin isolation level serializable read only");
    assert_eq!(q(&db, &mut report, "select acct, balance from bank order by acct"), ["checking|0", "savings|20"]);
    q(&db, &mut report, "commit");
    // overdrawn as it read: an 11 charge with the 10 fee
    q(&db, &mut withdraw, "update bank set balance = balance - 11 where acct = 'checking'");
    assert_eq!(fails(&db, &mut withdraw, "commit").0, "40001");
    assert_eq!(q(&db, &mut report, "select acct, balance from bank order by acct"), ["checking|0", "savings|20"]);
}

/// A SERIALIZABLE transaction beside a READ COMMITTED one that changed nothing it read: both land.
#[test]
fn a_read_committed_write_elsewhere_lets_it_commit() {
    let db = db("create table t (id int primary key, v int not null); insert into t values (1, 1), (2, 2)");
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    q(&db, &mut a, "begin isolation level serializable");
    assert_eq!(q(&db, &mut a, "select v from t where id = 1"), ["1"]);
    q(&db, &mut b, "update t set v = 20 where id = 2");
    q(&db, &mut a, "update t set v = 10 where id = 1");
    q(&db, &mut a, "commit");
    assert_eq!(q(&db, &mut a, "select id, v from t order by id"), ["1|10", "2|20"]);
}

/// Every way of asking for it is taken, and SHOW says so; a savepoint inside keeps the reads checked.
#[test]
fn serializable_is_asked_for_every_way_postgres_takes() {
    let db = db("create table t (id int primary key, v int not null); insert into t values (1, 1)");
    let mut s = Session::new(MAIN);
    for begin in [
        "begin isolation level serializable",
        "begin transaction isolation level serializable, read only",
        "start transaction isolation level serializable",
        "begin; set transaction isolation level serializable",
        "begin isolation level serializable read only deferrable",
    ] {
        s.run(&db, begin, &[]).unwrap_or_else(|e| panic!("{begin}: {e}"));
        assert_eq!(q(&db, &mut s, "show transaction_isolation"), ["serializable"], "{begin}");
        assert_eq!(q(&db, &mut s, "select current_setting('transaction_isolation')"), ["serializable"], "{begin}");
        q(&db, &mut s, "commit");
    }
    for set in [
        "set default_transaction_isolation = 'serializable'",
        "set default_transaction_isolation to serializable",
        "set session characteristics as transaction isolation level serializable",
    ] {
        q(&db, &mut s, "set default_transaction_isolation = default");
        s.run(&db, set, &[]).unwrap_or_else(|e| panic!("{set}: {e}"));
        q(&db, &mut s, "begin");
        assert_eq!(q(&db, &mut s, "show transaction_isolation"), ["serializable"], "{set}");
        q(&db, &mut s, "commit");
    }
    q(&db, &mut s, "set default_transaction_isolation = default");
    // a read under a savepoint is checked as well
    let mut other = Session::new(MAIN);
    q(&db, &mut s, "begin isolation level serializable");
    q(&db, &mut s, "savepoint p");
    assert_eq!(q(&db, &mut s, "select v from t where id = 1"), ["1"]);
    q(&db, &mut s, "release p");
    q(&db, &mut other, "update t set v = 5 where id = 1");
    q(&db, &mut s, "insert into t values (2, 2)");
    assert_eq!(fails(&db, &mut s, "commit").0, "40001");
    assert_eq!(q(&db, &mut s, "select id, v from t order by id"), ["1|5"]);
}

/// An index whose expression and WHERE call the app's own IMMUTABLE function gets the entries of rows a transaction
/// added at its COMMIT (the merge rebuilds them outside any statement): indexed lookups find them, and its unique
/// index still refuses a copy.
#[test]
fn a_transactions_rows_get_their_entries_in_an_index_on_a_users_function() {
    let db = db("create function handle(s jsonb) returns text language sql immutable as $$ select s ->> 'handle' $$;
         create table tenants (id int primary key, s jsonb not null);
         create unique index tenants_handle on tenants (handle(s));
         create index tenants_named on tenants (id) where handle(s) is not null");
    let mut a = Session::new(MAIN);
    q(&db, &mut a, "begin");
    q(&db, &mut a, r#"insert into tenants values (1, '{"handle": "acme"}'), (2, '{}')"#);
    q(&db, &mut a, "commit");
    assert_eq!(q(&db, &mut a, "select id from tenants where handle(s) = 'acme'"), ["1"]);
    assert_eq!(q(&db, &mut a, "select id from tenants where handle(s) is not null"), ["1"]);
    let (code, message) = fails(&db, &mut a, r#"insert into tenants values (3, '{"handle": "acme"}')"#);
    assert_eq!(code, "23505", "{message}");
    for level in ["read committed", "serializable"] {
        q(&db, &mut a, &format!("begin isolation level {level}"));
        q(&db, &mut a, r#"insert into tenants values (4, '{"handle": "beta"}')"#);
        q(&db, &mut a, "commit");
        assert_eq!(q(&db, &mut a, "select id from tenants where handle(s) = 'beta'"), ["4"], "{level}");
        q(&db, &mut a, "delete from tenants where id = 4");
    }
}

/// A row changed and changed back while a transaction runs reads the same at its start and at its commit, yet the
/// transactions that did it saw what it didn't: A reads x = 0; B reads z = 0, sets x = 1 and commits; C reads x = 1,
/// sets x = 0 and commits; A sets z = 1. A before B, B before C, C before A: no order explains it, so A's COMMIT is
/// 40001 (Codex's finding on #483).
#[test]
fn a_row_changed_and_changed_back_meanwhile_is_refused_too() {
    let db = db("create table v (k text primary key, n int not null); insert into v values ('x', 0), ('z', 0)");
    let (mut a, mut b, mut c) = (Session::new(MAIN), Session::new(MAIN), Session::new(MAIN));
    q(&db, &mut a, "begin isolation level serializable");
    assert_eq!(q(&db, &mut a, "select n from v where k = 'x'"), ["0"]);
    q(&db, &mut b, "begin isolation level serializable");
    assert_eq!(q(&db, &mut b, "select n from v where k = 'z'"), ["0"]);
    q(&db, &mut b, "update v set n = 1 where k = 'x'");
    q(&db, &mut b, "commit");
    q(&db, &mut c, "begin isolation level serializable");
    assert_eq!(q(&db, &mut c, "select n from v where k = 'x'"), ["1"]);
    q(&db, &mut c, "update v set n = 0 where k = 'x'");
    q(&db, &mut c, "commit");
    q(&db, &mut a, "update v set n = 1 where k = 'z'");
    let (code, message) = fails(&db, &mut a, "commit");
    assert_eq!(code, "40001", "{message}");
    assert_eq!(q(&db, &mut a, "select k, n from v order by k"), ["x|0", "z|0"], "nothing of A's landed");
    // with none of the others open any more, nothing is kept for later transactions to be checked against
    q(&db, &mut a, "begin isolation level serializable");
    assert_eq!(q(&db, &mut a, "select n from v where k = 'x'"), ["0"]);
    q(&db, &mut a, "update v set n = 1 where k = 'z'");
    q(&db, &mut a, "commit");
}

/// Two SERIALIZABLE transactions that read and write rows apart both commit, with the other open meanwhile.
#[test]
fn serializable_transactions_on_rows_apart_both_commit() {
    let db = db("create table v (k text primary key, n int not null); insert into v values ('x', 0), ('z', 0)");
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    q(&db, &mut a, "begin isolation level serializable");
    q(&db, &mut b, "begin isolation level serializable");
    assert_eq!(q(&db, &mut a, "select n from v where k = 'x'"), ["0"]);
    assert_eq!(q(&db, &mut b, "select n from v where k = 'z'"), ["0"]);
    q(&db, &mut a, "update v set n = 1 where k = 'x'");
    q(&db, &mut b, "update v set n = 1 where k = 'z'");
    q(&db, &mut a, "commit");
    q(&db, &mut b, "commit");
    assert_eq!(q(&db, &mut a, "select k, n from v order by k"), ["x|1", "z|1"]);
}

/// A transaction's rows are checked at its COMMIT (another commit landed meanwhile, so the merge checks them) by a
/// CHECK that calls the app's function, found in the world merged as the index rebuild finds it.
#[test]
fn a_transactions_rows_keep_a_check_on_a_users_function_at_commit() {
    let db = db("create function positive(n int) returns bool language sql immutable as $$ select n > 0 $$;
         create table t (id int primary key, n int check (positive(n)));
         create table other (id int primary key)");
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    q(&db, &mut a, "begin");
    q(&db, &mut a, "insert into t values (1, 5)");
    q(&db, &mut b, "insert into other values (1)");
    q(&db, &mut a, "commit");
    assert_eq!(q(&db, &mut a, "select n from t"), ["5"]);
    assert_eq!(fails(&db, &mut a, "insert into t values (2, -1)").0, "23514");
}
