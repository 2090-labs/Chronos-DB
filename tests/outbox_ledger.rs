//! Where an effect came from and where it went (issues #30 and #31): each effect that lands in main is tied to the
//! merge that brought it and to who let it through, and keeps its delivery state per merge after it's
//! acknowledged; an effect discarded with its world is recorded (channel, payload hash, why), never sent; an effect
//! that turns ambiguous is announced on a channel of its own; a review lists what a world's merge would send.

use chronos::sql::{Output, Session, run};
use chronos::{Db, MAIN};

fn q(db: &Db, w: &str, sql: &str) -> Output {
    run(db, w, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {}", e.message)).pop().unwrap()
}

fn col(o: &Output, name: &str) -> usize {
    o.columns.as_ref().unwrap().iter().position(|(c, _)| c == name).unwrap_or_else(|| panic!("no column {name}"))
}

fn cell(o: &Output, row: usize, name: &str) -> String {
    o.rows[row][col(o, name)].to_text()
}

fn agent(name: &str) -> Session {
    let mut s = Session::new(MAIN);
    s.agent = Some(name.into());
    s
}

#[test]
fn effects_are_traced_to_their_merge_and_kept_when_vetoed() {
    let dir = std::env::temp_dir().join(format!("chronos-outbox-ledger-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open(&dir).unwrap();
    q(&db, MAIN, "create table t (id int primary key)");
    q(&db, MAIN, "create merge policy loose with (max_rows = 100)");
    q(&db, MAIN, "create merge policy strict with (max_rows = 0)");
    let can = "read,fork,write_own,merge_own,write_main";
    q(&db, MAIN, &format!("create agent bot with (can = '{can}', policy = 'loose')"));
    q(&db, MAIN, &format!("create agent careful with (can = '{can}', policy = 'strict')"));

    // merged on its policy's rules: the outbox says from where, and how it was let through
    let mut bot = agent("bot");
    bot.run(
        &db,
        "create world w1; use world w1; insert into t values (1); notify on merge email, 'hi ada'; use world main",
        &[],
    )
    .unwrap();
    assert_eq!(db.world_effects("w1").unwrap().len(), 1, "a review lists what its merge would send");
    bot.run(&db, "merge world w1", &[]).unwrap();
    let o = q(&db, MAIN, "show outbox");
    assert_eq!(o.rows.len(), 1);
    assert_eq!(cell(&o, 0, "merged_from"), "w1");
    assert_eq!(cell(&o, 0, "approved"), "on merge policy loose's rules");
    let id = cell(&o, 0, "id");
    let e = q(&db, MAIN, "show merge w1 effects");
    assert_eq!(
        (cell(&e, 0, "id"), cell(&e, 0, "state"), cell(&e, 0, "merged_by")),
        (id.clone(), "queued".into(), "bot".into())
    );
    // a worker sent it: still there per merge, done
    q(&db, MAIN, &format!("ack outbox '{id}'"));
    assert_eq!(cell(&q(&db, MAIN, "show merge w1 effects"), 0, "state"), "done");

    // held for review, then rejected: recorded as discarded, never sent, its payload only as a hash
    let mut careful = agent("careful");
    careful
        .run(&db, "create world w2; use world w2; insert into t values (2); notify on merge webhook, 'charge 5'; use world main", &[])
        .unwrap();
    assert!(careful.run(&db, "merge world w2", &[]).unwrap_err().message.contains("SHOW REVIEWS"));
    let r = q(&db, MAIN, "show reviews");
    assert_eq!(cell(&r, 0, "effects"), "webhook (1)", "the review shows what approving it would send");
    q(&db, MAIN, "drop world w2");
    let d = q(&db, MAIN, "show outbox discarded");
    assert_eq!(d.rows.len(), 1);
    assert_eq!(
        (cell(&d, 0, "channel"), cell(&d, 0, "world"), cell(&d, 0, "queued_by")),
        ("webhook".into(), "w2".into(), "careful".into())
    );
    assert_eq!(d.rows[0][col(&d, "payload")], chronos::sql::Value::Null, "no payload unless asked");
    // keyed: not the plain SHA-256 of 'charge 5', which anyone could confirm by hashing guesses
    let hmac = cell(&d, 0, "payload_hmac");
    assert!(hmac.len() == 64 && hmac.bytes().all(|b| b.is_ascii_hexdigit()), "{hmac}");
    assert_ne!(hmac, "7a150bcffbb22503cadfd9e774a903658d111910e2e004ab125b3fd419645fb1");
    assert_eq!(d.rows[0][col(&d, "recipient_domains")], chronos::sql::Value::Null, "no addresses in it");
    let why = cell(&d, 0, "why");
    assert!(why.contains("rejected") && why.contains("strict"), "{why}");
    assert!(db.outbox(MAIN).unwrap().is_empty(), "never sent");

    // a person approving a held merge
    careful
        .run(
            &db,
            "create world w3; use world w3; insert into t values (3); notify on merge sms, 'hello'; use world main",
            &[],
        )
        .unwrap();
    assert!(careful.run(&db, "merge world w3", &[]).is_err());
    q(&db, MAIN, "merge world w3");
    let e = q(&db, MAIN, "show merge w3 effects");
    assert_eq!(cell(&e, 0, "approved"), "approved by a person after review (merge policy strict)");
    assert_eq!(e.rows[0][col(&e, "merged_by")], chronos::sql::Value::Null, "a person");

    // payloads kept once asked for
    q(&db, MAIN, "alter system set outbox_keep_payloads = on");
    assert_eq!(q(&db, MAIN, "show outbox_keep_payloads").rows[0][0].to_text(), "on");
    q(&db, MAIN, "create world w4");
    q(&db, "w4", "notify on merge email, 'kept'");
    q(&db, MAIN, "drop world w4");
    let d = q(&db, MAIN, "show outbox discarded since '-1 hour'");
    assert_eq!(d.rows.len(), 2);
    assert_eq!(cell(&d, 1, "payload"), "kept");
    assert!(cell(&d, 1, "why").contains("dropped by a person"), "{}", cell(&d, 1, "why"));

    // where a vetoed email was going: its domains, not its addresses
    q(&db, MAIN, "alter system set outbox_keep_payloads = off");
    q(&db, MAIN, "create world w5");
    q(
        &db,
        "w5",
        r#"notify on merge email, '{"to": "Ada@Example.com", "cc": ["bob@x.org", "eve@example.com."], "body": "charge 5"}'"#,
    );
    q(&db, MAIN, "drop world w5");
    let d = q(&db, MAIN, "show outbox discarded");
    assert_eq!(d.rows.len(), 3);
    assert_eq!(cell(&d, 2, "recipient_domains"), "example.com,x.org");
    assert_eq!(d.rows[2][col(&d, "payload")], chronos::sql::Value::Null);
    let hmac5 = cell(&d, 2, "payload_hmac");
    assert_ne!(hmac5, hmac);

    // the merge outcomes count what each agent had vetoed
    let m = q(&db, MAIN, "show merge outcomes");
    let row = m.rows.iter().position(|r| r[col(&m, "agent")].to_text() == "careful").expect("a row for careful");
    assert_eq!(cell(&m, row, "effects_discarded"), "1");

    // kept across a restart
    drop(db);
    let db = Db::open(&dir).unwrap();
    let d = q(&db, MAIN, "show outbox discarded");
    assert_eq!(d.rows.len(), 3);
    assert_eq!(cell(&d, 0, "payload_hmac"), hmac, "the same key after a restart");
    // the same payload, discarded after the restart, hashes the same: comparable across records
    q(&db, MAIN, "create world w6");
    q(&db, "w6", "notify on merge webhook, 'charge 5'");
    q(&db, MAIN, "drop world w6");
    assert_eq!(cell(&q(&db, MAIN, "show outbox discarded"), 3, "payload_hmac"), hmac);
    assert!(dir.join("outbox.key").exists());
    assert_eq!(cell(&q(&db, MAIN, "show merge w1 effects"), 0, "state"), "done");
    drop(db);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn an_effect_turning_ambiguous_is_announced_once() {
    let db = Db::new();
    let mut ops = Session::new(MAIN);
    ops.run(&db, "listen chronos_outbox_ambiguous", &[]).unwrap();
    q(&db, MAIN, "create world w");
    q(&db, "w", "notify on merge webhook, 'charge 5'");
    q(&db, MAIN, "merge world w");
    q(&db, MAIN, "claim outbox for webhook lease '100 milliseconds'");
    std::thread::sleep(std::time::Duration::from_millis(250)); // the worker died mid-call
    let o = q(&db, MAIN, "show outbox");
    assert_eq!(cell(&o, 0, "state"), "ambiguous");
    let heard = ops.inbox.take();
    assert_eq!(heard.len(), 1, "{heard:?}");
    let p: serde_json::Value = serde_json::from_str(&heard[0].payload).unwrap();
    assert_eq!(
        (p["channel"].as_str(), p["attempt"].as_u64(), p["world"].as_str()),
        (Some("webhook"), Some(1), Some("w"))
    );
    q(&db, MAIN, "show outbox");
    assert!(ops.inbox.take().is_empty(), "said once");
}

/// A folder of its own for a test, gone when the test ends.
struct Dir(std::path::PathBuf);

impl Dir {
    fn new(name: &str) -> Dir {
        let dir = std::env::temp_dir().join(format!("chronos-outbox-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Dir(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// What a claim said of an effect: the world it was queued in, the one whose merge brought it, and who let it through.
type Claimed = (String, String, String);

/// Runs `merges` while a worker claims main's outbox without a pause and acknowledges what it gets, until it has had
/// `n` effects; returns what each claim said.
fn claimed_during(db: &Db, n: usize, merges: impl FnOnce()) -> Vec<Claimed> {
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        let worker = s.spawn(|| {
            let (mut seen, mut last) = (vec![], std::time::Instant::now());
            // (gives up once the merges are done and nothing more comes)
            while seen.len() < n && !(stop.load(std::sync::atomic::Ordering::SeqCst) && last.elapsed().as_secs() >= 5) {
                let o = q(db, MAIN, "claim outbox limit 20 idempotent");
                for r in 0..o.rows.len() {
                    seen.push((cell(&o, r, "world"), cell(&o, r, "merged_from"), cell(&o, r, "approved")));
                    q(db, MAIN, &format!("ack outbox '{}'", cell(&o, r, "id")));
                    last = std::time::Instant::now();
                }
            }
            seen
        });
        merges();
        stop.store(true, std::sync::atomic::Ordering::SeqCst);
        worker.join().unwrap()
    })
}

#[test]
fn an_effect_claimed_as_its_merge_lands_says_which_merge() {
    let dir = Dir::new("race");
    let db = Db::open(&dir.0).unwrap();
    let seen = claimed_during(&db, 60, || {
        for i in 0..60 {
            q(&db, MAIN, &format!("create world w{i}"));
            q(&db, &format!("w{i}"), "notify on merge webhook, 'go'");
            q(&db, MAIN, &format!("merge world w{i}"));
        }
    });
    assert_eq!(seen.len(), 60);
    for (world, from, approved) in &seen {
        assert_eq!((from, approved.as_str()), (world, "merged by a person"), "{seen:?}");
    }
    // and what each merge sent lists its effect once, acknowledged before the merge had written it down or not
    for i in 0..60 {
        let e = q(&db, MAIN, &format!("show merge w{i} effects"));
        assert_eq!((e.rows.len(), cell(&e, 0, "state")), (1, "done".into()), "w{i}");
    }
}

#[test]
fn effects_claimed_as_several_worlds_merge_at_once_say_which_merge() {
    let dir = Dir::new("race-several");
    let db = Db::open(&dir.0).unwrap();
    q(&db, MAIN, "create table t (id int primary key)");
    // several merges at the same time, each world's its own
    let seen = claimed_during(&db, 60, || {
        std::thread::scope(|s| {
            for a in 0..4 {
                let db = &db;
                s.spawn(move || {
                    for i in 0..15 {
                        q(db, MAIN, &format!("create world w{a}_{i}"));
                        q(db, &format!("w{a}_{i}"), "notify on merge webhook, 'go'");
                        q(db, MAIN, &format!("merge world w{a}_{i}"));
                    }
                });
            }
        })
    });
    assert_eq!(seen.len(), 60);
    for (world, from, approved) in &seen {
        assert_eq!((from, approved.as_str()), (world, "merged by a person"), "{seen:?}");
    }
    // several worlds merged as one (CONSOLIDATE): its one merge brought them all
    let seen = claimed_during(&db, 30, || {
        for round in 0..10 {
            for k in 0..3 {
                q(&db, MAIN, &format!("create world c{round}_{k}"));
                q(&db, &format!("c{round}_{k}"), "notify on merge webhook, 'go'");
            }
            q(&db, MAIN, "consolidate main");
        }
    });
    assert_eq!(seen.len(), 30);
    for (world, from, approved) in &seen {
        assert!(world.starts_with('c') && !from.is_empty(), "{seen:?}");
        assert_eq!(approved, "merged by a person", "{seen:?}");
    }
    // a transaction that queues in main and in a world commits both at once: main's came by no merge, and says none;
    // the world's says its merge once it has one
    q(&db, MAIN, "create world both");
    let mut s = Session::new(MAIN);
    s.run(
        &db,
        "begin; insert into t values (1); notify on merge webhook, 'from main'; switch world both; \
         insert into t values (2); notify on merge webhook, 'from both'; commit",
        &[],
    )
    .unwrap();
    let o = q(&db, MAIN, "claim outbox limit 20");
    assert_eq!((o.rows.len(), cell(&o, 0, "payload")), (1, "from main".into()));
    assert_eq!(o.rows[0][col(&o, "merged_from")], chronos::sql::Value::Null);
    let seen = claimed_during(&db, 1, || drop(q(&db, MAIN, "merge world both")));
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].1, "both");
}

#[test]
fn an_effects_origin_outlives_a_crash_before_the_merge_wrote_it_down() {
    let dir = Dir::new("crash");
    let db = Db::open(&dir.0).unwrap();
    q(&db, MAIN, "create world w");
    q(&db, "w", "notify on merge webhook, 'go'");
    q(&db, MAIN, "merge world w");
    drop(db);
    // what a process that stopped between the merge and its record leaves: the merge in the log, no record beside it
    std::fs::remove_file(dir.0.join("outbox.ledger")).unwrap();
    let db = Db::open(&dir.0).unwrap();
    let e = q(&db, MAIN, "show merge w effects");
    assert_eq!((e.rows.len(), cell(&e, 0, "state")), (1, "queued".into()));
    let o = q(&db, MAIN, "claim outbox");
    assert_eq!((cell(&o, 0, "merged_from"), cell(&o, 0, "approved")), ("w".into(), "merged by a person".into()));
    q(&db, MAIN, &format!("ack outbox '{}'", cell(&o, 0, "id")));
    // the entry is gone, where it came from isn't: after another restart too
    assert_eq!(cell(&q(&db, MAIN, "show merge w effects"), 0, "state"), "done");
    drop(db);
    let db = Db::open(&dir.0).unwrap();
    assert_eq!(cell(&q(&db, MAIN, "show merge w effects"), 0, "state"), "done");
}

#[test]
fn a_delayed_effect_says_its_merge_once_it_can_be_claimed() {
    let db = Db::new();
    q(&db, MAIN, "create merge policy later with (effects_delay = '1 second')");
    q(&db, MAIN, "create agent bot with (can = 'read,fork,write_own,merge_own,write_main', policy = 'later')");
    let mut bot = agent("bot");
    bot.run(&db, "create world w; use world w; notify on merge mail, 'hi'; use world main; merge world w", &[])
        .unwrap();
    assert_eq!(cell(&q(&db, MAIN, "show outbox"), 0, "state"), "delayed");
    std::thread::sleep(std::time::Duration::from_millis(1200));
    let o = q(&db, MAIN, "claim outbox");
    assert_eq!(
        (cell(&o, 0, "merged_from"), cell(&o, 0, "approved")),
        ("w".into(), "on merge policy later's rules".into())
    );
    assert_eq!(q(&db, MAIN, "show merge w effects").rows.len(), 1);
}

/// An effect `UNDO MERGE` takes back while its merge policy's `effects_delay` still holds it is never sent:
/// `SHOW MERGE w EFFECTS` says `cancelled`, not `done` as for one a worker acknowledged, and still does after a
/// reopen (Codex P2 on #536).
#[test]
fn a_delayed_effect_taken_back_by_undo_reads_cancelled() {
    let dir = Dir::new("cancelled");
    {
        let db = Db::open(&dir.0).unwrap();
        q(&db, MAIN, "create merge policy later with (effects_delay = '1 hour')");
        q(&db, MAIN, "create agent bot with (can = 'read,fork,write_own,merge_own,write_main', policy = 'later')");
        q(&db, MAIN, "create table t (id int primary key)");
        let mut bot = agent("bot");
        bot.run(
            &db,
            "create world w; use world w; insert into t values (1); notify on merge mail, 'hi'; use world main; \
             merge world w",
            &[],
        )
        .unwrap();
        assert_eq!(cell(&q(&db, MAIN, "show merge w effects"), 0, "state"), "delayed");
        q(&db, MAIN, "undo merge of world w");
        assert_eq!(q(&db, MAIN, "show outbox").rows.len(), 0, "taken back");
        let e = q(&db, MAIN, "show merge w effects");
        assert_eq!(
            (cell(&e, 0, "state"), cell(&e, 0, "approved")),
            ("cancelled".into(), "on merge policy later's rules".into())
        );
    }
    let db = Db::open(&dir.0).unwrap();
    assert_eq!(cell(&q(&db, MAIN, "show merge w effects"), 0, "state"), "cancelled", "after a reopen");
}
