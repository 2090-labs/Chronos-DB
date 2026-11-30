//! Merges, reviews and memory, as an agent may not bend them (the 2026-11-30 bug hunt): an approved partial merge
//! merges only the part held (H3); a dry run into another world reads that world only if the agent may (H4); MCP
//! `branches` and `merge_policies` list only what the agent may see (M6); `check_reads` stays on while a policy of
//! the world checks reads (M7); memories are the acting agent's own (M8); and operation ids are per agent and per
//! world (Low).

use chronos::sql::{Session, run};
use chronos::{AgentSpec, Can, Db, MAIN, MergeOptions};
use serde_json::{Value, json};

fn agent(db: &Db, name: &str, can: &[Can], policy: Option<&str>) -> Session {
    let spec = AgentSpec { can: Some(can.to_vec()), policy: policy.map(String::from), ..Default::default() };
    db.create_agent(name, &spec).unwrap();
    let mut s = Session::new(MAIN);
    s.agent = Some(name.into());
    s
}

fn one(db: &Db, world: &str, sql: &str) -> String {
    run(db, world, sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).pop().unwrap().rows[0][0].to_text()
}

const WRITER: [Can; 5] = [Can::Read, Can::Fork, Can::WriteOwn, Can::WriteMain, Can::MergeOwn];
/// An agent that reads main and its own worlds only (no `read`).
const OWN: [Can; 5] = [Can::ReadMain, Can::ReadOwn, Can::Fork, Can::WriteOwn, Can::MergeOwn];

/// H3: a merge of one table held for review, once approved, merges that table: not the world's deletes elsewhere,
/// which the policy never judged.
#[test]
fn an_approved_partial_merge_merges_only_the_part_held() {
    let db = Db::new();
    run(
        &db,
        MAIN,
        "create table notes (id int primary key, body text);
         create table customers (id int primary key);
         insert into notes values (1, 'a');
         insert into customers select g from generate_series(1, 20) g;
         create merge policy careful with (review_every = true, reviewer = 'critic', person_only = 'none')",
        &[],
    )
    .unwrap();
    let mut bot = agent(&db, "bot", &WRITER, Some("careful"));
    let mut critic = agent(&db, "critic", &[Can::Read], None);
    bot.run(
        &db,
        "create world w; use world w; update notes set body = 'b' where id = 1; delete from customers; use world main",
        &[],
    )
    .unwrap();
    assert!(bot.run(&db, "merge world w only tables (notes)", &[]).is_err(), "held");
    assert_eq!(db.reviews().len(), 1);
    critic.run(&db, "review world w approve reason 'one note'", &[]).unwrap();
    assert_eq!(one(&db, MAIN, "select body from notes where id = 1"), "b", "the part held merged");
    assert_eq!(one(&db, MAIN, "select count(*) from customers"), "20", "the deletes it wasn't asked to merge stay out");
    assert!(db.world("w").is_ok(), "the world stays open with the rest");
}

/// H4: a dry run into another agent's world shows that world's rows (`theirs`): refused to an agent that may not
/// see them, as a two-world DIFF is.
#[test]
fn a_dry_run_into_another_world_needs_to_see_it() {
    let db = Db::new();
    run(&db, MAIN, "create table customers (id int primary key, ssn text); insert into customers values (1, '111')", &[])
        .unwrap();
    let mut alice = agent(&db, "alice", &WRITER, None);
    alice.run(&db, "create world a_task; use world a_task; update customers set ssn = '999' where id = 1", &[]).unwrap();
    let mut bob = agent(&db, "bob", &OWN, None);
    bob.run(&db, "create world mine; use world mine; update customers set ssn = ssn; use world main", &[]).unwrap();
    bob.run(&db, "merge world mine dry run", &[]).unwrap(); // its own world's, into its parent: as before
    let e = bob.run(&db, "merge world mine into a_task dry run", &[]).unwrap_err();
    assert_eq!(e.code, "42501", "{}", e.message);
    assert!(!e.message.contains("999"), "{}", e.message);
}

/// A tools/call line for `chronos mcp`.
fn call(id: u32, name: &str, args: &str) -> String {
    format!(r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{args}}}}}"#)
}

/// Runs `chronos mcp <dir> <flags>` over a script of JSON-RPC lines (stdio, no network); returns its replies.
fn mcp(dir: &std::path::Path, flags: &[&str], script: &[String]) -> Vec<Value> {
    use std::io::Write;
    use std::process::{Command, Stdio};
    let mut c = Command::new(env!("CARGO_BIN_EXE_chronos"))
        .args(["mcp", dir.to_str().unwrap()])
        .args(flags)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    c.stdin.take().unwrap().write_all(script.join("\n").as_bytes()).unwrap();
    let out = String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap();
    out.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
}

/// M6: MCP `branches` lists the worlds the agent may list, and `merge_policies` only its own policy unless it may
/// list every agent's doings.
#[test]
fn mcp_lists_only_what_the_agent_may_see() {
    let dir = std::env::temp_dir().join(format!("chronos-sec-merges-mcp-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    {
        let db = Db::open(&dir).unwrap();
        run(
            &db,
            MAIN,
            "create merge policy p1 with (max_deletes = 0); create merge policy p2 with (max_deletes = 0)",
            &[],
        )
        .unwrap();
        let mut alice = agent(&db, "alice", &WRITER, Some("p1"));
        alice.run(&db, "create world alice_secret", &[]).unwrap();
        let mut bob = agent(&db, "bob", &OWN, Some("p2"));
        bob.run(&db, "create world bob_w", &[]).unwrap();
    }
    let r = mcp(&dir, &["--agent", "bob"], &[call(1, "branches", "{}"), call(2, "merge_policies", "{}")]);
    let text = |i: usize| r[i]["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
    let is_err = |i: usize| r[i]["result"]["isError"].as_bool().unwrap_or(false);
    assert!(!is_err(0) && text(0).contains("bob_w") && text(0).contains("main"), "{}", text(0));
    assert!(!text(0).contains("alice_secret"), "another agent's world: {}", text(0));
    assert!(!is_err(1) && text(1).contains("agent bob keeps to p2"), "{}", text(1));
    assert!(!text(1).contains("agent alice keeps to"), "another agent's policy: {}", text(1));
    std::fs::remove_dir_all(&dir).unwrap();
}

/// M7: an agent with no policy of its own can't turn off `check_reads` on a world whose policy checks reads; a person
/// still can.
#[test]
fn check_reads_stays_on_while_the_worlds_policy_checks_reads() {
    let db = Db::new();
    run(
        &db,
        MAIN,
        "create table accounts (id int primary key, balance int); insert into accounts values (5, 100);
         create merge policy careful with (check_reads = true)",
        &[],
    )
    .unwrap();
    let mut bot = agent(&db, "bot", &WRITER, Some("careful"));
    bot.run(&db, "create world pay; use world pay; select balance from accounts where id = 5; use world main", &[])
        .unwrap();
    // `write` lets it manage any world, but not past the policy the world keeps to
    let mut meddler = agent(&db, "meddler", &[Can::Read, Can::Write], None);
    let e = meddler.run(&db, "alter world pay set (check_reads = false)", &[]).unwrap_err();
    assert_eq!(e.code, "42501", "{}", e.message);
    assert!(e.message.contains("careful"), "{}", e.message);
    run(&db, MAIN, "alter world pay set (check_reads = false)", &[]).unwrap();
}

/// M8: an agent's memory calls are its own: it can't find, read, rewrite or delete another agent's memories by
/// naming that agent's `agent_id`. An admin agent and a person still reach every memory.
#[test]
fn an_agents_memories_are_its_own() {
    use chronos::memory::call as mem;
    let db = Db::new();
    db.create_agent("alice", &AgentSpec::default()).unwrap();
    db.create_agent("bob", &AgentSpec::default()).unwrap();
    db.create_agent("boss", &AgentSpec { can: Some(vec![Can::Admin]), ..Default::default() }).unwrap();
    db.fork(MAIN, "mem").unwrap();
    let id = {
        let _a = chronos::acting_as("alice");
        let r = mem(&db, "mem", "add", &json!({ "user_id": "u1", "content": "alice's private note" })).unwrap();
        r["id"].as_str().unwrap().to_string()
    };
    {
        let _b = chronos::acting_as("bob");
        // its search is filed under its own name, whatever agent_id it gives
        let r = mem(&db, "mem", "search", &json!({ "agent_id": "alice", "query": "private" })).unwrap();
        assert!(!r.to_string().contains(&id), "{r}");
        let r = mem(&db, "mem", "search", &json!({ "scope": { "agent_id": "alice" }, "query": "private" })).unwrap();
        assert!(!r.to_string().contains(&id), "{r}");
        for (op, args) in [
            ("get", json!({ "id": id })),
            ("update", json!({ "id": id, "content": "rewritten" })),
            ("forget", json!({ "id": id, "hard": true })),
            ("history", json!({ "id": id })),
        ] {
            match mem(&db, "mem", op, &args) {
                Err(chronos::Error::Constraint { code, .. }) => assert_eq!(code, "42501", "{op}"),
                other => panic!("{op}: {other:?}"),
            }
        }
    }
    {
        let _a = chronos::acting_as("alice");
        let r = mem(&db, "mem", "get", &json!({ "id": id })).unwrap();
        assert_eq!(r["content"], json!("alice's private note"), "its own: {r}");
    }
    {
        let _admin = chronos::acting_as("boss");
        assert!(!mem(&db, "mem", "get", &json!({ "id": id })).unwrap().is_null());
    }
    assert!(!mem(&db, "mem", "get", &json!({ "id": id })).unwrap().is_null(), "a person");
}

/// Low: operation ids are per agent, and bound to the world (not its name alone): another agent's merge with the
/// same id merges, and a new world under an old name isn't the old merge again.
#[test]
fn operation_ids_are_per_agent_and_per_world() {
    // (on disk: an in-memory database keeps no merge ledger, so no operation ids)
    let dir = std::env::temp_dir().join(format!("chronos-sec-merges-ops-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let db = Db::open(&dir).unwrap();
    db.create_agent("a", &AgentSpec { can: Some(WRITER.to_vec()), ..Default::default() }).unwrap();
    db.create_agent("b", &AgentSpec { can: Some(WRITER.to_vec()), ..Default::default() }).unwrap();
    let o = MergeOptions { operation: Some("op-1".into()), ..Default::default() };
    {
        let _a = chronos::acting_as("a");
        db.as_agent("a").unwrap().fork(MAIN, "wa", serde_json::json!({})).unwrap();
        db.put("wa", "k/1", "1").unwrap();
        assert_eq!(db.merge_with("wa", &o).unwrap(), 1);
    }
    {
        // the same id, taken first by another agent: b's merge still merges
        let _b = chronos::acting_as("b");
        db.as_agent("b").unwrap().fork(MAIN, "wb", serde_json::json!({})).unwrap();
        db.put("wb", "k/2", "2").unwrap();
        assert_eq!(db.merge_with("wb", &o).unwrap(), 1);
    }
    assert_eq!(db.get(MAIN, "k/2").unwrap().as_deref(), Some("2"), "b's row merged");
    // a's own id is still a's: another request by it (another world) is refused, nothing merged
    {
        let _a = chronos::acting_as("a");
        db.as_agent("a").unwrap().fork(MAIN, "wa2", serde_json::json!({})).unwrap();
        db.put("wa2", "k/5", "5").unwrap();
        let e = db.merge_with("wa2", &o).unwrap_err().to_string();
        assert!(e.contains("op-1") && e.contains("already used"), "{e}");
    }
    assert_eq!(db.get(MAIN, "k/5").unwrap(), None);
    // a person's id on a world, then a new world by the same name: another request, refused, not "merged"
    let p = MergeOptions { operation: Some("op-2".into()), ..Default::default() };
    db.fork(MAIN, "w").unwrap();
    db.put("w", "k/3", "3").unwrap();
    assert_eq!(db.merge_with("w", &p).unwrap(), 1);
    db.fork(MAIN, "w").unwrap();
    db.put("w", "k/4", "4").unwrap();
    let e = db.merge_with("w", &p).unwrap_err().to_string();
    assert!(e.contains("op-2") && e.contains("already used"), "{e}");
    assert_eq!(db.get(MAIN, "k/4").unwrap(), None);
    drop(db);
    let _ = std::fs::remove_dir_all(&dir);
}

