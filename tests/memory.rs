//! Agent memory (`chronos::memory`): scoped add, search (text, vector, both), dedup suggestions, update, forget,
//! profile, per-memory history across worlds, search as of a past time, and SQL's `memory_search`.

use chronos::memory;
use chronos::sql::{self, Value as SqlValue};
use chronos::{Db, MAIN};
use serde_json::{Value, json};

fn call(db: &Db, world: &str, op: &str, a: Value) -> Value {
    memory::call(db, world, op, &a).unwrap_or_else(|e| panic!("{op} {a}: {e}"))
}

fn add(db: &Db, world: &str, a: Value) -> String {
    let r = call(db, world, "add", a);
    assert_eq!(r["written"], json!(true), "{r}");
    r["id"].as_str().unwrap().to_string()
}

fn ids(r: &Value) -> Vec<String> {
    r["memories"].as_array().unwrap().iter().map(|m| m["id"].as_str().unwrap().to_string()).collect()
}

fn contents(r: &Value) -> Vec<String> {
    r["memories"].as_array().unwrap().iter().map(|m| m["content"].as_str().unwrap().to_string()).collect()
}

/// An on-disk database (history and time travel need its log), removed when dropped.
struct Disk(Option<Db>, std::path::PathBuf);
impl Disk {
    fn new(name: &str) -> Disk {
        let dir = std::env::temp_dir().join(format!("chronos-memory-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        Disk(Some(Db::open(&dir).unwrap()), dir)
    }
}
impl std::ops::Deref for Disk {
    type Target = Db;
    fn deref(&self) -> &Db {
        self.0.as_ref().unwrap()
    }
}
impl Drop for Disk {
    fn drop(&mut self) {
        drop(self.0.take());
        let _ = std::fs::remove_dir_all(&self.1);
    }
}

#[test]
fn search_keeps_scopes_apart_and_ranks_by_words() {
    let db = Db::new();
    add(&db, MAIN, json!({"user_id": "u1", "content": "Alice is vegetarian and avoids eggs"}));
    add(&db, MAIN, json!({"user_id": "u1", "content": "Alice prefers window seats on flights"}));
    add(&db, MAIN, json!({"user_id": "u2", "content": "Bob is vegetarian too"}));
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "vegetarian"}));
    assert_eq!(contents(&r), ["Alice is vegetarian and avoids eggs"], "{r}");
    let m = &r["memories"][0];
    assert_eq!(m["signals"]["text_rank"], json!(1), "{m}");
    assert!(m["signals"]["vector_rank"].is_null(), "{m}");
    assert!(m.get("embedding").is_none() && m["scope"]["user_id"] == json!("u1"), "{m}");
    // the scope given inside `scope`
    let r = call(&db, MAIN, "search", json!({"scope": {"user_id": "u1"}, "query": "flights"}));
    assert_eq!(contents(&r), ["Alice prefers window seats on flights"], "{r}");
    // the other user
    let r = call(&db, MAIN, "search", json!({"user_id": "u2", "query": "vegetarian"}));
    assert_eq!(contents(&r), ["Bob is vegetarian too"], "{r}");
    // two scope keys: both must match
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "agent_id": "x", "query": "vegetarian"}));
    assert!(ids(&r).is_empty(), "{r}");
}

#[test]
fn scope_and_query_are_required() {
    let db = Db::new();
    assert!(memory::call(&db, MAIN, "add", &json!({"content": "no scope"})).is_err());
    assert!(memory::call(&db, MAIN, "add", &json!({"user_id": "u1"})).is_err());
    assert!(memory::call(&db, MAIN, "add", &json!({"user_id": "u1", "content": "  "})).is_err());
    assert!(memory::call(&db, MAIN, "add", &json!({"scope": {"team": "x"}, "content": "x"})).is_err());
    assert!(memory::call(&db, MAIN, "search", &json!({"user_id": "u1"})).is_err());
    assert!(memory::call(&db, MAIN, "add", &json!({"user_id": "u1", "content": "x", "importance": 2})).is_err());
    assert!(memory::call(&db, MAIN, "add", &json!({"user_id": "u1", "content": "x", "table": "_sonos_x"})).is_err());
    assert!(memory::call(&db, MAIN, "nope", &json!({})).is_err());
}

#[test]
fn vectors_find_meaning_without_shared_words() {
    let db = Db::new();
    // three directions: food, travel, work
    add(&db, MAIN, json!({"user_id": "u1", "content": "Enjoys Italian food", "vector": [1.0, 0.1, 0.0]}));
    add(&db, MAIN, json!({"user_id": "u1", "content": "Flies to Berlin monthly", "vector": [0.0, 1.0, 0.1]}));
    add(&db, MAIN, json!({"user_id": "u1", "content": "Works night shifts", "vector": [0.1, 0.0, 1.0]}));
    // "likes pasta" shares no word with any memory: only the vector finds it
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "likes pasta", "vector": [0.9, 0.2, 0.0], "k": 1}));
    assert_eq!(contents(&r), ["Enjoys Italian food"], "{r}");
    let s = &r["memories"][0]["signals"];
    assert_eq!(s["vector_rank"], json!(1), "{s}");
    assert!(s["similarity"].as_f64().unwrap() > 0.95, "{s}");
    // words and vector together: the memory good at both comes first
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Berlin", "vector": [0.0, 0.9, 0.2]}));
    assert_eq!(contents(&r)[0], "Flies to Berlin monthly", "{r}");
    let s = &r["memories"][0]["signals"];
    assert!(s["text_rank"] == json!(1) && s["vector_rank"] == json!(1), "{s}");
    // a vector alone
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "vector": [0.0, 0.0, 3.0], "k": 1}));
    assert_eq!(contents(&r), ["Works night shifts"], "{r}");
    let got = call(&db, MAIN, "get", json!({"id": ids(&r)[0], "with_vector": true}));
    assert_eq!(got["dims"], json!(3), "{got}");
    let norm: f64 = got["embedding"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap().powi(2)).sum();
    assert!((norm - 1.0).abs() < 1e-4, "stored normalized: {got}");
}

#[test]
fn add_suggests_update_or_duplicate_and_can_skip() {
    let db = Db::new();
    let old = add(&db, MAIN, json!({"user_id": "u1", "content": "Alice lives in Paris", "vector": [1.0, 0.0, 0.0]}));
    // the same words: a duplicate
    let r = call(&db, MAIN, "add", json!({"user_id": "u1", "content": "alice lives in paris.", "dry_run": true}));
    assert_eq!(r["suggestion"], json!(format!("duplicate:{old}")), "{r}");
    assert_eq!(r["written"], json!(false), "{r}");
    // a near vector: update the old one, the caller's LLM decides
    let r = call(
        &db,
        MAIN,
        "add",
        json!({"user_id": "u1", "content": "Alice moved to Lyon", "vector": [0.97, 0.2, 0.0], "on_conflict": "skip"}),
    );
    assert_eq!(r["suggestion"], json!(format!("update:{old}")), "{r}");
    assert_eq!(r["written"], json!(false), "skip writes nothing: {r}");
    assert_eq!(r["near"][0]["id"], json!(old), "{r}");
    // something else entirely is added
    let r = call(&db, MAIN, "add", json!({"user_id": "u1", "content": "Alice has a cat", "vector": [0.0, 1.0, 0.0]}));
    assert_eq!(r["suggestion"], json!("add"), "{r}");
    assert_eq!(r["written"], json!(true), "{r}");
    // another scope never counts as near
    let r = call(&db, MAIN, "add", json!({"user_id": "u2", "content": "Alice lives in Paris", "dry_run": true}));
    assert_eq!(r["suggestion"], json!("add"), "{r}");
}

#[test]
fn update_forget_and_restore() {
    let db = Db::new();
    let id = add(&db, MAIN, json!({"user_id": "u1", "content": "Alice lives in Paris", "vector": [1.0, 0.0], "tags": ["home"]}));
    let r = call(&db, MAIN, "update", json!({"id": id, "content": "Alice lives in Lyon"}));
    assert_eq!(r["vector_dropped"], json!(true), "new words, no new vector: the old one is dropped: {r}");
    let m = call(&db, MAIN, "get", json!({"id": id}));
    assert_eq!(m["content"], json!("Alice lives in Lyon"), "{m}");
    assert_eq!(m["tags"], json!(["home"]), "{m}");
    assert!(m.get("dims").is_none(), "{m}");
    call(&db, MAIN, "update", json!({"id": id, "vector": [0.0, 1.0], "importance": 0.9}));
    assert_eq!(call(&db, MAIN, "get", json!({"id": id}))["dims"], json!(2));
    // "vector": null is no new vector: new words still drop the old one
    let r = call(&db, MAIN, "update", json!({"id": id, "content": "Alice lives in Nice", "vector": null}));
    assert_eq!(r["vector_dropped"], json!(true), "{r}");
    call(&db, MAIN, "update", json!({"id": id, "content": "Alice lives in Lyon", "vector": [0.0, 1.0]}));

    call(&db, MAIN, "forget", json!({"id": id, "reason": "user asked"}));
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Lyon"}));
    assert!(ids(&r).is_empty(), "forgotten: hidden: {r}");
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Lyon", "include_forgotten": true}));
    assert_eq!(ids(&r), [id.clone()], "{r}");
    assert_eq!(r["memories"][0]["meta"]["reason"], json!("user asked"), "{r}");
    assert!(call(&db, MAIN, "profile", json!({"user_id": "u1"}))["memories"].as_array().unwrap().is_empty());

    call(&db, MAIN, "update", json!({"id": id, "restore": true}));
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Lyon"}));
    assert_eq!(ids(&r), [id.clone()], "{r}");

    let r = call(&db, MAIN, "forget", json!({"id": id, "hard": true}));
    assert_eq!(r["deleted"], json!(true), "{r}");
    assert!(call(&db, MAIN, "get", json!({"id": id})).is_null());
    assert!(memory::call(&db, MAIN, "update", &json!({"id": id, "content": "x"})).is_err());
}

#[test]
fn filters_tags_kind_importance_and_profile_order() {
    let db = Db::new();
    let a = add(&db, MAIN, json!({"agent_id": "bot", "content": "Deploys go through staging first", "kind": "instruction", "tags": ["deploy"], "importance": 0.9}));
    let b = add(&db, MAIN, json!({"agent_id": "bot", "content": "Staging database is chronos-staging", "kind": "fact", "tags": ["deploy", "db"], "importance": 0.4}));
    let c = add(&db, MAIN, json!({"agent_id": "bot", "content": "Staging was slow on Monday", "kind": "event", "importance": 0.1, "entities": ["Monday"]}));
    let q = |extra: Value| {
        let mut a = json!({"agent_id": "bot", "query": "staging"});
        a.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let mut got = ids(&call(&db, MAIN, "search", a));
        got.sort();
        got
    };
    let mut all = vec![a.clone(), b.clone(), c.clone()];
    all.sort();
    assert_eq!(q(json!({})), all);
    assert_eq!(q(json!({"tags": ["deploy", "db"]})), [b.clone()]);
    assert_eq!(q(json!({"kind": "instruction"})), [a.clone()]);
    let mut ab = vec![a.clone(), b.clone()];
    ab.sort();
    assert_eq!(q(json!({"min_importance": 0.3})), ab);
    assert!(q(json!({"since_ms": u64::MAX / 2})).is_empty());
    // a named entity lifts its memory to the top
    let r = call(&db, MAIN, "search", json!({"agent_id": "bot", "query": "staging", "entities": ["monday"], "w_entity": 1.0}));
    assert_eq!(ids(&r)[0], c, "{r}");

    let p = call(&db, MAIN, "profile", json!({"agent_id": "bot"}));
    assert_eq!(ids(&p), [a.clone(), b.clone(), c.clone()], "most important first: {p}");
    assert_eq!(p["total"], json!(3), "{p}");
    let p = call(&db, MAIN, "profile", json!({"agent_id": "bot", "limit": 1, "kind": "fact"}));
    assert_eq!(ids(&p), [b], "{p}");
}

#[test]
fn memory_in_an_agent_world_merges_and_keeps_its_history() {
    let db = Disk::new("history");
    db.fork(MAIN, "membot").unwrap();
    let id = add(&db, "membot", json!({"user_id": "u1", "content": "Alice lives in Paris"}));
    // not in main until it merges
    assert!(call(&db, MAIN, "get", json!({"id": id})).is_null());
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Paris"}));
    assert!(ids(&r).is_empty(), "{r}");
    call(&db, "membot", "update", json!({"id": id, "content": "Alice lives in Lyon"}));
    sql::run(&db, MAIN, "merge world membot", &[]).unwrap();
    let r = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Lyon"}));
    assert_eq!(ids(&r), [id.clone()], "{r}");
    call(&db, MAIN, "forget", json!({"id": id}));

    let h = call(&db, MAIN, "history", json!({"id": id}));
    let v = h["versions"].as_array().unwrap();
    let seen: Vec<(&str, &str)> = v.iter().map(|v| (v["change"].as_str().unwrap(), v["world"].as_str().unwrap())).collect();
    assert_eq!(seen, [("forgotten", MAIN), ("updated", "membot"), ("added", "membot")], "newest first: {h}");
    assert_eq!(v[2]["memory"]["content"], json!("Alice lives in Paris"), "{h}");
    assert_eq!(v[1]["memory"]["content"], json!("Alice lives in Lyon"), "{h}");
    // a world forked from main that changes the memory and never merges: main's history doesn't show it
    db.fork(MAIN, "spy").unwrap();
    call(&db, "spy", "update", json!({"id": id, "content": "Alice's secret address", "restore": true}));
    let h2 = call(&db, MAIN, "history", json!({"id": id}));
    assert_eq!(h2["versions"].as_array().unwrap().len(), 3, "{h2}");
    assert!(!h2.to_string().contains("secret"), "{h2}");
    // its own history has it, after what it was forked with
    let hs = call(&db, "spy", "history", json!({"id": id}));
    assert_eq!(hs["versions"].as_array().unwrap().len(), 4, "{hs}");
    assert_eq!(hs["versions"][0]["world"], json!("spy"), "{hs}");
    db.discard("spy").unwrap();
    assert_eq!(call(&db, MAIN, "history", json!({"id": id}))["versions"].as_array().unwrap().len(), 3);
    // the world by its ID: the same history
    let wid = db.world(MAIN).unwrap().id;
    assert_eq!(call(&db, &wid, "history", json!({"id": id}))["versions"], call(&db, MAIN, "history", json!({"id": id}))["versions"]);
    // limit
    assert_eq!(call(&db, MAIN, "history", json!({"id": id, "limit": 1}))["versions"].as_array().unwrap().len(), 1);
    // a merge that settles the row with its own value: main's history has that value, not the merged world's
    let id2 = add(&db, MAIN, json!({"user_id": "u1", "content": "Alice pays by card"}));
    db.fork(MAIN, "priv").unwrap();
    call(&db, "priv", "update", json!({"id": id2, "content": "Alice's card is 4111 1111"}));
    call(&db, MAIN, "update", json!({"id": id2, "importance": 0.9}));
    let key = format!("{}/{id2}", memory::TABLE);
    let mut clean: Value = serde_json::from_str(&db.get(MAIN, &key).unwrap().unwrap()).unwrap();
    clean["content"] = json!("Alice pays by card (redacted)");
    let mut o = chronos::MergeOptions::default();
    o.picks.insert(key.clone(), chronos::Pick::Row(Some(clean.to_string())));
    db.merge_with("priv", &o).unwrap();
    assert_eq!(call(&db, MAIN, "get", json!({"id": id2}))["content"], json!("Alice pays by card (redacted)"));
    let h3 = call(&db, MAIN, "history", json!({"id": id2}));
    assert!(!h3.to_string().contains("4111"), "{h3}");
    assert_eq!(h3["versions"][0]["memory"]["content"], json!("Alice pays by card (redacted)"), "{h3}");
    // an in-memory database keeps no history
    let mem = Db::new();
    let id = add(&mem, MAIN, json!({"user_id": "u1", "content": "x"}));
    assert!(memory::call(&mem, MAIN, "history", &json!({"id": id})).is_err());
}

#[test]
fn search_as_of_a_time_before_a_forget() {
    let db = Disk::new("as-of");
    let id = add(&db, MAIN, json!({"user_id": "u1", "content": "Alice lives in Paris"}));
    std::thread::sleep(std::time::Duration::from_millis(50));
    let then = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis() as u64;
    std::thread::sleep(std::time::Duration::from_millis(50));
    call(&db, MAIN, "forget", json!({"id": id}));
    let now = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Paris"}));
    assert!(ids(&now).is_empty(), "{now}");
    let past = call(&db, MAIN, "search", json!({"user_id": "u1", "query": "Paris", "as_of": then}));
    assert_eq!(ids(&past), [id.clone()], "{past}");
    assert!(past["world"].as_str().unwrap().starts_with("main@"), "{past}");
    let got = call(&db, MAIN, "get", json!({"id": id, "as_of": then}));
    assert_eq!(got["meta"]["status"], json!("active"), "{got}");
    let p = call(&db, MAIN, "profile", json!({"user_id": "u1", "as_of": then}));
    assert_eq!(ids(&p), [id], "{p}");
    assert!(memory::call(&db, MAIN, "search", &json!({"user_id": "u1", "query": "x", "as_of": "not a time"})).is_err());
}

#[test]
fn sql_memory_search() {
    let db = Db::new();
    let id = add(&db, MAIN, json!({"user_id": "u1", "content": "Alice is vegetarian", "vector": [1.0, 0.0]}));
    add(&db, MAIN, json!({"user_id": "u2", "content": "Bob is vegetarian", "vector": [1.0, 0.0]}));
    let rows = |q: &str| sql::run(&db, MAIN, q, &[]).unwrap_or_else(|e| panic!("{q}: {e:?}")).pop().unwrap().rows;
    let got = rows("select id, content from memory_search('vegetarian', '{\"user_id\": \"u1\"}', 5)");
    assert_eq!(got, [vec![SqlValue::Text(id.clone()), SqlValue::Text("Alice is vegetarian".into())]]);
    let got = rows(
        "select id, memory->'signals'->>'vector_rank' from memory_search(null, '{\"user_id\": \"u1\"}', 5, \
         '{\"vector\": [0.9, 0.1]}')",
    );
    assert_eq!(got, [vec![SqlValue::Text(id), SqlValue::Text("1".into())]]);
    assert!(sql::run(&db, MAIN, "select * from memory_search('x', '[1]')", &[]).is_err());
}

#[test]
fn a_sql_table_is_never_memory() {
    let db = Db::new();
    sql::run(&db, MAIN, "create table notes (id int primary key, content text)", &[]).unwrap();
    let e = memory::call(&db, MAIN, "add", &json!({"user_id": "u1", "content": "x", "table": "notes"})).unwrap_err();
    assert!(e.to_string().contains("SQL table"), "{e}");
    assert!(memory::call(&db, MAIN, "search", &json!({"user_id": "u1", "query": "x", "table": "notes"})).is_err());
    let r = sql::run(&db, MAIN, "select * from memory_search('x', '{\"user_id\": \"u1\"}', 5, '{\"table\": \"notes\"}')", &[]);
    assert!(r.is_err(), "{r:?}");
}

