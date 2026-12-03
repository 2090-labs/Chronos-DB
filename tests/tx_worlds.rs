//! A transaction that switches worlds (SWITCH WORLD, or SET chronos.world, inside it): it keeps a fork of each world
//! it reaches, its statements run on the fork of the world it is in, and COMMIT lands what it did in every one of
//! them at once, or in none (`Core::merge_all`): a refusal of any one (a conflict, a key it put off) merges nothing,
//! and a crash part way through the commit's log records replays all of them or none. ROLLBACK drops them all, and
//! a savepoint spans every world.

use chronos::sql::Session;
use chronos::{AgentSpec, Can, Db, MAIN, Resolve};
use std::path::PathBuf;
use std::process::Command;

fn run(db: &Db, s: &mut Session, q: &str) -> chronos::sql::Output {
    s.run(db, q, &[]).unwrap_or_else(|e| panic!("{q}: {e:?}")).pop().unwrap()
}

/// The ids in `t` as world `w` has them now, in order, as "1,2".
fn ids(db: &Db, w: &str) -> String {
    let mut s = Session::new(w);
    let o = run(db, &mut s, "select coalesce(string_agg(id::text, ',' order by id), '') from t");
    o.rows[0][0].to_text()
}

/// A table `t` in main, and worlds w1 and w2 forked from it.
fn setup(db: &Db) {
    let mut s = Session::new(MAIN);
    run(db, &mut s, "create table t (id int primary key, v text)");
    run(db, &mut s, "create world w1");
    run(db, &mut s, "create world w2");
}

#[test]
fn commit_lands_every_world_it_wrote() {
    let db = Db::new();
    setup(&db);
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin");
    run(&db, &mut s, "insert into t values (1, 'in w1')");
    assert_eq!(run(&db, &mut s, "switch world w2").tag, "SWITCH WORLD");
    assert_eq!(s.branch, "w2");
    // w2's fork has none of w1's row, and its own
    run(&db, &mut s, "insert into t values (2, 'in w2')");
    assert_eq!(run(&db, &mut s, "select count(*) from t").rows[0][0].to_text(), "1");
    // back in w1: its own row still there, on the same fork
    run(&db, &mut s, "switch world w1");
    assert_eq!(run(&db, &mut s, "select id from t").rows[0][0].to_text(), "1");
    run(&db, &mut s, "insert into t values (3, 'in w1')");
    run(&db, &mut s, "set chronos.world = 'w2'"); // (SET is SWITCH WORLD by another name)
    assert_eq!(s.branch, "w2");
    // nothing shows outside until COMMIT
    assert_eq!((ids(&db, "w1"), ids(&db, "w2")), (String::new(), String::new()));
    run(&db, &mut s, "commit");
    assert_eq!(ids(&db, "w1"), "1,3");
    assert_eq!(ids(&db, "w2"), "2");
    assert_eq!(ids(&db, MAIN), "", "main has none of it");
    assert_eq!(s.branch, "w2", "a SWITCH WORLD inside it lasts past COMMIT, as a SET does");
    // no transaction fork is left behind
    assert!(!db.worlds().iter().any(|w| w.name.starts_with("_tx_")), "{:?}", db.worlds());
}

#[test]
fn rollback_lands_none_and_goes_back_to_the_world_it_began_in() {
    let db = Db::new();
    setup(&db);
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin; insert into t values (1, 'x'); switch world w2; insert into t values (2, 'y')");
    run(&db, &mut s, "rollback");
    assert_eq!((ids(&db, "w1"), ids(&db, "w2")), (String::new(), String::new()));
    assert_eq!(s.branch, "w1", "a ROLLBACK undoes the SWITCH WORLD with the rest");
    assert!(!db.worlds().iter().any(|w| w.name.starts_with("_tx_")));
    // a failed transaction, ended by COMMIT (which rolls back): the same
    run(&db, &mut s, "begin; insert into t values (1, 'x'); switch world w2");
    assert!(s.run(&db, "insert into t values (2, 'y'), (2, 'z')", &[]).is_err());
    assert_eq!(run(&db, &mut s, "commit").tag, "ROLLBACK");
    assert_eq!((ids(&db, "w1"), ids(&db, "w2")), (String::new(), String::new()));
    assert_eq!(s.branch, "w1");
}

#[test]
fn a_conflict_in_one_world_merges_none() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    run(&db, &mut s, "create table t (id int primary key, v text); insert into t values (1, 'a')");
    run(&db, &mut s, "create world w1; create world w2");
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin; insert into t values (2, 'mine')");
    run(&db, &mut s, "switch world w2; update t set v = 'mine' where id = 1");
    run(&db, &mut s, "switch world w1"); // (it commits from w1: w2 is the world it left)
    // meanwhile another change to that row lands in w2, by a merge (which takes no row locks)
    db.fork("w2", "w3").unwrap();
    run(&db, &mut Session::new("w3"), "update t set v = 'theirs' where id = 1");
    db.merge("w3", Resolve::Fail).unwrap();
    let e = s.run(&db, "commit", &[]).unwrap_err();
    assert_eq!(e.code, "40001", "{}", e.message);
    assert_eq!(ids(&db, "w1"), "1", "w1's insert didn't land either");
    let v = run(&db, &mut Session::new("w2"), "select v from t where id = 1").rows[0][0].to_text();
    assert_eq!(v, "theirs");
    assert_eq!(s.branch, "w1");
    assert!(!db.worlds().iter().any(|w| w.name.starts_with("_tx_")));

    // a key put off until COMMIT that doesn't hold in the world it left: none lands either
    let mut m = Session::new(MAIN);
    run(&db, &mut m, "create table p (id int primary key)");
    run(&db, &mut m, "create table c (id int primary key, p int references p deferrable initially deferred)");
    run(&db, &mut m, "create world w4; create world w5");
    let mut s = Session::new("w4");
    run(&db, &mut s, "begin; insert into t values (5, 'ok'); switch world w5; insert into c values (1, 99)");
    run(&db, &mut s, "switch world w4");
    let e = s.run(&db, "commit", &[]).unwrap_err();
    assert_eq!(e.code, "23503", "{}", e.message);
    assert_eq!(ids(&db, "w4"), "1");
    let n = run(&db, &mut Session::new("w5"), "select count(*) from c").rows[0][0].to_text();
    assert_eq!(n, "0");
}

#[test]
fn savepoints_span_every_world() {
    let db = Db::new();
    setup(&db);
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin; insert into t values (1, 'w1')");
    run(&db, &mut s, "savepoint a");
    run(&db, &mut s, "switch world w2; insert into t values (2, 'w2')"); // w2 reached after a
    run(&db, &mut s, "switch world w1; insert into t values (3, 'w1')");
    run(&db, &mut s, "switch world w2");
    // back to a: in both worlds, and in the world it was in then
    run(&db, &mut s, "rollback to a");
    assert_eq!(s.branch, "w1");
    assert_eq!(run(&db, &mut s, "select count(*) from t").rows[0][0].to_text(), "1");
    run(&db, &mut s, "switch world w2");
    assert_eq!(run(&db, &mut s, "select count(*) from t").rows[0][0].to_text(), "0");
    // a savepoint released keeps what came after it, in each world
    run(&db, &mut s, "insert into t values (4, 'w2'); savepoint b; insert into t values (5, 'w2')");
    run(&db, &mut s, "switch world w1; insert into t values (6, 'w1'); release b");
    // a savepoint made in w1, rolled back to from w2
    run(&db, &mut s, "savepoint c; insert into t values (7, 'w1'); switch world w2; insert into t values (8, 'w2')");
    run(&db, &mut s, "rollback to c");
    assert_eq!(s.branch, "w1");
    run(&db, &mut s, "release c; commit");
    assert_eq!(ids(&db, "w1"), "1,6");
    assert_eq!(ids(&db, "w2"), "4,5");
    assert!(!db.worlds().iter().any(|w| w.name.starts_with("_tx_")));
}

#[test]
fn set_local_world_after_a_query_moves_the_transaction() {
    let db = Db::new();
    setup(&db);
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin; insert into t values (1, 'w1'); set local chronos.world = 'w2'");
    assert_eq!(s.branch, "w2");
    run(&db, &mut s, "insert into t values (2, 'w2'); commit");
    assert_eq!((ids(&db, "w1"), ids(&db, "w2")), ("1".into(), "2".into()));
    assert_eq!(s.branch, "w1", "SET LOCAL: back in its own world at COMMIT");
}

/// ROLLBACK TO a savepoint made after SET LOCAL chronos.world undoes a SWITCH WORLD since, and with it the SWITCH's
/// clearing of where COMMIT goes back to: the session ends in its own world, not the SET LOCAL's (a pooled connection
/// handed back in the wrong world, before). A savepoint made before the SET LOCAL undoes the SET LOCAL too.
#[test]
fn rollback_to_keeps_where_commit_goes_back_to() {
    let db = Db::new();
    setup(&db);
    run(&db, &mut Session::new(MAIN), "create world w3");
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin; set local chronos.world = 'w2'; savepoint a; switch world w3");
    assert_eq!(s.branch, "w3");
    run(&db, &mut s, "insert into t values (3, 'w3'); rollback to a");
    assert_eq!(s.branch, "w2", "back in the world the savepoint was made in");
    run(&db, &mut s, "insert into t values (2, 'w2'); commit");
    assert_eq!(s.branch, "w1", "COMMIT goes back to the session's own world, as the SET LOCAL said");
    assert_eq!((ids(&db, "w2"), ids(&db, "w3")), ("2".into(), String::new()));

    // a savepoint before the SET LOCAL: ROLLBACK TO undoes it, and COMMIT leaves the session where it was
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin; insert into t values (1, 'w1'); savepoint b; set local chronos.world = 'w2'");
    assert_eq!(s.branch, "w2");
    run(&db, &mut s, "switch world w3; rollback to b");
    assert_eq!(s.branch, "w1");
    run(&db, &mut s, "commit");
    assert_eq!(s.branch, "w1");
    assert_eq!(ids(&db, "w1"), "1");

    // a SWITCH WORLD that stays (no ROLLBACK TO past it) still outlasts the SET LOCAL
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin; set local chronos.world = 'w2'; savepoint c; switch world w3; release c; commit");
    assert_eq!(s.branch, "w3");
}

#[test]
fn an_agent_switches_only_to_worlds_it_may_change() {
    let db = Db::new();
    setup(&db);
    db.create_agent("bot", &AgentSpec { can: Some(vec![Can::Read, Can::Write]), ..Default::default() }).unwrap();
    let mut s = Session::new("w1");
    s.agent = Some("bot".into());
    run(&db, &mut s, "begin; insert into t values (1, 'bot')");
    run(&db, &mut s, "switch world w2"); // it may change any world but main
    let e = s.run(&db, "switch world main", &[]).unwrap_err();
    assert_eq!(e.code, "42501", "{}", e.message);
    run(&db, &mut s, "rollback");
    // a READ ONLY transaction changes nothing: a world it may read will do
    run(&db, &mut s, "begin read only; switch world main");
    assert_eq!(run(&db, &mut s, "select count(*) from t").rows[0][0].to_text(), "0");
    run(&db, &mut s, "commit");
    assert_eq!(s.branch, MAIN);

    // an agent that may only read: no world to change
    db.create_agent("reader", &AgentSpec { can: Some(vec![Can::Read]), ..Default::default() }).unwrap();
    let mut r = Session::new("w1");
    r.agent = Some("reader".into());
    // (a transaction that may write is refused it from its BEGIN, as before)
    assert_eq!(r.run(&db, "begin", &[]).unwrap_err().code, "42501");
    run(&db, &mut r, "begin read only; set local chronos.world = 'w2'; select count(*) from t; commit");
    assert_eq!(r.branch, "w1");
}

/// UNDO AGENT of a transaction that committed in two worlds puts back its rows in each of them: the commit's merges
/// replay together, once the last is read, and the undo measures each world across all of them, not around its own
/// merge alone, which showed no change in every world but the last (Codex's finding on #490).
#[test]
fn undo_agent_puts_back_a_commit_of_several_worlds_in_each() {
    let dir = tmp("undo-agent");
    let db = Db::open(&dir).unwrap();
    setup(&db);
    let mut p = Session::new("w1");
    run(&db, &mut p, "insert into t values (9, 'person')");
    db.create_agent("bot", &AgentSpec { can: Some(vec![Can::Read, Can::Write]), ..Default::default() }).unwrap();
    std::thread::sleep(std::time::Duration::from_millis(5));
    let since = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    std::thread::sleep(std::time::Duration::from_millis(5));
    let mut s = Session::new("w1");
    s.agent = Some("bot".into());
    run(&db, &mut s, "begin; insert into t values (1, 'bot'); update t set v = 'bot' where id = 9");
    run(&db, &mut s, "switch world w2; insert into t values (2, 'bot'); commit");
    assert_eq!((ids(&db, "w1"), ids(&db, "w2")), ("1,9".into(), "2".into()));
    for w in ["w1", "w2"] {
        let u = db.undo_agent("bot", w, since, false).unwrap();
        assert_eq!((u.rows, u.skipped), (if w == "w1" { 2 } else { 1 }, 0), "{w}");
    }
    assert_eq!((ids(&db, "w1"), ids(&db, "w2")), ("9".into(), String::new()));
    let mut p = Session::new("w1");
    assert_eq!(run(&db, &mut p, "select v from t where id = 9").rows[0][0].to_text(), "person");
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

const CHILD: &str = "CHRONOS_TX_WORLDS_CHILD";

fn tmp(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("chronos-tx-worlds-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&d);
    d
}

fn copy_dir(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for e in std::fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        if e.file_type().unwrap().is_dir() {
            copy_dir(&e.path(), &to.join(e.file_name()));
        } else {
            std::fs::copy(e.path(), to.join(e.file_name())).unwrap();
        }
    }
}

/// The child of `a_crash_during_the_commit_lands_every_world_or_none` (a no-op otherwise): one transaction writes
/// main and w1, and commits.
#[test]
fn child() {
    let Ok(dir) = std::env::var(CHILD) else { return };
    let db = Db::open(&dir).unwrap();
    let mut s = Session::new(MAIN);
    run(&db, &mut s, "begin; insert into t values (1, 'main'); switch world w1; insert into t values (2, 'w1')");
    run(&db, &mut s, "commit");
}

/// At every crash point (a debug build's CHRONOS_CRASH_AT, see `disk::crash_point`: there is one between each of a
/// commit's log records) the folder opens with both worlds' rows or neither's.
#[test]
fn a_crash_during_the_commit_lands_every_world_or_none() {
    let (base, dir) = (tmp("base"), tmp("crash"));
    {
        let db = Db::open(&base).unwrap();
        let mut s = Session::new(MAIN);
        run(&db, &mut s, "create table t (id int primary key, v text); create world w1");
        db.checkpoint().unwrap();
    }
    let exe = std::env::current_exe().unwrap();
    let mut at = 1;
    loop {
        let _ = std::fs::remove_dir_all(&dir);
        copy_dir(&base, &dir);
        let out = Command::new(&exe)
            .args(["--exact", test_name!("child").as_str(), "--nocapture", "--test-threads=1"])
            .env(CHILD, &dir)
            .env("CHRONOS_CRASH_AT", at.to_string())
            .output()
            .unwrap();
        let db = Db::open(&dir).unwrap_or_else(|e| panic!("crash point {at}: {e}"));
        let got = (ids(&db, MAIN), ids(&db, "w1"));
        let none = (String::new(), String::new());
        assert!(got == none || got == ("1".into(), "2".into()), "crash point {at}: main and w1 have {got:?}");
        if out.status.success() {
            assert_eq!(got, ("1".into(), "2".into()), "it finished, so both landed");
            break;
        }
        drop(db);
        at += 1;
        assert!(at < 200, "the child never finished");
    }
    let _ = std::fs::remove_dir_all(&base);
    let _ = std::fs::remove_dir_all(&dir);
}

/// A savepoint made in one world keeps each world's deferred unique checks as they were: a ROLLBACK TO it from
/// another world brings back that world's, not those of the world it was made in (Codex's finding on #490).
#[test]
fn rollback_to_a_savepoint_made_in_another_world_keeps_this_worlds_deferred_unique_checks() {
    let db = Db::new();
    let mut s = Session::new(MAIN);
    run(&db, &mut s, "create table u (id int primary key, code int unique deferrable initially deferred)");
    run(&db, &mut s, "create world w1");
    run(&db, &mut s, "create world w2");
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin");
    run(&db, &mut s, "insert into u values (1, 7), (2, 7)");
    run(&db, &mut s, "switch world w2");
    run(&db, &mut s, "savepoint a");
    run(&db, &mut s, "switch world w1");
    run(&db, &mut s, "rollback to a");
    // both rows came before the savepoint: they stay, and so does the check they need
    let e = s.run(&db, "commit", &[]).unwrap_err();
    assert_eq!(e.code, "23505", "{}", e.message);
    let mut r = Session::new("w1");
    assert_eq!(run(&db, &mut r, "select count(*) from u").rows[0][0].to_text(), "0", "nothing of it landed");
}

/// Write skew across worlds: each SERIALIZABLE transaction reads one world and writes the other. Each world's fork it
/// only read is checked with its writes, so the second COMMIT is 40001 (Codex's finding on #490).
#[test]
fn serializable_write_skew_across_worlds_is_refused() {
    let db = Db::new();
    setup(&db);
    for w in ["w1", "w2"] {
        let mut s = Session::new(w);
        run(&db, &mut s, "insert into t values (1, 'on')");
    }
    let (mut a, mut b) = (Session::new("w1"), Session::new("w2"));
    for s in [&mut a, &mut b] {
        run(&db, s, "begin isolation level serializable");
        assert_eq!(run(&db, s, "select v from t where id = 1").rows[0][0].to_text(), "on");
    }
    // each, having read its own world, turns the other world's off
    run(&db, &mut a, "switch world w2");
    run(&db, &mut a, "update t set v = 'off' where id = 1");
    run(&db, &mut b, "switch world w1");
    run(&db, &mut b, "update t set v = 'off' where id = 1");
    run(&db, &mut a, "commit");
    let e = b.run(&db, "commit", &[]).unwrap_err();
    assert_eq!(e.code, "40001", "{}", e.message);
    assert_eq!((ids_v(&db, "w1"), ids_v(&db, "w2")), ("on".to_string(), "off".to_string()));
}

fn ids_v(db: &Db, w: &str) -> String {
    let mut s = Session::new(w);
    run(db, &mut s, "select v from t where id = 1").rows[0][0].to_text()
}

/// A SERIALIZABLE transaction that only reads, but in two worlds, reached at different times: it read w1 before
/// another transaction changed both worlds at once, and w2 after. No order of the two explains what it saw, so its
/// COMMIT is 40001 (Codex's finding on #490).
#[test]
fn a_serializable_reader_of_two_worlds_that_saw_half_a_commit_is_refused() {
    let db = Db::new();
    setup(&db);
    for w in ["w1", "w2"] {
        let mut s = Session::new(w);
        run(&db, &mut s, "insert into t values (1, 'old')");
    }
    let mut r = Session::new("w1");
    run(&db, &mut r, "begin isolation level serializable read only");
    assert_eq!(run(&db, &mut r, "select v from t where id = 1").rows[0][0].to_text(), "old");
    let mut w = Session::new("w1");
    run(&db, &mut w, "begin");
    run(&db, &mut w, "update t set v = 'new' where id = 1");
    run(&db, &mut w, "switch world w2");
    run(&db, &mut w, "update t set v = 'new' where id = 1");
    run(&db, &mut w, "commit");
    run(&db, &mut r, "switch world w2");
    assert_eq!(run(&db, &mut r, "select v from t where id = 1").rows[0][0].to_text(), "new");
    let e = r.run(&db, "commit", &[]).unwrap_err();
    assert_eq!(e.code, "40001", "{}", e.message);
}

/// A SERIALIZABLE transaction that first reaches a world under an open savepoint reads it through the savepoint's
/// fork: what it reads there is still checked at COMMIT (Codex's finding on #490).
#[test]
fn serializable_reads_under_a_savepoint_in_a_world_reached_later_are_checked() {
    let db = Db::new();
    setup(&db);
    for w in ["w1", "w2"] {
        let mut s = Session::new(w);
        run(&db, &mut s, "insert into t values (1, 'on')");
    }
    let mut a = Session::new("w1");
    run(&db, &mut a, "begin isolation level serializable");
    run(&db, &mut a, "savepoint s");
    run(&db, &mut a, "switch world w2");
    assert_eq!(run(&db, &mut a, "select v from t where id = 1").rows[0][0].to_text(), "on");
    // another changes what it read in w2
    let mut b = Session::new("w2");
    run(&db, &mut b, "update t set v = 'off' where id = 1");
    run(&db, &mut a, "switch world w1");
    run(&db, &mut a, "update t set v = 'off' where id = 1");
    let e = a.run(&db, "commit", &[]).unwrap_err();
    assert_eq!(e.code, "40001", "{}", e.message);
}

/// A NOTIFY goes to the listeners of the world it was sent in, wherever the transaction is at COMMIT; the same one
/// sent in two worlds reaches both, folded only within each.
#[test]
fn a_notify_reaches_the_world_it_was_sent_in() {
    let db = Db::new();
    setup(&db);
    let (mut l1, mut l2) = (Session::new("w1"), Session::new("w2"));
    run(&db, &mut l1, "listen c");
    run(&db, &mut l2, "listen c");
    let mut s = Session::new("w1");
    run(&db, &mut s, "begin");
    run(&db, &mut s, "notify c, 'x'");
    run(&db, &mut s, "switch world w2");
    run(&db, &mut s, "notify c, 'x'");
    run(&db, &mut s, "select pg_notify('c', 'y')");
    run(&db, &mut s, "notify c, 'y'");
    run(&db, &mut s, "commit");
    let heard = |l: &Session| l.inbox.take().into_iter().map(|n| n.payload).collect::<Vec<_>>();
    assert_eq!(heard(&l1), ["x"]);
    assert_eq!(heard(&l2), ["x", "y"]);
}

/// A deferred constraint trigger of a world the transaction left fires at COMMIT there, its nextval counting that
/// world's sequence (one only it has), not looked up in the world COMMIT runs in.
#[test]
fn a_deferred_trigger_of_a_world_left_counts_its_own_sequences() {
    let db = Db::new();
    setup(&db);
    let mut w2 = Session::new("w2");
    run(
        &db,
        &mut w2,
        "create sequence s2 start 7;
         create table log (n bigint);
         create function logged() returns trigger language plpgsql as $$
         begin insert into log values (nextval('s2')); return null; end $$;
         create constraint trigger t_logged after insert on t deferrable initially deferred
           for each row execute function logged()",
    );
    let mut s = Session::new("w2");
    run(&db, &mut s, "begin");
    run(&db, &mut s, "insert into t values (1, 'in w2')");
    run(&db, &mut s, "switch world w1");
    run(&db, &mut s, "insert into t values (2, 'in w1')");
    run(&db, &mut s, "commit");
    assert_eq!(ids(&db, "w2"), "1");
    assert_eq!(ids(&db, "w1"), "2");
    let o = run(&db, &mut w2, "select n from log");
    assert_eq!(o.rows.iter().map(|r| r[0].to_text()).collect::<Vec<_>>(), ["7"]);
}

/// A deferred constraint trigger that calls nextval at COMMIT, in a one-world transaction: COMMIT lands the rows and
/// the trigger's. Its nextval used to ask for values to be reserved and the statement run again, and the run again
/// found the transaction ended and landed nothing, saying COMMIT.
#[test]
fn a_deferred_trigger_calling_nextval_at_commit_keeps_the_transaction() {
    let db = Db::new();
    setup(&db);
    let mut s = Session::new("w1");
    run(
        &db,
        &mut s,
        "create sequence s1 start 5;
         create table log (n bigint);
         create function logged() returns trigger language plpgsql as $$
         begin insert into log values (nextval('s1')); return null; end $$;
         create constraint trigger t_logged after insert on t deferrable initially deferred
           for each row execute function logged()",
    );
    run(&db, &mut s, "begin");
    run(&db, &mut s, "insert into t values (1, 'a'), (2, 'b')");
    run(&db, &mut s, "commit");
    assert_eq!(ids(&db, "w1"), "1,2");
    let o = run(&db, &mut s, "select string_agg(n::text, ',' order by n) from log");
    assert_eq!(o.rows[0][0].to_text(), "5,6");
}
