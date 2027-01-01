//! Live worlds beside a real Postgres, through `chronos serve --follow` as it runs: what is committed there reaches a
//! live world within a second or so, the world's own changes stay, a row both changed is a conflict no merge gets past
//! unsettled, and nothing is written to Postgres but by a merge. CHRONOS_TEST_PG is a URL to a server where tests may
//! create databases, with `wal_level = logical`; skipped without it.

use serde_json::{Value as Json, json};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const ADMIN: &str = "live-worlds-test-admin-token-0123456789";
/// The most a change may take to be read in a live world, commit to read. (A follow looks 5 times a second.)
const LAG: Duration = Duration::from_secs(2);
/// And after Postgres was out of reach: a follow that fails is tried again within 5 s.
const LAG_BACK: Duration = Duration::from_secs(10);

fn client(url: &str) -> postgres::Client {
    postgres::Client::connect(url, postgres::NoTls).unwrap()
}

fn text(c: &mut postgres::Client, sql: &str) -> String {
    let rows = c.simple_query(sql).unwrap_or_else(|e| panic!("{sql}: {e}"));
    let row = rows.iter().find_map(|m| match m {
        postgres::SimpleQueryMessage::Row(r) => Some(r.get(0).unwrap_or("NULL").to_string()),
        _ => None,
    });
    row.unwrap_or_default()
}

/// How long until `sql` reads `want` in `c`, asked every 10 ms for at most `most`.
fn until(c: &mut postgres::Client, sql: &str, want: &str, most: Duration) -> Duration {
    let began = Instant::now();
    loop {
        let got = text(c, sql);
        if got == want {
            return began.elapsed();
        }
        assert!(began.elapsed() < most, "after {most:?} `{sql}` still reads {got:?}, not {want:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

struct Shop {
    admin_url: String,
    name: String,
    dir: std::path::PathBuf,
    /// production, as its app writes it
    pg: postgres::Client,
    server: Option<Child>,
    http: u16,
    pgport: u16,
}

impl Shop {
    fn new(tag: &str, tables: &str) -> Option<Shop> {
        let Ok(admin_url) = std::env::var("CHRONOS_TEST_PG") else {
            eprintln!("skipped: set CHRONOS_TEST_PG to a Postgres URL");
            return None;
        };
        let mut admin = client(&admin_url);
        if text(&mut admin, "show wal_level") != "logical" {
            eprintln!("skipped: the test Postgres's wal_level isn't logical");
            return None;
        }
        let name = format!("chronos_live_{tag}_{}", std::process::id());
        admin.batch_execute(&format!("drop database if exists {name}")).unwrap();
        admin.batch_execute(&format!("create database {name}")).unwrap();
        let mut pg = client(&format!("{}/{name}", admin_url.rsplit_once('/').unwrap().0));
        pg.batch_execute(tables).unwrap();
        let dir = std::env::temp_dir().join(format!("chronos-attach-live-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut s = Shop { admin_url, name, dir, pg, server: None, http: 0, pgport: 0 };
        let out = s.chronos(&["attach"]).args(["--tables", "orders"]).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
        s.serve();
        Some(s)
    }

    /// `chronos <first> <the folder>`, its source this database.
    fn chronos(&self, first: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_chronos"));
        c.args(first).arg(&self.dir);
        c.env("CHRONOS_SOURCE_URL", format!("{}/{}", self.admin_url.rsplit_once('/').unwrap().0, self.name));
        c
    }

    fn serve(&mut self) {
        let free = || TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        (self.http, self.pgport) = (free(), free());
        let log = std::fs::File::create(self.dir.with_extension("log")).unwrap();
        let child = self
            .chronos(&["serve"])
            .args(["--listen", &format!("127.0.0.1:{}", self.http), "--pg", &format!("127.0.0.1:{}", self.pgport)])
            .arg("--follow")
            .env("CHRONOS_ADMIN_TOKEN", ADMIN)
            .stdout(Stdio::null())
            .stderr(log)
            .spawn()
            .unwrap();
        self.server = Some(child);
        let began = Instant::now();
        while TcpStream::connect(("127.0.0.1", self.pgport)).is_err() {
            assert!(began.elapsed() < Duration::from_secs(20), "the server didn't start: {}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.dir.with_extension("log")).unwrap_or_default()
    }

    /// World `w` as an app connects to it.
    fn world(&self, w: &str) -> postgres::Client {
        client(&format!("postgres://chronos:{ADMIN}@127.0.0.1:{}/{w}", self.pgport))
    }

    /// Until the server has followed Postgres once, seen in live world `w`'s status: the first follow makes the slot, for
    /// which Postgres waits for every transaction open on the server, other tests' too. How long that took.
    fn following(&self, w: &str) -> Duration {
        let began = Instant::now();
        while self.live(w)["source"]["read_at"].is_null() {
            assert!(began.elapsed() < Duration::from_secs(60), "never followed: {}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
        began.elapsed()
    }

    /// Live world `w`'s status over HTTP, once its state is `state`.
    fn status(&self, w: &str, state: &str) -> Json {
        let began = Instant::now();
        loop {
            let s = self.live(w);
            if s["state"] == state {
                return s;
            }
            assert!(began.elapsed() < LAG_BACK, "not {state}: {s}\n{}", self.log());
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    fn live(&self, w: &str) -> Json {
        let body = json!({ "branch": w }).to_string();
        let mut s = TcpStream::connect(("127.0.0.1", self.http)).unwrap();
        write!(
            s,
            "POST /v1/live HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {ADMIN}\r\nContent-Type: application/json\r\n\
             Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        let mut out = String::new();
        s.read_to_string(&mut out).unwrap();
        serde_json::from_str(out.split_once("\r\n\r\n").unwrap().1).unwrap_or_else(|e| panic!("{e}: {out}"))
    }

    /// Merges written to Postgres so far (attaching leaves a row there too, saying which database it is).
    fn merges(&mut self) -> String {
        text(&mut self.pg, "select count(*) from chronos.merges where id not like 'attach:%'")
    }
}

impl Drop for Shop {
    fn drop(&mut self) {
        if let Some(mut c) = self.server.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
        let mut admin = client(&self.admin_url);
        let _ = admin.batch_execute(&format!("alter database {} allow_connections true", self.name));
        let slots = format!(
            "select pg_terminate_backend(active_pid) from pg_replication_slots where database = '{0}' and active;
             select pg_drop_replication_slot(slot_name) from pg_replication_slots where database = '{0}'",
            self.name
        );
        let _ = admin.batch_execute(&slots);
        let _ = admin.batch_execute(&format!("drop database if exists {} with (force)", self.name));
        let _ = std::fs::remove_dir_all(&self.dir);
        let _ = std::fs::remove_file(self.dir.with_extension("log"));
    }
}

const ORDERS: &str = "create table orders (id int primary key, item text, qty int);
                      insert into orders select g, 'item ' || g, g from generate_series(1, 200) g";

/// Inserts, updates and deletes committed in production, one at a time: each one's time from its commit to a client of
/// the live world reading it.
#[test]
fn production_reaches_a_live_world_within_a_second_or_so() {
    let Some(mut s) = Shop::new("lag", ORDERS) else { return };
    s.world("main").batch_execute("create world staging with (live = true)").unwrap();
    let mut w = s.world("staging");
    w.batch_execute("update orders set qty = 1000 where id = 1; insert into orders values (9000, 'staging only', 1)")
        .unwrap();
    s.status("staging", "current");
    let mut lags: Vec<Duration> = vec![];
    for i in 0..45 {
        let (change, read, want) = match i % 3 {
            0 => (
                format!("insert into orders values ({}, 'new', {i})", 500 + i),
                format!("select qty from orders where id = {}", 500 + i),
                i.to_string(),
            ),
            1 => (
                format!("update orders set qty = {} where id = {}", 7000 + i, 10 + i),
                format!("select qty from orders where id = {}", 10 + i),
                (7000 + i).to_string(),
            ),
            _ => (
                format!("delete from orders where id = {}", 100 + i),
                format!("select count(*) from orders where id = {}", 100 + i),
                "0".to_string(),
            ),
        };
        s.pg.batch_execute(&change).unwrap();
        lags.push(until(&mut w, &read, &want, LAG));
        // (not in step with the follow's own ticks)
        std::thread::sleep(Duration::from_millis(37 * (i % 5) as u64));
    }
    lags.sort();
    let ms = |d: Duration| d.as_millis();
    eprintln!(
        "LAG commit to read in the live world, {} changes: median {} ms, p95 {} ms, most {} ms",
        lags.len(),
        ms(lags[lags.len() / 2]),
        ms(lags[lags.len() * 95 / 100]),
        ms(*lags.last().unwrap())
    );
    // a bigger transaction, whole
    s.pg.batch_execute("insert into orders select g, 'bulk', g from generate_series(10001, 15000) g").unwrap();
    let took = until(&mut w, "select count(*) from orders where item = 'bulk'", "5000", LAG_BACK);
    eprintln!("LAG 5,000 rows inserted in one transaction: {} ms", ms(took));
    // its own are as it made them; production has neither, and no merge ran
    assert_eq!(
        text(&mut w, "select string_agg(id || ' ' || qty, ',' order by id) from orders where id in (1, 9000)"),
        "1 1000,9000 1"
    );
    assert_eq!(text(&mut s.pg, "select qty from orders where id = 1"), "1");
    assert_eq!(text(&mut s.pg, "select count(*) from orders where id = 9000"), "0");
    assert_eq!(s.merges(), "0");
    let st = s.status("staging", "current");
    assert_eq!(st["conflict_count"], 0, "{st}");
    assert!(st["source"]["read_at"].as_u64().is_some() && st["source"]["error"].is_null(), "{st}");
}

#[test]
fn a_conflict_is_flagged_and_production_is_written_only_as_settled() {
    let Some(mut s) = Shop::new("conflict", ORDERS) else { return };
    let mut main = s.world("main");
    main.batch_execute("create world staging with (live = true)").unwrap();
    let mut w = s.world("staging");
    w.batch_execute("update orders set qty = 1000 where id = 1; update orders set qty = 2000 where id = 2; delete from orders where id = 3")
        .unwrap();
    s.pg.batch_execute(
        "update orders set qty = 77 where id = 1; update orders set qty = 88 where id = 3; update orders set qty = 44 where id = 4",
    )
    .unwrap();
    // row 4 comes in past the conflicts, which stay as the world has them, flagged
    until(&mut w, "select qty from orders where id = 4", "44", LAG);
    let st = s.status("staging", "current");
    let keys: Vec<&str> = st["conflicts"].as_array().unwrap().iter().map(|c| c["key"].as_str().unwrap()).collect();
    assert_eq!(keys, ["orders/1", "orders/3"], "{st}");
    let c = &st["conflicts"][0];
    assert_eq!((&c["base"]["qty"], &c["ours"]["qty"], &c["theirs"]["qty"]), (&json!(1), &json!(1000), &json!(77)));
    assert_eq!(st["conflicts"][1]["ours"], Json::Null, "deleted here: {st}");
    assert_eq!(text(&mut w, "select qty from orders where id = 1"), "1000");
    // unsettled: refused, nothing written
    let e = main.batch_execute("merge world staging").unwrap_err();
    assert_eq!(e.code().unwrap().code(), "40001", "{e}");
    assert_eq!(text(&mut s.pg, "select string_agg(qty::text, ',' order by id) from orders where id < 5"), "77,2,88,44");
    assert_eq!(s.merges(), "0");
    // settled, then merged: only that is written
    main.batch_execute("rebase world staging resolve ('orders/1' = ours, 'orders/3' = theirs)").unwrap();
    assert_eq!(s.status("staging", "current")["conflict_count"], 0);
    assert_eq!(s.merges(), "0", "settling writes nothing there");
    main.batch_execute("merge world staging").unwrap();
    assert_eq!(
        text(&mut s.pg, "select string_agg(qty::text, ',' order by id) from orders where id < 5"),
        "1000,2000,88,44"
    );
    assert_eq!(s.merges(), "1");
}

#[test]
fn a_migration_in_production_comes_into_a_live_world() {
    let Some(mut s) = Shop::new("schema", ORDERS) else { return };
    let mut main = s.world("main");
    main.batch_execute("create world staging with (live = true)").unwrap();
    let setup = s.following("staging");
    let mut w = s.world("staging");
    w.batch_execute("update orders set qty = 1000 where id = 1; insert into orders values (9000, 'mine', 1)").unwrap();
    s.pg.batch_execute(
        "alter table orders add column note text; update orders set note = 'n' || id;
         alter table orders rename column item to product;
         alter table orders alter column qty type bigint;
         update orders set qty = 5000000000 where id = 2",
    )
    .unwrap();
    let took = until(
        &mut w,
        "select count(*) from information_schema.columns where table_name = 'orders' and column_name = 'product'",
        "1",
        LAG,
    );
    eprintln!("LAG of a migration: {} ms (the first follow: {} ms)", took.as_millis(), setup.as_millis());
    until(&mut w, "select qty from orders where id = 2", "5000000000", LAG);
    let st = s.status("staging", "current");
    assert_eq!(st["conflict_count"], 0, "{st}");
    let row = "select product || ' ' || qty || ' ' || coalesce(note, '-') from orders where id = ";
    assert_eq!(text(&mut w, &format!("{row}1")), "item 1 1000 n1");
    assert_eq!(text(&mut w, &format!("{row}9000")), "mine 1 -");
    s.pg.batch_execute("alter table orders drop column note; insert into orders values (600, 'after', 6)").unwrap();
    until(&mut w, "select qty from orders where id = 600", "6", LAG);
    assert!(w.simple_query("select note from orders").is_err());
    // what it changed merges in the new shape
    main.batch_execute("merge world staging").unwrap();
    assert_eq!(text(&mut s.pg, "select product || ' ' || qty from orders where id = 1"), "item 1 1000");
    assert_eq!(text(&mut s.pg, "select product || ' ' || qty from orders where id = 9000"), "mine 1");
    assert_eq!(text(&mut s.pg, "select qty from orders where id = 2"), "5000000000");
}

/// A staging database beside production: an app's migrations run in it, production's changes go on coming in under them,
/// the same migration then run in production is taken as one, and nothing of it is ever written there.
#[test]
fn migrations_run_in_a_sandbox_and_never_reach_production() {
    let Some(mut s) = Shop::new("migrate", ORDERS) else { return };
    let mut main = s.world("main");
    main.batch_execute("create world staging with (sandbox = true, live = true); create world plain").unwrap();
    let mut w = s.world("staging");
    // as a migration tool sends it: a lock, its own table, everything in one transaction
    let mut tx = w.transaction().unwrap();
    tx.batch_execute(
        "select pg_advisory_xact_lock(72707369);
         create table if not exists schema_migrations (version text primary key, at timestamptz not null default now());
         create type order_state as enum ('new', 'paid');
         alter table orders add column note text, add column state order_state not null default 'new';
         update orders set note = 'n' || id;
         create index orders_note on orders (note);
         create table refunds (id bigserial primary key, order_id int not null references orders (id), cents int check (cents > 0));
         insert into refunds (order_id, cents) values (1, 500);
         insert into schema_migrations (version) values ('001')",
    )
    .unwrap();
    tx.commit().unwrap();
    // one that fails leaves nothing
    let mut tx = w.transaction().unwrap();
    tx.batch_execute("alter table orders add column bad int").unwrap();
    assert!(tx.batch_execute("alter table orders add column bad int").is_err());
    tx.rollback().unwrap();
    assert!(w.simple_query("select bad from orders").is_err());

    // production goes on, to the rows the migration filled too
    s.pg.batch_execute("update orders set qty = 77 where id = 2; insert into orders values (500, 'new', 5); delete from orders where id = 9")
        .unwrap();
    let took = until(&mut w, "select qty || note || state from orders where id = 2", "77n2new", LAG);
    eprintln!("LAG after a migration of the table: {} ms", took.as_millis());
    until(&mut w, "select count(*) from orders where id = 9", "0", LAG);
    assert_eq!(text(&mut w, "select state from orders where id = 500"), "new");
    assert_eq!(s.status("staging", "current")["conflict_count"], 0);

    // nothing of it is production's, or may be
    let shape = "select string_agg(column_name, ',' order by ordinal_position) from information_schema.columns where table_name = 'orders'";
    assert_eq!(text(&mut s.pg, shape), "id,item,qty");
    assert_eq!(text(&mut s.pg, "select count(*) from pg_class where relname in ('refunds', 'schema_migrations')"), "0");
    for sql in ["merge world staging", "merge world staging into plain", "merge world staging only tables (refunds)"] {
        let e = main.batch_execute(sql).unwrap_err();
        assert!(e.as_db_error().is_some_and(|e| e.message().contains("never merges")), "{sql}: {e:?}");
    }
    // and any other world keeps production's shape
    assert!(s.world("plain").batch_execute("alter table orders add column x int").is_err());
    assert!(main.batch_execute("create table x (id int)").is_err());

    // the first half of the migration, now in production: the column both have is one, and the rest stays
    w.batch_execute("update orders set qty = 1000 where id = 3").unwrap();
    s.pg.batch_execute("alter table orders add column note text; update orders set note = 'p' where id = 500").unwrap();
    s.pg.batch_execute("update orders set qty = 78 where id = 2; insert into orders values (501, 'later', 6, 'q')")
        .unwrap();
    let row = "select qty || note || state from orders where id = ";
    until(&mut w, &format!("{row}501"), "6qnew", LAG);
    until(&mut w, &format!("{row}2"), "78n2new", LAG);
    assert_eq!(text(&mut w, &format!("{row}500")), "5pnew");
    assert_eq!(text(&mut w, &format!("{row}3")), "1000n3new");
    assert_eq!(text(&mut w, "select count(*) from orders where note = 'q'"), "1", "found by the index made here");
    let st = s.status("staging", "current");
    assert_eq!(st["conflict_count"], 0, "{st}");
    assert_eq!(s.merges(), "0");
}

/// Postgres out of reach for a while, then the server killed: what was committed meanwhile comes in after, none of it
/// lost, and the world's own changes and conflicts are as they were.
#[test]
fn nothing_is_missed_through_a_lost_connection_or_a_killed_server() {
    let Some(mut s) = Shop::new("reconnect", ORDERS) else { return };
    s.world("main").batch_execute("create world staging with (live = true, durable = true)").unwrap();
    let mut w = s.world("staging");
    w.batch_execute("update orders set qty = 1000 where id = 1; update orders set qty = 2000 where id = 2").unwrap();
    s.pg.batch_execute("update orders set qty = 77 where id = 2").unwrap();
    s.pg.batch_execute("insert into orders values (500, 'before', 1)").unwrap();
    until(&mut w, "select count(*) from orders where id = 500", "1", LAG);

    // Chronos's connections cut, and no new one let in; the app's own goes on
    let mut admin = client(&s.admin_url);
    admin.batch_execute(&format!("alter database {} allow_connections false", s.name)).unwrap();
    let cut = format!(
        "select count(pg_terminate_backend(pid)) from pg_stat_activity where datname = '{}' and application_name like 'chronos%'",
        s.name
    );
    assert_ne!(text(&mut admin, &cut), "0", "it was connected");
    s.pg.batch_execute(
        "insert into orders values (501, 'meanwhile', 2); update orders set qty = 33 where id = 3; delete from orders where id = 4",
    )
    .unwrap();
    let began = Instant::now();
    while s.live("staging")["source"]["error"].is_null() {
        assert!(began.elapsed() < LAG_BACK, "its status says it can't read Postgres");
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(text(&mut w, "select count(*) from orders where id = 501"), "0", "the world is there, as it was");
    admin.batch_execute(&format!("alter database {} allow_connections true", s.name)).unwrap();
    let back = until(&mut w, "select count(*) from orders where id = 501", "1", LAG_BACK);
    eprintln!("LAG after the connection could be made again: {} ms", back.as_millis());
    let rest = "select string_agg(id || ' ' || qty, ',' order by id) from orders where id in (1, 2, 3, 4, 500, 501)";
    until(&mut w, rest, "1 1000,2 2000,3 33,500 1,501 2", LAG);

    // killed, no clean close; production goes on
    let mut child = s.server.take().unwrap();
    child.kill().unwrap();
    child.wait().unwrap();
    s.pg.batch_execute("insert into orders values (502, 'while down', 3); update orders set qty = 34 where id = 3")
        .unwrap();
    s.serve();
    let mut w = s.world("staging");
    until(&mut w, "select count(*) from orders where id = 502", "1", LAG_BACK);
    assert_eq!(text(&mut w, rest), "1 1000,2 2000,3 34,500 1,501 2");
    let st = s.status("staging", "current");
    assert_eq!(st["conflicts"][0]["key"], "orders/2", "{st}");
    assert_eq!(st["conflict_count"], 1, "{st}");
    assert_eq!(st["conflicts"][0]["theirs"]["qty"], 77, "{st}");
    assert_eq!(s.merges(), "0");
}
