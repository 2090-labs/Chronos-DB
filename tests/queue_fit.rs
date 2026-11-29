//! What a pg-boss app leans on, over the wire, many connections at once (docs/designs/qm-fit.md, sections 2-4): a job
//! queue fetched with FOR UPDATE SKIP LOCKED, session advisory locks for leader election, and LISTEN/NOTIFY across a
//! dropped connection.

use crate::common;
use postgres::fallible_iterator::FallibleIterator;
use postgres::{Client, NoTls};
use std::collections::BTreeSet;
use std::process::{Child, Command};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

struct Server(Child, std::path::PathBuf);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

fn start(name: &str) -> (Server, u16) {
    let dir = std::env::temp_dir().join(format!("chronos-queue-fit-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_chronos"));
    cmd.args(["serve", dir.to_str().unwrap()]);
    let s = common::serve(&mut cmd, true);
    (Server(s.child, dir), s.pg)
}

fn connect(port: u16) -> Client {
    Client::connect(&format!("host=127.0.0.1 port={port} user=tester dbname=main"), NoTls).unwrap()
}

/// pg-boss's fetch, as it sends it: the oldest jobs of a queue that are due, locked and skipped by the others, made
/// active and returned.
const FETCH: &str = "with next as (
       select id from job
       where name = $1 and state < 'active' and start_after < now()
       order by priority desc, created_on, id
       limit $2
       for update skip locked
     )
     update job j set state = 'active', started_on = now(), retry_count = case when started_on is not null then retry_count + 1 else retry_count end
     from next where j.id = next.id
     returning j.id";

/// Eight workers, each on its own connection, fetch and complete jobs from one queue until it is empty: every job
/// is taken once, by one worker, and none is left or lost.
#[test]
fn a_skip_locked_queue_hands_each_job_to_one_worker() {
    let (_server, port) = start("skip-locked");
    let mut c = connect(port);
    c.batch_execute(
        "create type job_state as enum ('created', 'retry', 'active', 'completed', 'cancelled', 'failed');
         create table job (
           id int primary key, name text not null, priority int not null default 0, data jsonb,
           state job_state not null default 'created', retry_count int not null default 0,
           start_after timestamptz not null default now() - interval '1 second',
           started_on timestamptz, completed_on timestamptz, created_on timestamptz not null default now());
         create index job_fetch on job (name, start_after) include (priority, created_on, id) where state < 'active';
         insert into job (id, name, priority, data) select g, 'turn', g % 3, jsonb_build_object('n', g) from generate_series(1, 400) g;
         insert into job (id, name) select g, 'other' from generate_series(401, 420) g;",
    )
    .unwrap();
    let taken = Arc::new(Mutex::new(Vec::new()));
    let started = Instant::now();
    let workers: Vec<_> = (0..8)
        .map(|_| {
            let taken = taken.clone();
            std::thread::spawn(move || {
                let mut c = connect(port);
                let fetch = c.prepare(FETCH).unwrap();
                loop {
                    let rows = c.query(&fetch, &[&"turn", &5i64]).unwrap();
                    if rows.is_empty() {
                        break;
                    }
                    let ids: Vec<i32> = rows.iter().map(|r| r.get(0)).collect();
                    c.execute("update job set state = 'completed', completed_on = now() where id = any($1)", &[&ids])
                        .unwrap();
                    taken.lock().unwrap().extend(ids);
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let elapsed = started.elapsed();
    let taken = taken.lock().unwrap();
    let unique: BTreeSet<i32> = taken.iter().copied().collect();
    assert_eq!(unique.len(), taken.len(), "a job was taken twice");
    assert_eq!(unique, (1..=400).collect::<BTreeSet<i32>>(), "every 'turn' job, and no other");
    let left: i64 =
        c.query_one("select count(*) from job where name = 'turn' and state <> 'completed'", &[]).unwrap().get(0);
    assert_eq!(left, 0);
    let other: i64 =
        c.query_one("select count(*) from job where name = 'other' and state = 'created'", &[]).unwrap().get(0);
    assert_eq!(other, 20, "another queue's jobs are untouched");
    eprintln!("400 jobs by 8 workers in {elapsed:?}");
}

/// A worker holding a job's row lock in an open transaction: the others skip that row and take the rest; when it
/// rolls back, the job is there again for the next fetch.
#[test]
fn a_job_locked_by_an_open_transaction_is_skipped_and_comes_back_on_rollback() {
    let (_server, port) = start("skip-held");
    let mut c = connect(port);
    c.batch_execute(
        "create table job (id int primary key, state text not null default 'created');
         insert into job select g from generate_series(1, 3) g;",
    )
    .unwrap();
    let mut holder = connect(port);
    let mut tx = holder.transaction().unwrap();
    let held: i32 = tx
        .query_one("select id from job where state = 'created' order by id limit 1 for update skip locked", &[])
        .unwrap()
        .get(0);
    assert_eq!(held, 1);
    let mut other = connect(port);
    let got: Vec<i32> = other
        .query("select id from job where state = 'created' order by id for update skip locked", &[])
        .unwrap()
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(got, [2, 3]);
    tx.rollback().unwrap();
    let again: i32 = other
        .query_one("select id from job where state = 'created' order by id limit 1 for update skip locked", &[])
        .unwrap()
        .get(0);
    assert_eq!(again, 1);
}

/// Leader election by a session advisory lock: one connection holds it; the others' pg_try_advisory_lock is false
/// until the leader's connection goes, when one of them takes it.
#[test]
fn a_session_advisory_lock_is_let_go_when_its_connection_closes() {
    let (_server, port) = start("advisory-session");
    let key = "select hashtextextended('qm-leader', 0)";
    let mut leader = connect(port);
    let k: i64 = leader.query_one(key, &[]).unwrap().get(0);
    assert!(leader.query_one("select pg_try_advisory_lock($1)", &[&k]).unwrap().get::<_, bool>(0));
    // (held past its transaction: a session lock)
    leader.batch_execute("begin; select 1; commit").unwrap();
    let mut follower = connect(port);
    assert!(!follower.query_one("select pg_try_advisory_lock($1)", &[&k]).unwrap().get::<_, bool>(0));
    // its own: taken again, counted twice, let go twice
    assert!(leader.query_one("select pg_try_advisory_lock($1)", &[&k]).unwrap().get::<_, bool>(0));
    assert!(leader.query_one("select pg_advisory_unlock($1)", &[&k]).unwrap().get::<_, bool>(0));
    assert!(!follower.query_one("select pg_try_advisory_lock($1)", &[&k]).unwrap().get::<_, bool>(0));
    drop(leader);
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        if follower.query_one("select pg_try_advisory_lock($1)", &[&k]).unwrap().get::<_, bool>(0) {
            break;
        }
        assert!(Instant::now() < deadline, "the closed connection's lock was never let go");
        std::thread::sleep(Duration::from_millis(50));
    }
    // a blocking pg_advisory_lock waits for it, then has it
    let waiter = std::thread::spawn(move || {
        let mut w = connect(port);
        let t = Instant::now();
        w.query_one("select pg_advisory_lock($1)", &[&k]).unwrap();
        t.elapsed()
    });
    std::thread::sleep(Duration::from_millis(300));
    follower.batch_execute("select pg_advisory_unlock_all()").unwrap();
    let waited = waiter.join().unwrap();
    assert!(waited >= Duration::from_millis(250), "it waited for the holder ({waited:?})");
}

/// pg_advisory_xact_lock serializes two transactions on one key (QM's per-session item writes): the second waits for
/// the first's commit and then reads what it wrote.
#[test]
fn a_transaction_advisory_lock_serializes_writers_over_the_wire() {
    let (_server, port) = start("advisory-xact");
    let mut c = connect(port);
    c.batch_execute("create table seqs (session text primary key, n int not null); insert into seqs values ('s', 0)")
        .unwrap();
    let workers: Vec<_> = (0..6)
        .map(|_| {
            std::thread::spawn(move || {
                let mut c = connect(port);
                for _ in 0..10 {
                    let mut tx = c.transaction().unwrap();
                    tx.execute("select pg_advisory_xact_lock(hashtextextended($1, 0))", &[&"s"]).unwrap();
                    let n: i32 = tx.query_one("select n from seqs where session = 's'", &[]).unwrap().get(0);
                    tx.execute("update seqs set n = $1 where session = 's'", &[&(n + 1)]).unwrap();
                    tx.commit().unwrap();
                }
            })
        })
        .collect();
    for w in workers {
        w.join().unwrap();
    }
    let n: i32 = c.query_one("select n from seqs", &[]).unwrap().get(0);
    assert_eq!(n, 60, "no lost update");
}

/// A listener's connection drops: what is sent meanwhile isn't kept for it (as in Postgres); listening again on a new
/// connection, it gets the next ones, and a NOTIFY in a transaction rolled back never comes.
#[test]
fn listen_notify_across_a_dropped_connection() {
    let (_server, port) = start("notify-reconnect");
    let mut sender = connect(port);
    let mut listener = connect(port);
    listener.batch_execute("listen turns").unwrap();
    sender.batch_execute("notify turns, 'one'").unwrap();
    let got = |l: &mut Client| -> Vec<String> {
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut out = vec![];
        while Instant::now() < deadline {
            let mut n = l.notifications();
            let mut it = n.timeout_iter(Duration::from_millis(200));
            while let Ok(Some(m)) = it.next() {
                out.push(m.payload().to_string());
            }
            if !out.is_empty() {
                break;
            }
        }
        out
    };
    assert_eq!(got(&mut listener), ["one"]);
    drop(listener);
    sender.batch_execute("notify turns, 'while away'").unwrap();
    let mut back = connect(port);
    back.batch_execute("listen turns").unwrap();
    sender.batch_execute("begin; notify turns, 'rolled back'; rollback").unwrap();
    sender.batch_execute("begin; notify turns, 'two'; commit").unwrap();
    sender.batch_execute("select pg_notify('turns', 'three')").unwrap();
    let mut seen = got(&mut back);
    if seen.len() < 2 {
        seen.extend(got(&mut back));
    }
    assert_eq!(seen, ["two", "three"]);
}
