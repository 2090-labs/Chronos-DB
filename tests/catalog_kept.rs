//! A query of information_schema or pg_catalog uses the catalog built last for its world when nothing has changed
//! (see `Catalog::kept`), and pg_proc's built-in rows are left out of a read pinned to another schema. Every answer
//! here is checked against the same query in a database of its own, whose catalog is built for it: what's kept must
//! never show one world's objects in another, a change late, or one session's settings in another's.

use chronos::sql::{Session, Value};
use chronos::{Db, MAIN, Resolve};

fn run(db: &Db, s: &mut Session, q: &str) -> Vec<Vec<String>> {
    run_with(db, s, q, &[])
}

fn run_with(db: &Db, s: &mut Session, q: &str, params: &[Value]) -> Vec<Vec<String>> {
    let out = s.run(db, q, params).unwrap_or_else(|e| panic!("{q}: {} {}", e.code, e.message));
    out.last().unwrap().rows.iter().map(|r| r.iter().map(Value::to_text).collect()).collect()
}

const SETUP: &str = "create schema app; create sequence app.s; create sequence s2; \
    create table public.items (id bigserial primary key, title text not null, at date default '2020-01-02', \
                               n numeric default 1.5, gap interval default '1 day 2 hours', b bytea default '\\x01'); \
    create table app.t (id int primary key default nextval('app.s'), name text default 'x', \
                        ref bigint references public.items (id)); \
    create view public.v as select id, title from public.items; \
    create function public.add_one(x int) returns int language sql as 'select x + 1'; \
    create function app.twice(x int) returns int language sql as 'select x * 2'";

/// What the schema load of a PostgREST-like server reads (Forkbase's), each for `$1`.
const LOAD: [&str; 6] = [
    "select table_name, table_type from information_schema.tables where table_schema = $1 order by 1",
    "select table_name, column_name, data_type, udt_schema, udt_name, is_nullable, column_default \
     from information_schema.columns where table_schema = $1 order by table_name, ordinal_position",
    "select kcu.table_name, kcu.column_name from information_schema.table_constraints tc \
     join information_schema.key_column_usage kcu on tc.constraint_name = kcu.constraint_name \
     and tc.table_name = kcu.table_name where tc.table_schema = $1 and kcu.table_schema = $1 \
     and tc.constraint_type = 'PRIMARY KEY' order by kcu.table_name, kcu.ordinal_position",
    "select tc.constraint_name, kcu.table_name, kcu.column_name, ccu.table_schema, ccu.table_name, ccu.column_name \
     from information_schema.table_constraints tc join information_schema.key_column_usage kcu \
     on tc.constraint_name = kcu.constraint_name and kcu.constraint_schema = tc.constraint_schema \
     and tc.table_name = kcu.table_name join information_schema.constraint_column_usage ccu \
     on ccu.constraint_name = tc.constraint_name and ccu.constraint_schema = tc.constraint_schema \
     where tc.table_schema = $1 and kcu.table_schema = $1 and tc.constraint_type = 'FOREIGN KEY' order by 1",
    "select p.proname::text, p.proargnames, p.pronargdefaults::int, p.provolatile::text, p.proretset, \
     pg_get_function_result(p.oid) from pg_proc p join pg_namespace n on n.oid = p.pronamespace \
     where n.nspname = $1 and p.prokind = 'f' order by p.proname",
    "select c.relname, a.attname, pg_get_expr(d.adbin, d.adrelid) from pg_attrdef d \
     join pg_class c on c.oid = d.adrelid join pg_attribute a on a.attrelid = d.adrelid and a.attnum = d.adnum \
     join pg_namespace n on n.oid = c.relnamespace where n.nspname = $1 order by 1, 2",
];

/// Each of `LOAD` for each schema, in session `s`.
fn load(db: &Db, s: &mut Session) -> Vec<Vec<Vec<String>>> {
    let mut out = vec![];
    for schema in ["public", "app"] {
        for q in LOAD {
            out.push(run_with(db, s, q, &[Value::Text(schema.into())]));
        }
    }
    out
}

/// `load` in a database of its own: `setup`, then `settings` in a new session, then the queries. Nothing kept from
/// another database can answer it.
fn fresh(setup: &[&str], settings: &str) -> Vec<Vec<Vec<String>>> {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    for q in setup {
        run(&db, &mut s, q);
    }
    let mut s = Session::new(MAIN);
    if !settings.is_empty() {
        run(&db, &mut s, settings);
    }
    load(&db, &mut s)
}

#[test]
fn a_kept_catalog_answers_as_a_fresh_one() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    run(&db, &mut s, SETUP);
    let plain = fresh(&[SETUP], "");
    // the same queries again and again: each time as the first time
    for _ in 0..3 {
        assert_eq!(load(&db, &mut s), plain);
    }

    // sessions that differ in what changes how the catalog shows things, taking turns with nothing written between:
    // the search_path (names bare or qualified), DateStyle, IntervalStyle, the time zone, extra_float_digits,
    // bytea_output, the role
    let settings = [
        "set search_path = app, public",
        "set datestyle = 'German, DMY'",
        "set intervalstyle = 'iso_8601'",
        "set timezone = 'Asia/Kolkata'",
        "set extra_float_digits = -3",
        "set bytea_output = 'escape'",
    ];
    let mut sessions: Vec<(Session, Vec<Vec<Vec<String>>>)> = settings
        .iter()
        .map(|set| {
            let mut x = Session::new(MAIN);
            run(&db, &mut x, set);
            (x, fresh(&[SETUP], set))
        })
        .collect();
    for _ in 0..2 {
        for (x, want) in sessions.iter_mut() {
            assert_eq!(&load(&db, x), want);
            assert_eq!(load(&db, &mut s), plain, "the default session after another's");
        }
    }

    // a change shows at once: a table made, a column added, one dropped, a default changed, a function made
    let changes = [
        "create table public.more (k text primary key)",
        "alter table public.items add column extra int default 7",
        "alter table app.t drop column name",
        "alter table public.items alter column title set default 'untitled'",
        "create function public.add_two(x int) returns int language sql as 'select x + 2'",
        "drop view public.v",
    ];
    let mut done = vec![SETUP];
    for c in changes {
        run(&db, &mut s, c);
        done.push(c);
        assert_eq!(load(&db, &mut s), fresh(&done, ""), "after {c}");
    }
}

#[test]
fn each_world_and_transaction_sees_its_own_catalog() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    run(&db, &mut s, SETUP);
    db.fork(MAIN, "w").unwrap();
    let mut w = Session::new("w");
    run(&db, &mut w, "create table public.only_w (id int primary key); alter table public.items drop column n");
    let main_load = fresh(&[SETUP], "");
    let w_load = fresh(&[SETUP, "create table public.only_w (id int primary key); alter table public.items drop column n"], "");
    assert_ne!(main_load, w_load);
    // taking turns, nothing written between: neither sees the other's
    for _ in 0..3 {
        assert_eq!(load(&db, &mut s), main_load);
        assert_eq!(load(&db, &mut w), w_load);
    }

    // a transaction sees what it made, and after ROLLBACK nobody does
    let mut t = Session::new(MAIN);
    run(&db, &mut t, "begin; create table public.in_tx (id int primary key)");
    let tables = "select table_name from information_schema.tables where table_schema = 'public' order by 1";
    let in_tx = run(&db, &mut t, tables);
    assert!(in_tx.iter().any(|r| r[0] == "in_tx"), "{in_tx:?}");
    let outside = run(&db, &mut s, tables);
    assert!(!outside.iter().any(|r| r[0] == "in_tx"), "{outside:?}");
    assert_eq!(run(&db, &mut t, tables), in_tx);
    run(&db, &mut t, "rollback");
    assert_eq!(run(&db, &mut t, tables), outside);
    assert_eq!(load(&db, &mut s), main_load);

    // merged, main has the world's
    db.merge("w", Resolve::Fail).unwrap();
    assert_eq!(load(&db, &mut s), w_load);
}

#[test]
fn a_new_role_and_its_grants_show_at_once() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    run(&db, &mut s, SETUP);
    // (each grant to a role other than the owner, as aclexplode reads relacl)
    let grants = "select g.grantee::regrole::text, g.privilege_type from pg_class c, aclexplode(c.relacl) g \
                  where c.relname = 'items' and g.grantee <> c.relowner order by 1, 2";
    let roles = "select rolname from pg_roles where rolname like 'reader%' order by 1";
    assert_eq!(run(&db, &mut s, grants), Vec::<Vec<String>>::new());
    run(&db, &mut s, "create role reader");
    assert_eq!(run(&db, &mut s, roles), [["reader"]]);
    run(&db, &mut s, "grant select on public.items to reader");
    assert_eq!(run(&db, &mut s, grants), [["reader", "SELECT"]]);
    run(&db, &mut s, "create role reader2; grant insert on public.items to reader2");
    assert_eq!(run(&db, &mut s, roles), [["reader"], ["reader2"]]);
    assert_eq!(run(&db, &mut s, grants), [["reader", "SELECT"], ["reader2", "INSERT"]]);
    run(&db, &mut s, "revoke select on public.items from reader; revoke insert on public.items from reader2; drop role reader2");
    assert_eq!(run(&db, &mut s, grants), Vec::<Vec<String>>::new());
    assert_eq!(run(&db, &mut s, roles), [["reader"]]);
}

/// pg_proc read in one schema: the built-in functions (all in pg_catalog) are left out unless it is pg_catalog, and
/// the answer is always that of reading every row (through a subquery, which nothing narrows).
#[test]
fn pg_proc_in_one_schema() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    run(&db, &mut s, SETUP);
    let same = |s: &mut Session, q: &str, params: &[Value]| {
        let got = run_with(&db, s, q, params);
        let whole = match q.contains("from pg_proc p") {
            true => q.replacen("from pg_proc p", "from (select * from pg_proc) p", 1),
            false => q.replacen("join pg_proc p", "join (select * from pg_proc) p", 1),
        };
        assert_ne!(whole, q);
        assert_eq!(got, run_with(&db, s, &whole, params), "{q}");
        got
    };
    let by_name = "select p.proname::text from pg_proc p join pg_namespace n on n.oid = p.pronamespace \
                   where n.nspname = $1 and p.prokind = 'f' order by 1";
    assert_eq!(same(&mut s, by_name, &[Value::Text("public".into())]), [["add_one"]]);
    assert_eq!(same(&mut s, by_name, &[Value::Text("app".into())]), [["twice"]]);
    assert_eq!(same(&mut s, by_name, &[Value::Text("nowhere".into())]), Vec::<Vec<String>>::new());
    assert_eq!(same(&mut s, by_name, &[Value::Null]), Vec::<Vec<String>>::new());
    assert!(same(&mut s, by_name, &[Value::Text("pg_catalog".into())]).len() > 2000);
    for q in [
        // constants, casts, the join's ON or the WHERE, either side of `=`
        "select p.proname::text from pg_proc p join pg_namespace n on n.oid = p.pronamespace where n.nspname = 'public' order by 1",
        "select p.proname::text from pg_proc p join pg_namespace n on p.pronamespace = n.oid and 'app'::name = n.nspname order by 1",
        "select p.proname::text from pg_proc p, pg_namespace n where n.oid = p.pronamespace and n.nspname = 'pg_catalog' and p.proname = 'lower'",
        "select count(*) from pg_proc p where p.pronamespace = 2200",
        "select count(*) from pg_proc p where p.pronamespace = 11",
        "select count(*) from pg_proc p where pronamespace = 'public'::regnamespace",
        "select count(*) from pg_proc p where p.pronamespace = 11 and p.oid = 'lower(text)'::regprocedure",
        "select p.proname::text from pg_proc p where p.pronamespace = 2200 and p.proname = 'add_one'",
        "select p.proname::text from pg_proc p where p.proname = 'lower' and p.pronamespace = 2200",
        // an outer join's ON doesn't drop the other side's rows: nothing is narrowed
        "select n.nspname::text, count(p.oid) from pg_namespace n left join pg_proc p on p.pronamespace = n.oid \
         and n.nspname = 'public' where n.nspname in ('public', 'pg_catalog') group by 1 order by 1",
        "select count(*) from pg_proc p left join pg_namespace n on n.oid = p.pronamespace and n.nspname = 'public'",
        // pg_namespace's name compared otherwise, or another table's: not a pin
        "select count(*) from pg_proc p join pg_namespace n on n.oid = p.pronamespace where n.nspname like 'pub%'",
        "select count(*) from pg_proc p join pg_namespace n on n.oid = p.pronamespace where n.nspname <> 'public'",
        "select count(*) from pg_proc p join pg_namespace n on n.oid = p.proowner where n.nspname = 'public'",
    ] {
        same(&mut s, q, &[]);
    }
    assert_eq!(same(&mut s, "select count(*) from pg_proc p where p.pronamespace = 2200", &[]), [["1"]]);
}
