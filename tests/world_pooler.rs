//! Behind a connection pooler in transaction mode (PgBouncer, Supavisor, RDS Proxy) one server connection carries
//! many clients' transactions, so what a session sets for itself reaches whoever gets the connection next. A
//! transaction names its world with `SET LOCAL chronos.world = 'w'` (best as its first statement): it runs in w, and
//! the connection is back in its own world at COMMIT or ROLLBACK. DISCARD ALL (a session-mode pooler's reset) puts a
//! SWITCH WORLD back too.

use chronos::sql::Session;
use chronos::{Db, MAIN};

fn setup(db: &Db) -> Session {
    let mut s = Session::new(MAIN);
    s.run(db, "create table t (id int primary key); insert into t values (1); create world w", &[]).unwrap();
    s
}

fn count(db: &Db, world: &str) -> String {
    let mut s = Session::new(world);
    s.run(db, "select count(*) from t", &[]).unwrap().pop().unwrap().rows[0][0].to_text()
}

#[test]
fn set_local_world_lasts_the_transaction() {
    let db = Db::new();
    let mut s = setup(&db);
    s.run(&db, "begin; set local chronos.world = 'w'; insert into t values (2)", &[]).unwrap();
    assert_eq!(s.branch, "w", "the transaction's statements run in w");
    s.run(&db, "commit", &[]).unwrap();
    assert_eq!(s.branch, MAIN, "back in its own world at COMMIT");
    assert_eq!((count(&db, MAIN), count(&db, "w")), ("1".into(), "2".into()), "the commit went to w, not main");

    s.run(&db, "begin; set local chronos.world = 'w'; insert into t values (3)", &[]).unwrap();
    s.run(&db, "rollback", &[]).unwrap();
    assert_eq!(s.branch, MAIN, "and at ROLLBACK");
    assert_eq!(count(&db, "w"), "2");

    // a failed transaction, ended by COMMIT (which rolls back)
    s.run(&db, "begin; set local chronos.world = 'w'", &[]).unwrap();
    assert!(s.run(&db, "insert into t values (1), (1)", &[]).is_err());
    s.run(&db, "commit", &[]).unwrap();
    assert_eq!(s.branch, MAIN);
}

#[test]
fn set_local_world_after_a_query_moves_the_transaction() {
    let db = Db::new();
    let mut s = setup(&db);
    // after a query too: the transaction goes on in w, and COMMIT lands what it did in each world
    s.run(&db, "begin; insert into t values (5); set local chronos.world = 'w'; insert into t values (6)", &[])
        .unwrap();
    assert_eq!(s.branch, "w");
    s.run(&db, "commit", &[]).unwrap();
    assert_eq!(s.branch, MAIN);
    assert_eq!((count(&db, MAIN), count(&db, "w")), ("2".into(), "2".into()));
    s.run(&db, "begin; insert into t values (7); set local chronos.world = 'w'; insert into t values (8)", &[])
        .unwrap();
    s.run(&db, "rollback", &[]).unwrap();
    assert_eq!(s.branch, MAIN);
    assert_eq!((count(&db, MAIN), count(&db, "w")), ("2".into(), "2".into()));

    // outside a transaction it warns and changes nothing, as any SET LOCAL
    s.run(&db, "set local chronos.world = 'w'", &[]).unwrap();
    assert_eq!(s.branch, MAIN);

    // a world there isn't
    s.run(&db, "begin", &[]).unwrap();
    assert!(s.run(&db, "set local chronos.world = 'nowhere'", &[]).is_err());
    s.run(&db, "rollback", &[]).unwrap();
    assert_eq!(s.branch, MAIN);
}

#[test]
fn set_world_for_the_session_is_switch_world() {
    let db = Db::new();
    let mut s = setup(&db);
    s.run(&db, "set chronos.world = 'w'", &[]).unwrap();
    assert_eq!(s.branch, "w");
    s.run(&db, "reset chronos.world", &[]).unwrap();
    assert_eq!(s.branch, MAIN, "RESET: the world it logged in to");
    // inside a transaction, as SWITCH WORLD: the transaction goes on in w, and the session stays there after COMMIT
    s.run(&db, "begin; set chronos.world = 'w'", &[]).unwrap();
    assert_eq!(s.branch, "w");
    s.run(&db, "rollback", &[]).unwrap();
    assert_eq!(s.branch, MAIN, "undone by ROLLBACK, as a SET is");
    s.run(&db, "begin; set chronos.world = 'w'; commit", &[]).unwrap();
    assert_eq!(s.branch, "w", "kept by COMMIT");
}

#[test]
fn discard_all_puts_the_login_world_back() {
    let db = Db::new();
    let mut s = setup(&db);
    s.run(&db, "switch world w", &[]).unwrap();
    assert_eq!(s.branch, "w");
    s.run(&db, "discard all", &[]).unwrap();
    assert_eq!(s.branch, MAIN);
}
