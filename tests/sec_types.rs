//! User types and UUIDs as the 2026-11-30 engine review found them: a range or base type made in one world (or
//! database) changed what the same name meant in every other, and gen_random_uuid() followed setseed.

use chronos::sql::Session;
use chronos::{Db, MAIN};

fn ok(db: &Db, s: &mut Session, sql: &str) {
    s.run(db, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The one value `sql` gives.
fn one(db: &Db, s: &mut Session, sql: &str) -> String {
    let out = s.run(db, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap();
    out.rows[0][0].to_text()
}

/// A range type remade in an agent's world over another subtype is that world's: main's of the name is as it was.
#[test]
fn a_range_type_remade_in_a_world_leaves_mains_alone() {
    let (db, mut s) = (Db::new(), Session::new(MAIN));
    ok(
        &db,
        &mut s,
        "create type sec_r as range (subtype = int);
         create table sec_rt (id int primary key, x sec_r);
         insert into sec_rt values (1, '[1,5)')",
    );
    assert_eq!(one(&db, &mut s, "select pg_typeof(upper('[1,5)'::sec_r))"), "integer");
    ok(
        &db,
        &mut s,
        "create world sec_w; use world sec_w;
         drop table sec_rt; drop type sec_r;
         create type sec_r as range (subtype = text)",
    );
    assert_eq!(one(&db, &mut s, "select pg_typeof(upper('[a,b)'::sec_r))"), "text");
    assert_eq!(one(&db, &mut s, "select upper('[a,b)'::sec_r)"), "b");
    // main's is still over integers, for its literals and its column
    ok(&db, &mut s, "use world main");
    assert_eq!(one(&db, &mut s, "select pg_typeof(upper('[1,5)'::sec_r))"), "integer");
    assert!(s.run(&db, "select '[a,b)'::sec_r", &[]).is_err(), "main's range takes integers only");
    assert_eq!(one(&db, &mut s, "select upper(x) + 1 from sec_rt"), "6");
    // and the world's is still its own
    ok(&db, &mut s, "use world sec_w");
    assert_eq!(one(&db, &mut s, "select pg_typeof(upper('[a,b)'::sec_r))"), "text");
}

/// A base type of one name in two databases: each reads its values as its own representation.
#[test]
fn a_base_type_of_the_same_name_in_another_database_is_its_own() {
    let make = |input: &str, output: &str| {
        let (db, mut s) = (Db::new(), Session::new(MAIN));
        ok(
            &db,
            &mut s,
            &format!(
                "create type sec_b;
                 create function sec_b_in(cstring) returns sec_b as '{input}' language internal strict immutable;
                 create function sec_b_out(sec_b) returns cstring as '{output}' language internal strict immutable;
                 create type sec_b (internallength = variable, input = sec_b_in, output = sec_b_out)"
            ),
        );
        (db, s)
    };
    let (ints, mut si) = make("int4in", "int4out");
    let (texts, mut st) = make("textin", "textout");
    assert_eq!(one(&texts, &mut st, "select 'abc'::sec_b::text"), "abc");
    // the second database's text type didn't become the first's
    assert_eq!(one(&ints, &mut si, "select '12'::sec_b::text"), "12");
    assert!(si.run(&ints, "select 'abc'::sec_b", &[]).is_err(), "the first database's takes integers only");
}

/// A base type made in main, used by a table, read in a world forked from main after a reopen (nothing cached): the
/// world has the type's row from main, so the table reads, not as a damaged schema (Codex on #493).
#[test]
fn a_base_type_made_in_main_reads_in_a_fork() {
    let dir = std::env::temp_dir().join(format!("chronos-sec-types-base-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = Db::open(&dir).unwrap();
        let mut s = Session::new(MAIN);
        ok(
            &db,
            &mut s,
            "create type sec_fb;
             create function sec_fb_in(cstring) returns sec_fb as 'int4in' language internal strict immutable;
             create function sec_fb_out(sec_fb) returns cstring as 'int4out' language internal strict immutable;
             create type sec_fb (internallength = variable, input = sec_fb_in, output = sec_fb_out);
             create table sec_fbt (id int primary key, v sec_fb);
             insert into sec_fbt values (1, '7');
             create world sec_fw",
        );
    }
    let db = Db::open(&dir).unwrap();
    let mut s = Session::new("sec_fw");
    assert_eq!(one(&db, &mut s, "select v::text from sec_fbt where id = 1"), "7");
    assert_eq!(one(&db, &mut s, "select '12'::sec_fb::text"), "12");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

/// gen_random_uuid() comes from the operating system's generator: setseed (which a pooled connection's next client
/// inherits) doesn't make it predictable.
#[test]
fn gen_random_uuid_ignores_setseed() {
    let db = Db::new();
    let mut uuids = vec![];
    for _ in 0..2 {
        let mut s = Session::new(MAIN);
        ok(&db, &mut s, "select setseed(0.5)");
        uuids.push(one(&db, &mut s, "select gen_random_uuid()"));
        uuids.push(one(&db, &mut s, "select gen_random_uuid()"));
    }
    for u in &uuids {
        assert_eq!(u.len(), 36, "{u}");
        assert_eq!(&u[14..15], "4", "version 4: {u}");
        assert!(matches!(&u[19..20], "8" | "9" | "a" | "b"), "RFC 4122 variant: {u}");
    }
    let mut distinct = uuids.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), uuids.len(), "the same seed gave the same UUIDs: {uuids:?}");
}

/// One session making more anonymous record shapes than the old process-wide cap (65,536, then 54000 for every
/// session until a restart): the shapes nothing holds are swept, and record queries keep working there and in other
/// sessions; a composite type's shape, a table column of it and a prepared statement's plan survive the sweep.
#[test]
fn anonymous_record_shapes_are_swept_not_capped() {
    use chronos::sql::{make_record_shape, record_places_made, record_shapes, sweep_record_shapes};
    let db = Db::new();
    let (mut a, mut b) = (Session::new(MAIN), Session::new(MAIN));
    ok(
        &db,
        &mut b,
        "create type sec_ct as (x int, y text);
         create table sec_ctt (id int primary key, v sec_ct);
         insert into sec_ctt values (1, row(3, 'q'));
         prepare sec_p as select (s).sec_kept + 1 from (select 41 as sec_kept) s",
    );
    assert_eq!(one(&db, &mut b, "execute sec_p"), "42");
    let made = record_places_made();
    // (no statement here makes an anonymous shape of its own fields by itself: make them as a statement's rows would)
    const N: usize = 70_000;
    for i in 0..N {
        make_record_shape(&[&format!("sec_c{i}")]).unwrap();
    }
    let n = record_places_made() - made;
    assert!(n >= N as u64, "each made a shape of its own: {n} places for {N}, {} kept", record_shapes());
    assert!(record_shapes() < 65_536 + 4_096 + 64, "past the sweep point, nothing held was swept: {}", record_shapes());
    sweep_record_shapes();
    assert!(record_shapes() < 65_536, "the shapes nothing holds were swept: {} kept", record_shapes());
    // a new shape still gets a place, in this session and another
    assert_eq!(one(&db, &mut a, "select (t).sec_after from (select 'ok' as sec_after) t"), "ok");
    let mut c = Session::new(MAIN);
    assert_eq!(one(&db, &mut c, "select (t).sec_other from (select 5 as sec_other) t"), "5");
    // the composite type, its column and the prepared statement are as they were
    assert_eq!(one(&db, &mut b, "select (row(7, 'z')::sec_ct).y"), "z");
    assert_eq!(one(&db, &mut b, "select (v).y from sec_ctt where id = 1"), "q");
    assert_eq!(one(&db, &mut c, "select ('(1,w)'::sec_ct).y"), "w");
    assert_eq!(one(&db, &mut b, "execute sec_p"), "42");
}

