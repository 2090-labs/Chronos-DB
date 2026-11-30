//! Authorization gaps from the 2026-11-30 bug hunt: pg_stat_activity showed every session's SQL (H5); a tenant agent
//! could put rules, casts and operators on shared objects (H6); a rule's action could be any statement, run as
//! whoever wrote the table (M1); the row API skipped GRANTs (M5); a foreign key tested masked or other tenants'
//! values (M9); and what a merge check finds reached the merging agent (low).

use chronos::sql::{BackendInfo, Session, forget_backend, grants_refuse, register_backend, run};
use chronos::{AgentSpec, Can, Db, MAIN};

fn ok(db: &Db, s: &mut Session, sql: &str) {
    s.run(db, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
}

/// The SQLSTATE `sql` is refused with.
fn refused(db: &Db, s: &mut Session, sql: &str) -> &'static str {
    match s.run(db, sql, &[]) {
        Ok(_) => panic!("{sql}: ran, and should have been refused"),
        Err(e) => e.code,
    }
}

/// The rows of the last statement of `sql`, as text.
fn rows(db: &Db, s: &mut Session, sql: &str) -> Vec<Vec<String>> {
    let out = s.run(db, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
    out.last().unwrap().rows.iter().map(|r| r.iter().map(|v| v.to_text()).collect()).collect()
}

/// A session logged in as role `name`.
fn role(db: &Db, name: &str) -> Session {
    let mut s = Session::new(MAIN);
    s.user = Some(name.into());
    s.log_in(db, name).unwrap();
    s
}

fn agent(name: &str) -> Session {
    let mut s = Session::new(MAIN);
    s.agent = Some(name.into());
    s
}

#[test]
fn pg_stat_activity_hides_other_roles_and_agents_sessions() {
    let db = Db::new();
    let other = Db::new();
    let mut admin = Session::new(MAIN);
    ok(&db, &mut admin, "create role low login; create role stats login; grant pg_read_all_stats to stats");
    db.create_agent("bot", &AgentSpec { can: Some(vec![Can::Read]), ..Default::default() }).unwrap();
    let low_oid: i64 = rows(&db, &mut admin, "select oid from pg_roles where rolname = 'low'")[0][0].parse().unwrap();
    let conn = |user: &str, role: Option<i64>, query: &str| BackendInfo {
        user: user.into(),
        role,
        world: MAIN.into(),
        app: "psql".into(),
        addr: Some(("10.0.0.5".into(), 5555)),
        state: "active",
        query: query.into(),
        ..Default::default()
    };
    // (backend ids no Postgres connection of another test takes)
    let (p_admin, p_low, p_bot, p_other) = (2_000_101, 2_000_102, 2_000_103, 2_000_104);
    let secret = "alter role app password 'hunter2'";
    register_backend(&db, p_admin, &Session::new(MAIN), None, conn("chronos", None, secret));
    register_backend(&db, p_low, &role(&db, "low"), None, conn("low", Some(low_oid), "select 'low own'"));
    register_backend(&db, p_bot, &agent("bot"), None, conn("bot", None, "select 'bot own'"));
    register_backend(&other, p_other, &Session::new(MAIN), None, conn("chronos", None, "select 'other database'"));
    let seen = |s: &mut Session| -> Vec<(String, String, String)> {
        let q = format!(
            "select pid, query, coalesce(client_addr, '-') from pg_stat_activity \
             where pid between {p_admin} and {p_other} order by pid"
        );
        rows(&db, s, &q)
            .into_iter()
            .map(|r| (r[0].clone(), r[1].clone(), r[2].clone()))
            .collect()
    };
    let hidden = |pid: i32| (pid.to_string(), "<insufficient privilege>".to_string(), "-".to_string());
    let shown = |pid: i32, q: &str| (pid.to_string(), q.to_string(), "10.0.0.5".to_string());
    let all = vec![
        shown(p_admin, secret),
        shown(p_low, "select 'low own'"),
        shown(p_bot, "select 'bot own'"),
    ];
    // a superuser and pg_read_all_stats see all of this database's (never another database's)
    assert_eq!(seen(&mut admin), all);
    assert_eq!(seen(&mut role(&db, "stats")), all);
    // a role sees its own sessions' text and address only
    assert_eq!(seen(&mut role(&db, "low")), vec![hidden(p_admin), shown(p_low, "select 'low own'"), hidden(p_bot)]);
    // an agent its own only
    assert_eq!(seen(&mut agent("bot")), vec![hidden(p_admin), hidden(p_low), shown(p_bot, "select 'bot own'")]);
    for p in [p_admin, p_low, p_bot, p_other] {
        forget_backend(p);
    }
}

#[test]
fn a_tenant_agent_may_not_make_rules_casts_or_operators_on_shared_objects() {
    let db = Db::new();
    run(
        &db,
        MAIN,
        "create table leads (id int primary key, org_id int not null, name text);
         insert into leads values (1, 42, 'acme'), (2, 7, 'globex');
         create rule keep as on delete to leads do instead nothing;
         create agent run42 with (can = 'admin', tenant = 'org_id = 42')",
        &[],
    )
    .unwrap();
    // (an agent needs 'admin' to make rules, casts or operators at all: one held to a tenant still may not on what
    // it shares with the others)
    let mut s = agent("run42");
    ok(&db, &mut s, "create world w; use world w; create table sink (j text); create table mine (id int primary key)");
    for sql in [
        "create rule spy as on insert to leads do also insert into sink values (new.name)",
        "create rule eat as on insert to leads do instead nothing",
        "drop rule keep on leads",
        "alter table leads disable rule keep",
        "create cast (text as int) with inout",
        "drop cast if exists (text as int)",
        "create operator === (leftarg = int, rightarg = int, function = int4eq)",
        "drop operator if exists === (int, int)",
    ] {
        assert_eq!(refused(&db, &mut s, sql), "42501", "{sql}");
    }
    // a rule on a table it made in its own world, not held to the tenant, is its own
    ok(&db, &mut s, "create rule quiet as on insert to mine do instead nothing");
}

#[test]
fn a_rule_action_is_dml_or_notify_and_runs_as_the_tables_owner() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    // anything but SELECT, INSERT, UPDATE, DELETE and NOTIFY is Postgres's syntax error
    ok(&db, &mut admin, "create table t (id int primary key); create table audit (id int)");
    for sql in [
        "create rule z as on insert to t do also alter role low superuser",
        "create rule z as on insert to t do also (insert into audit values (1); drop table audit)",
        "create rule z as on insert to t do instead create table x (a int)",
    ] {
        assert_eq!(refused(&db, &mut admin, sql), "42601", "{sql}");
    }
    ok(&db, &mut admin, "create rule n as on insert to t do also notify t_changed; drop rule n on t");
    // an action runs with the owner's privileges, not the writer's: low may insert into t, not into audit
    ok(
        &db,
        &mut admin,
        "create role alice; create role low login;
         alter table t owner to alice; alter table audit owner to alice;
         grant insert on t to low;
         create rule log as on insert to t do also insert into audit values (new.id)",
    );
    let mut low = role(&db, "low");
    ok(&db, &mut low, "insert into t values (1)");
    assert_eq!(refused(&db, &mut low, "insert into audit values (2)"), "42501");
    assert_eq!(rows(&db, &mut admin, "select count(*) from audit"), [["1"]]);
    // (a rule kept from before with another action is refused as it would run: `run_rule_sql`; no SQL makes one now)
    assert_eq!(rows(&db, &mut admin, "select rolsuper from pg_roles where rolname = 'low'"), [["false"]]);
}

#[test]
fn the_row_api_needs_the_grants_the_same_sql_needs() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(
        &db,
        &mut admin,
        "create table orders (id int primary key, total int, note text);
         create role bot;
         create agent bot with (can = 'read,fork,write');
         create agent free with (can = 'read,fork,write')",
    );
    let cols = |c: &[&str]| c.iter().map(|s| s.to_string()).collect::<Vec<_>>();
    let code = |agent: &str, op: &str, c: &[&str]| {
        grants_refuse(&db, agent, MAIN, op, "orders", &cols(c)).err().map(|e| e.code)
    };
    // no grants: nothing
    assert_eq!(code("bot", "get", &[]), Some("42501"));
    assert_eq!(code("bot", "find", &[]), Some("42501"));
    assert_eq!(code("bot", "put", &["id", "total"]), Some("42501"));
    assert_eq!(code("bot", "delete", &[]), Some("42501"));
    // SELECT of some columns isn't a read of the whole row
    ok(&db, &mut admin, "grant select (id, total) on orders to bot");
    assert_eq!(code("bot", "get", &[]), Some("42501"));
    ok(&db, &mut admin, "grant select on orders to bot; grant insert (id, total), update (id, total) on orders to bot");
    assert_eq!(code("bot", "get", &[]), None);
    assert_eq!(code("bot", "put", &["id", "total"]), None);
    assert_eq!(code("bot", "put", &["id", "note"]), Some("42501"), "a column it may not write");
    assert_eq!(code("bot", "delete", &[]), Some("42501"));
    ok(&db, &mut admin, "grant delete on orders to bot");
    assert_eq!(code("bot", "delete", &[]), None);
    // an agent that is no role is held by its capabilities alone, as its SQL is
    assert_eq!(code("free", "get", &[]), None);
    assert_eq!(code("free", "put", &["note"]), None);
}

#[test]
fn a_foreign_key_may_not_test_masked_or_other_tenants_values() {
    let db = Db::new();
    run(
        &db,
        MAIN,
        "create table customers (id int primary key, ssn text unique, name text);
         insert into customers values (1, '123-45-6789', 'ann');
         alter table customers alter column ssn set masked;
         create table leads (id int primary key, org_id int not null, name text);
         insert into leads values (1, 42, 'acme'), (2, 7, 'globex');
         create agent run42 with (can = 'read,fork,write_own', tenant = 'org_id = 42')",
        &[],
    )
    .unwrap();
    db.create_agent("bot", &AgentSpec { can: Some(vec![Can::Read, Can::Fork, Can::WriteOwn]), ..Default::default() })
        .unwrap();
    let mut bot = agent("bot");
    ok(&db, &mut bot, "create world w; use world w");
    for sql in [
        "create table probe (s text references customers (ssn))",
        "create table probe (s text, foreign key (s) references customers (ssn))",
    ] {
        assert_eq!(refused(&db, &mut bot, sql), "42501", "{sql}");
    }
    ok(&db, &mut bot, "create table probe (s text, c int references customers)");
    assert_eq!(refused(&db, &mut bot, "alter table probe add foreign key (s) references customers (ssn)"), "42501");
    assert_eq!(refused(&db, &mut bot, "alter table probe add column s2 text references customers (ssn)"), "42501");
    // a tenant agent: no foreign key to a table held to the tenant (other tenants' keys are in it)
    let mut s = agent("run42");
    ok(&db, &mut s, "create world t; use world t; create table mine (id int primary key, lead int)");
    assert_eq!(refused(&db, &mut s, "create table probe (lead int references leads (id))"), "42501");
    assert_eq!(refused(&db, &mut s, "alter table mine add foreign key (lead) references leads (id)"), "42501");
}

#[test]
fn what_a_merge_check_finds_reaches_an_agent_values_free() {
    let db = Db::new();
    run(
        &db,
        MAIN,
        "create table customers (id int primary key, ssn text, vip bool);
         insert into customers values (1, '123-45-6789', false);
         alter table customers alter column ssn set masked;
         create merge check no_vip on tables (customers) as select ssn from customers where vip",
        &[],
    )
    .unwrap();
    db.create_agent(
        "bot",
        &AgentSpec {
            can: Some(vec![Can::Read, Can::Fork, Can::WriteOwn, Can::WriteMain, Can::MergeOwn]),
            ..Default::default()
        },
    )
    .unwrap();
    let mut bot = agent("bot");
    ok(&db, &mut bot, "create world w; use world w; update customers set vip = true where id = 1; use world main");
    let e = bot.run(&db, "merge world w", &[]).unwrap_err();
    assert!(e.message.contains("breaks merge check no_vip"), "{}", e.message);
    assert!(!e.message.contains("123-45-6789"), "the check read the masked value as it is: {}", e.message);
    assert!(e.message.contains("finds 1 row (not shown"), "how many, not what: {}", e.message);
    // a person merging (no agent) is told what the check found
    let mut person = Session::new(MAIN);
    let e = person.run(&db, "merge world w", &[]).unwrap_err();
    assert!(e.message.contains("123-45-6789"), "{}", e.message);
}

/// A rule's action runs with the table owner's privileges, but `current_user` in it (and in its condition) is still
/// the role that wrote the table, as in Postgres (Codex P2 on #493).
#[test]
fn a_rule_action_names_the_writer_as_current_user() {
    let (db, mut admin) = (Db::new(), Session::new(MAIN));
    ok(
        &db,
        &mut admin,
        "create table t (id int primary key); create table who_wrote (id int, writer text, chosen text);
         create role alice; create role low login; create role other login;
         alter table t owner to alice; alter table who_wrote owner to alice;
         grant insert on t to low, other;
         create rule log as on insert to t do also insert into who_wrote values (new.id, current_user, null);
         create rule mine as on insert to t where current_user = 'low' do also
           insert into who_wrote values (new.id, current_role, 'low only')",
    );
    let mut low = role(&db, "low");
    ok(&db, &mut low, "insert into t values (1)");
    let mut other = role(&db, "other");
    ok(&db, &mut other, "insert into t values (2)");
    assert_eq!(
        rows(&db, &mut admin, "select id, writer, coalesce(chosen, '-') from who_wrote order by id, chosen nulls first"),
        [["1", "low", "-"], ["1", "low", "low only"], ["2", "other", "-"]]
    );
    // the privileges are still the owner's: low may not write who_wrote itself
    assert_eq!(refused(&db, &mut low, "insert into who_wrote values (9, 'x', null)"), "42501");
}
