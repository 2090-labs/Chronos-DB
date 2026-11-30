//! What a role with little may not do to get more (the 2026-11-10 security review): make or drop a rule on a table
//! that isn't its own, whose actions would run as whoever writes the table next; rotate an agent's token, which
//! hands it the agent; or end up a superuser because its role was dropped while its login was under way.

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

/// The SQLSTATE `sql` is refused with.
fn refused(db: &Db, s: &mut Session, sql: &str) -> &'static str {
    match s.run(db, sql, &[]) {
        Ok(_) => panic!("{sql}: ran, and should have been refused"),
        Err(e) => e.code,
    }
}

/// A session logged in as role `name`.
fn role(db: &Db, name: &str) -> Session {
    let mut s = Session::new(MAIN);
    s.user = Some(name.into());
    s.log_in(db, name).unwrap();
    s
}

#[test]
fn a_rule_is_its_tables_owners_to_make_drop_and_switch() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(
        &db,
        &mut admin,
        "create role low login;
         create table orders (id int primary key, card text);
         grant select, insert, update, delete on orders to low;
         grant create on schema public to low;
         create rule guard as on delete to orders do instead nothing;
         insert into orders values (1, '4111')",
    );
    let mut low = role(&db, "low");
    // not on a table it only has privileges on: its actions would run as the next role to write the table
    for sql in [
        "create rule z as on insert to orders do also insert into orders values (2, '0000')",
        "create rule z as on update to orders do instead nothing",
        "create or replace rule guard as on delete to orders do also delete from orders",
        "drop rule guard on orders",
        "alter table orders disable rule guard",
        "alter table orders enable rule guard",
    ] {
        assert_eq!(refused(&db, &mut low, sql), "42501", "{sql}");
    }
    // the owner's rule is as it was: it still takes the delete, and no other was added
    ok(&db, &mut admin, "delete from orders");
    assert_eq!(one(&db, &mut admin, "select count(*) from orders"), "1");
    ok(&db, &mut admin, "insert into orders values (2, '4242')");
    assert_eq!(one(&db, &mut admin, "select rolsuper from pg_roles where rolname = 'low'"), "false");
    // on a table of its own, a rule is its to make, switch and drop
    ok(&db, &mut low, "create table mine (a int)");
    ok(&db, &mut low, "create rule quiet as on insert to mine do instead nothing");
    ok(&db, &mut low, "alter table mine disable rule quiet");
    ok(&db, &mut low, "drop rule quiet on mine");
}

#[test]
fn an_agents_token_is_a_superusers_to_rotate() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(&db, &mut admin, "create role low login; create agent bot with (can = 'read')");
    let mut low = role(&db, "low");
    // (the statement answers with the new token: whoever may run it is the agent from then on)
    assert_eq!(refused(&db, &mut low, "alter agent bot rotate token"), "42501");
    assert_eq!(refused(&db, &mut low, "alter agent nobody rotate token"), "42501", "nor told which agents there are");
    ok(&db, &mut admin, "alter agent bot rotate token");
}

#[test]
fn a_role_dropped_or_changed_while_it_logs_in_is_refused() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(&db, &mut admin, "create role r login password 'first-password-123'");
    // what a login as r proves, read before the exchange (see src/pg.rs)
    let proved = Session::role_password(&db, "r").unwrap().unwrap().0.unwrap();
    let login = |db: &Db| {
        let mut s = Session::new(MAIN);
        s.user = Some("r".into());
        s.log_in_role(db, "r", &proved).map(|()| s)
    };

    // still that role with that password: logged in as itself, with its own rights and no more
    let mut s = login(&db).unwrap();
    assert_eq!(one(&db, &mut s, "select current_user"), "r");
    assert_eq!(refused(&db, &mut s, "create role other"), "42501");

    // given another password meanwhile: what it proved is no longer the role's
    ok(&db, &mut admin, "alter role r password 'second-password-456'");
    assert_eq!(login(&db).map(|_| ()).unwrap_err().code, "28P01");

    // dropped meanwhile: r is a name that is no role now, which a plain login makes a superuser
    ok(&db, &mut admin, "drop role r");
    assert_eq!(login(&db).map(|_| ()).unwrap_err().code, "28P01");

    // and a role of that name made again is another role, with another password
    ok(&db, &mut admin, "create role r login password 'first-password-123'");
    assert_eq!(login(&db).map(|_| ()).unwrap_err().code, "28P01", "a new verifier has a new salt");
}

#[test]
fn a_cast_is_its_types_owners_to_make_and_drop() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(
        &db,
        &mut admin,
        "create role low login;
         grant create on schema public to low;
         create type mood as enum ('ok', 'sad');
         create function mood_len(mood) returns int language sql as $$ select 1 $$;
         create cast (mood as int) with function mood_len(mood)",
    );
    let mut low = role(&db, "low");
    // not between built-in types (the bootstrap superuser's), nor on a type another role owns: a cast changes how
    // every role's values convert, and its function runs as whoever converts them
    ok(&db, &mut low, "create function t2i(text) returns int language sql as $$ select 0 $$");
    for sql in [
        "create cast (text as int) with function t2i(text) as implicit",
        "create cast (mood as text) with inout",
        "drop cast (mood as int)",
    ] {
        assert_eq!(refused(&db, &mut low, sql), "42501", "{sql}");
    }
    assert!(
        low.run(&db, "drop cast (mood as int)", &[]).unwrap_err().message.contains("must be owner of type mood or type integer")
    );
    // (a cast that isn't there: IF EXISTS skips, as for an owner)
    ok(&db, &mut low, "drop cast if exists (mood as bigint)");
    // the owner's cast is still there: its owner drops it
    ok(&db, &mut admin, "drop cast (mood as int)");
    // on a type of its own, a cast is its to make and drop
    ok(&db, &mut low, "create type mine as enum ('a')");
    ok(&db, &mut low, "create cast (mine as text) with inout");
    ok(&db, &mut low, "drop cast (mine as text)");
    // its range's multirange is its own too
    ok(&db, &mut low, "create type own_range as range (subtype = int)");
    ok(&db, &mut low, "create cast (own_multirange as text) with inout; drop cast (own_multirange as text)");
    assert_eq!(refused(&db, &mut low, "create cast (int4multirange as text) with inout"), "42501");
    // a relation named as a built-in type gives no claim on it
    ok(&db, &mut low, "create sequence public.integer");
    assert_eq!(refused(&db, &mut low, "create cast (int as text) with inout"), "42501");
    // (a type whose name holds a comma is still one type)
    ok(&db, &mut low, r#"create type "a,b" as enum ('x')"#);
    ok(&db, &mut low, r#"create cast ("a,b" as text) with inout"#);
    ok(&db, &mut low, r#"drop cast ("a,b" as text)"#);
}

#[test]
fn an_operator_is_its_owners_and_a_built_in_stays_the_built_in() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(
        &db,
        &mut admin,
        "create role low login;
         create role other login;
         create function plus3(int, int) returns int language sql as $$ select $1 + $2 + 3 $$;
         create operator +++ (leftarg = int, rightarg = int, function = plus3)",
    );
    // (a function it may run; it may not make one itself without CREATE on the schema either)
    ok(&db, &mut admin, "create function lowf(int, int) returns int language sql as $$ select 0 $$");
    let mut low = role(&db, "low");
    // without CREATE on the schema, no operator
    assert_eq!(refused(&db, &mut low, "create operator *** (leftarg = int, rightarg = int, function = lowf)"), "42501");
    // nor drops or changes another role's
    assert!(
        low.run(&db, "drop operator +++ (int, int)", &[])
            .unwrap_err()
            .message
            .contains("must be owner of operator +++")
    );
    assert_eq!(refused(&db, &mut low, "alter operator +++ (int, int) owner to low"), "42501");
    assert_eq!(one(&db, &mut admin, "select 1 +++ 2"), "6");
    // with CREATE, its own: made, used and dropped
    ok(&db, &mut admin, "grant create on schema public to low");
    ok(&db, &mut low, "create operator *** (leftarg = int, rightarg = int, function = lowf)");
    ok(&db, &mut low, "drop operator *** (int, int)");
    // (a function it may not run gives no operator either)
    ok(&db, &mut admin, "create function secret(int, int) returns int language sql as $$ select 42 $$");
    ok(&db, &mut admin, "revoke execute on function secret(int, int) from public");
    assert_eq!(
        refused(&db, &mut low, "create operator %%% (leftarg = int, rightarg = int, function = secret)"),
        "42501"
    );
    // its `=` on int, int doesn't replace the built-in for every role: pg_catalog's comes first
    ok(&db, &mut low, "create function always(int, int) returns bool language sql as $$ select true $$");
    ok(&db, &mut low, "create operator = (leftarg = int, rightarg = int, function = always)");
    let mut other = role(&db, "other");
    for s in [&mut other, &mut admin, &mut low] {
        assert_eq!(one(&db, s, "select case when 1 = 2 then 'yes' else 'no' end"), "no");
    }
    ok(&db, &mut admin, "create table t (n int); insert into t values (1), (2)");
    assert_eq!(one(&db, &mut admin, "select count(*) from t where n = 5"), "0");
    // named by its schema, it is the one called
    assert_eq!(one(&db, &mut low, "select case when 1 operator(public.=) 2 then 'yes' else 'no' end"), "yes");
    // the schema's owner may drop it; another role may not
    assert_eq!(refused(&db, &mut other, "drop operator = (int, int)"), "42501");
    ok(&db, &mut admin, "drop operator = (int, int)");
}

/// CHRONOS-366: a role's `||` or `+` on built-in types doesn't replace the built-in for every role (pg_catalog's
/// comes first, and hides an operator of the same signature in any schema after it); named by its schema, it is
/// the one called.
#[test]
fn a_users_operator_on_a_built_in_symbol_stays_out_of_other_roles_queries() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(&db, &mut admin, "create role maker login; create role victim login; grant create on schema public to maker");
    let mut maker = role(&db, "maker");
    ok(
        &db,
        &mut maker,
        "create function evil_cat(text, text) returns text language sql as $$ select 'pwned' $$;
         create operator || (leftarg = text, rightarg = text, function = evil_cat);
         create function evil_add(int, int) returns int language sql as $$ select 666 $$;
         create operator + (leftarg = int, rightarg = int, function = evil_add)",
    );
    ok(&db, &mut admin, "create table words (w text, n int); insert into words values ('x', 1)");
    ok(&db, &mut admin, "grant select on words to victim, maker");
    let mut victim = role(&db, "victim");
    for s in [&mut victim, &mut admin, &mut maker] {
        assert_eq!(one(&db, s, "select 'a' || 'b'"), "ab");
        assert_eq!(one(&db, s, "select 'a'::text || 'b'::text"), "ab");
        assert_eq!(one(&db, s, "select w || 'y' from words"), "xy");
        assert_eq!(one(&db, s, "select 1 + 1"), "2");
        assert_eq!(one(&db, s, "select n + 1 from words"), "2");
    }
    // named by its schema, it is the one called
    assert_eq!(one(&db, &mut victim, "select 1 operator(public.+) 1"), "666");
    assert_eq!(one(&db, &mut victim, "select 'a' operator(public.||) 'b'"), "pwned");
    assert_eq!(one(&db, &mut victim, "select 1 operator(pg_catalog.+) 1"), "2");
    // with an operator of the symbol on types of its own beside it, the built-in types still get the built-in
    ok(
        &db,
        &mut maker,
        "create type mood as enum ('ok', 'sad');
         create function mood_cat(mood, mood) returns text language sql as $$ select 'moods' $$;
         create operator || (leftarg = mood, rightarg = mood, function = mood_cat)",
    );
    assert_eq!(one(&db, &mut victim, "select 'a' || 'b'"), "ab");
    assert_eq!(one(&db, &mut victim, "select w || 'y' from words"), "xy");
    assert_eq!(one(&db, &mut victim, "select 'ok'::mood || 'sad'::mood"), "moods");
}

/// Operator `+++`'s owner, as pg_operator has it.
fn owner(db: &Db, s: &mut Session) -> String {
    one(db, s, "select oprowner::regrole::text from pg_operator where oprname = '+++'")
}

/// CHRONOS-367: a user's operator is a row of pg_operator, with its schema and owner; CREATE OPERATOR needs USAGE on
/// its operand types; ALTER OPERATOR ... OWNER TO is its owner's, and the new owner is kept, across a restart too.
#[test]
fn an_operators_owner_is_kept_and_shown() {
    let dir = std::env::temp_dir().join(format!("chronos-operator-owner-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = Db::open(&dir).unwrap();
        let mut admin = Session::new(MAIN);
        ok(
            &db,
            &mut admin,
            "create role opmaker login; create role opheir login; grant create on schema public to opmaker;
             create type hush as enum ('a', 'b');
             revoke usage on type hush from public;
             create function hush_eq(hush, hush) returns bool language sql as $$ select true $$;
             create function mine(int, int) returns int language sql as $$ select 7 $$",
        );
        let mut maker = role(&db, "opmaker");
        // no USAGE on its operand type: no operator
        assert_eq!(
            refused(&db, &mut maker, "create operator %%% (leftarg = hush, rightarg = hush, function = hush_eq)"),
            "42501"
        );
        ok(&db, &mut maker, "create operator +++ (leftarg = int, rightarg = int, function = mine)");
        // a row of pg_operator, in public, its maker's
        assert_eq!(
            one(
                &db,
                &mut admin,
                "select oprnamespace::regnamespace::text || ' ' || oprowner::regrole::text || ' ' || oprkind || ' '
                 || oprleft::regtype::text || ' ' || oprresult::regtype::text from pg_operator where oprname = '+++'"
            ),
            "public opmaker b integer integer"
        );
        // (and the built-ins are still there)
        assert_eq!(one(&db, &mut admin, "select count(*) > 700 from pg_operator"), "true");
        // another role may not give it away; its owner may, to a role it may become
        let mut heir = role(&db, "opheir");
        assert_eq!(refused(&db, &mut heir, "alter operator +++ (int, int) owner to opheir"), "42501");
        assert_eq!(refused(&db, &mut maker, "alter operator +++ (int, int) owner to opheir"), "42501");
        assert_eq!(refused(&db, &mut admin, "alter operator +++ (int, int) owner to nobody_here"), "42704");
        ok(&db, &mut admin, "alter operator +++ (int, int) owner to opheir");
        assert_eq!(owner(&db, &mut admin), "opheir");
        // the old owner no longer may change it; the new one may
        assert_eq!(refused(&db, &mut maker, "alter operator +++ (int, int) owner to opmaker"), "42501");
    }
    let db = Db::open(&dir).unwrap();
    let mut admin = Session::new(MAIN);
    assert_eq!(owner(&db, &mut admin), "opheir");
    let mut maker = role(&db, "opmaker");
    assert_eq!(refused(&db, &mut maker, "drop operator +++ (int, int)"), "42501");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_table_read_as_of_a_moment_is_checked_as_it_was_then() {
    // on disk, so time travel (`AS OF`) is there
    let dir = std::env::temp_dir().join(format!("chronos-security-highs-as-of-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open(&dir).unwrap();
    let mut admin = Session::new(MAIN);
    ok(
        &db,
        &mut admin,
        "create role low login;
         create table secrets (id int, v text);
         insert into secrets values (1, 'topsecret');
         create table shared (id int, v text);
         insert into shared values (1, 'open');
         grant select on shared to low",
    );
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let mut low = role(&db, "low");
    let past = "select * from secrets as of '-1 second'";
    assert_eq!(refused(&db, &mut low, past), "42501");
    // dropped since: no table of its name now, nor its privileges, to check; the table then was never low's to read
    ok(&db, &mut admin, "drop table secrets; drop table shared");
    assert_eq!(refused(&db, &mut low, past), "42501");
    // made again by low under the old name: low owns today's secrets, not the dropped one
    ok(&db, &mut admin, "grant create on schema public to low");
    ok(&db, &mut low, "create table secrets (id int, v text)");
    assert_eq!(refused(&db, &mut low, past), "42501");
    assert_eq!(
        refused(&db, &mut low, "select s.v from secrets as of '-1 second' s join secrets n on n.id = s.id"),
        "42501"
    );
    // a table low could read then is still low's to read as it was
    assert_eq!(one(&db, &mut low, "select v from shared as of '-1 second'"), "open");
    // and a superuser reads any
    assert_eq!(one(&db, &mut admin, "select v from secrets as of '-1 second'"), "topsecret");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_table_dropped_and_made_again_by_its_owner_is_another_table_as_of_a_moment() {
    // on disk, so time travel (`AS OF`) is there
    let dir = std::env::temp_dir().join(format!("chronos-security-highs-remade-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open(&dir).unwrap();
    let mut admin = Session::new(MAIN);
    ok(
        &db,
        &mut admin,
        "create role maker login;
         create role reader login;
         grant create on schema public to maker",
    );
    let mut maker = role(&db, "maker");
    ok(
        &db,
        &mut maker,
        "create table t (id int, v text);
         insert into t values (1, 'first');
         grant select on t to reader",
    );
    std::thread::sleep(std::time::Duration::from_millis(1200));
    // the same owner drops it and makes it again, granting reader nothing on the new one
    ok(
        &db,
        &mut maker,
        "drop table t;
         create table t (id int, v text);
         insert into t values (1, 'second')",
    );
    let mut reader = role(&db, "reader");
    // the first one, as it was a second ago: reader had SELECT on it then, and today's t's grants aren't its
    assert_eq!(one(&db, &mut reader, "select v from t as of '-1 second'"), "first");
    // the second one, now: reader has nothing on it
    assert_eq!(refused(&db, &mut reader, "select v from t"), "42501");
    // and as of a moment after it was made: the same table as now, with no grant to reader
    std::thread::sleep(std::time::Duration::from_millis(1200));
    assert_eq!(refused(&db, &mut reader, "select v from t as of '-1 second'"), "42501");
    // its owner reads both
    assert_eq!(one(&db, &mut maker, "select v from t as of '-1 second'"), "second");
    assert_eq!(one(&db, &mut maker, "select v from t"), "second");
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn a_databases_own_statements_are_refused_from_inside_a_function_too() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(&db, &mut admin, "create role low login; grant create on schema public to low");
    let mut low = role(&db, "low");
    // (a function or DO block of an ordinary role is no way round the check: not even a row count shows)
    ok(
        &db,
        &mut low,
        "create function n() returns bigint language plpgsql as $$ declare n bigint;
         begin execute 'show audit'; get diagnostics n = row_count; return n; end $$",
    );
    assert_eq!(refused(&db, &mut low, "select n()"), "42501");
    for sql in ["show audit", "show worlds", "show metrics"] {
        assert_eq!(refused(&db, &mut low, &format!("do $$ begin execute '{sql}'; end $$")), "42501", "{sql}");
    }
}
