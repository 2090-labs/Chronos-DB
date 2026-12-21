//! A merge's checks read every table's schema under the lock of the world merged into; they reuse the tables the last
//! merge on the thread read while the schema rows are the very same (see `schemas_shared`). Here every merge runs on
//! one thread, the schema changing between them: each check must see the schema as it is now.

use chronos::sql::{Output, Value, run};
use chronos::{Db, MAIN, Resolve};

fn on(db: &Db, branch: &str, q: &str) -> Vec<Output> {
    run(db, branch, q, &[]).unwrap_or_else(|e| panic!("{q} on {branch}: {e}"))
}

fn count(db: &Db, q: &str) -> i64 {
    match on(db, MAIN, q).pop().unwrap().rows[0][0] {
        Value::Int(n) => n,
        ref v => panic!("{q}: {v:?}"),
    }
}

/// `setup` on a new world `w`, then `meanwhile` on main, then the merge: refused or not.
fn merge_after(db: &Db, w: &str, setup: &str, meanwhile: &str) -> Result<(), String> {
    db.fork(MAIN, w).unwrap();
    on(db, w, setup);
    if !meanwhile.is_empty() {
        on(db, MAIN, meanwhile);
    }
    let out = db.merge(w, Resolve::Fail).map(|_| ()).map_err(|e| e.to_string());
    if out.is_err() {
        let _ = db.discard(w);
    }
    out
}

#[test]
fn merge_checks_see_the_schema_as_it_is_now() {
    let db = Db::new();
    on(&db, MAIN, "create table p (id int primary key, code text); create table c (id int primary key, p_id int, n int)");
    // many tables, as an app's database has: the checks read them all
    for i in 0..40 {
        on(&db, MAIN, &format!("create table filler{i} (id int primary key, v text unique)"));
    }
    // merges that pass, to warm what's kept
    for i in 0..5 {
        merge_after(&db, &format!("ok{i}"), &format!("insert into p values ({i}, 'c{i}')"), "").unwrap();
    }

    // no UNIQUE on code yet: both sides' 'dup' merge
    merge_after(&db, "u0", "insert into p values (100, 'dup')", "insert into p values (101, 'dup')").unwrap();
    on(&db, MAIN, "delete from p where id = 101");
    // a UNIQUE added on main between merges: the next merge's check has it
    on(&db, MAIN, "alter table p add constraint p_code unique (code)");
    let e = merge_after(&db, "u1", "insert into p values (200, 'twin')", "insert into p values (201, 'twin')").unwrap_err();
    assert!(e.contains("p_code"), "{e}");
    assert_eq!(count(&db, "select count(*) from p where code = 'twin'"), 1);

    // no foreign key yet: a world deletes a parent while main adds a child of it
    merge_after(&db, "f0", "delete from p where id = 1", "insert into c values (1, 1, 0)").unwrap();
    on(&db, MAIN, "delete from c where id = 1; insert into p values (1, 'c1')");
    // the foreign key added between merges: the same thing is refused
    on(&db, MAIN, "alter table c add constraint c_p foreign key (p_id) references p (id)");
    let e = merge_after(&db, "f1", "delete from p where id = 2", "insert into c values (2, 2, 0)").unwrap_err();
    assert!(e.contains("c_p"), "{e}");
    assert_eq!(count(&db, "select count(*) from p where id = 2"), 1);

    // a CHECK added on main after the world forked: a row the world added that breaks it is refused at the merge
    merge_after(&db, "k0", "insert into c values (3, 3, -5)", "").unwrap();
    on(&db, MAIN, "delete from c where id = 3");
    let e = merge_after(
        &db,
        "k1",
        "insert into c values (4, 4, -1)",
        "alter table c add constraint c_n check (n >= 0) not valid",
    )
    .unwrap_err();
    assert!(e.contains("c_n"), "{e}");

    // and dropped again: it passes
    on(&db, MAIN, "alter table c drop constraint c_n");
    merge_after(&db, "k2", "insert into c values (5, 4, -1)", "").unwrap();
    assert_eq!(count(&db, "select count(*) from c where n < 0"), 1);

    // a UNIQUE the world adds, which rows main added meanwhile break
    let e = merge_after(
        &db,
        "w0",
        "alter table filler7 add constraint f7_id_v unique (id, v)",
        "insert into filler7 values (1, 'a'); insert into filler7 values (2, 'b')",
    );
    assert!(e.is_ok(), "{e:?}");
    // a table the world makes, then one main makes: each merge reads the other's
    merge_after(&db, "t0", "create table made_in_world (id int primary key)", "create table made_on_main (id int primary key)")
        .unwrap();
    assert_eq!(count(&db, "select count(*) from information_schema.tables where table_name like 'made_%'"), 2);
}
