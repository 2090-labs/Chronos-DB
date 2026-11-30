//! Agent memory: long-term facts an agent stores, finds again, corrects and forgets, built on the
//! engine's own search (`Core::find`: BM25 with typo tolerance, the vector index, filter bitmaps,
//! per-world indexes) and its versioning (every change is a write to a world, so it has a history,
//! can be read as it was, merged under rules and undone).
//!
//! The engine makes no LLM or embedding calls. The agent's own LLM decides what to remember and
//! whether a new fact replaces an old one, and ranks what it reads back; the caller embeds memory
//! text with its own model and sends the vectors. Without vectors, memories are found by text.
//!
//! Memories are rows of one table (`agent_memory` unless a call names another), keyed `m<hex>`:
//!
//! ```json
//! {"content": "prefers window seats", "scope": {"user_id": "u1"},
//!  "meta": {"status": "active", "kind": "preference", "source": "chat 12"},
//!  "tags": {"travel": true}, "entities": {"alice": true}, "importance": 0.7,
//!  "created_ms": 1764000000000, "updated_ms": 1764000000000, "embedding": [0.1, ...]}
//! ```
//!
//! `content` is the row's only top-level string, so the text index ranks by it alone; what calls
//! filter by sits in objects (`scope->>user_id`, `meta->>status`, `tags->>travel`), which the
//! index matches exactly; times are numbers so they never turn into words. Embeddings are stored
//! normalized, so the index's dot product is cosine similarity.
//!
//! Every operation takes and returns JSON (`call`), for the MCP tools, the HTTP API and the CLI.

use crate::{Core, Error, Hit, Query, Result};
use serde_json::{Map, Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};

/// The table memories go in when a call names none.
pub const TABLE: &str = "agent_memory";
/// The scope keys a memory may be filed under.
pub const SCOPE_KEYS: [&str; 4] = ["user_id", "agent_id", "session_id", "app_id"];
/// The operations `call` takes.
pub const OPS: [&str; 7] = ["add", "update", "forget", "get", "search", "history", "profile"];

const RRF_K: f32 = 60.0;
const MAX_K: usize = 200;
const MAX_CONTENT: usize = 64 * 1024;
/// Rows a profile reads at most.
const PROFILE_SCAN: usize = 10_000;
/// Similarity from which `add` suggests updating an existing memory instead (cosine of the
/// vectors when both have one, else the overlap of their words).
const SAME_VECTOR: f32 = 0.92;
const SAME_WORDS: f32 = 0.8;

fn bad(message: impl Into<String>) -> Error {
    Error::Constraint { code: "22023", message: message.into() }
}

/// Runs memory operation `op` in world `world` with JSON arguments `a` (see the module doc and
/// each operation for the arguments).
/// An agent acting (not an admin agent) files, finds and changes only its own memories: its scope's `agent_id` is
/// its own name, whatever the call gave, and a memory filed under another agent's (or none) is refused it.
pub fn call(db: &Core, world: &str, op: &str, a: &Value) -> Result<Value> {
    let mut a = a.as_object().cloned().unwrap_or_default();
    let me = held_agent(db);
    if let Some(me) = &me {
        // (a top-level key wins over `scope`'s: see `scope_arg`)
        a.insert("agent_id".into(), Value::String(me.clone()));
    }
    let me = me.as_deref();
    match op {
        "add" => add(db, world, &a),
        "update" => update(db, world, &a, me),
        "forget" => forget(db, world, &a, me),
        "get" => get(db, world, &a, me),
        "search" => search(db, world, &a),
        "history" => history(db, world, &a, me),
        "profile" => profile(db, world, &a),
        _ => Err(bad(format!("memory: no operation {op} (one of {})", OPS.join(", ")))),
    }
}

/// The agent acting, held to its own memories: none for a person or an admin agent.
fn held_agent(db: &Core) -> Option<String> {
    let actor = crate::disk::actor();
    if actor.is_empty() || db.agent(&actor).is_ok_and(|ag| ag.may(crate::agents::Can::Admin)) {
        return None;
    }
    Some(actor)
}

/// Refuses memory `id` to agent `me` unless it is filed under `me` (see `call`).
fn mine(me: Option<&str>, id: &str, row: &Map<String, Value>) -> Result<()> {
    let Some(me) = me else { return Ok(()) };
    if row.get("scope").and_then(|s| s.get("agent_id")).and_then(Value::as_str) == Some(me) {
        return Ok(());
    }
    Err(Error::Constraint {
        code: "42501",
        message: format!("memory: {id} isn't agent {me}'s memory: an agent reads and changes its own memories only"),
    })
}

/// The table a call names, checked: a plain table of rows, never a SQL table (whose rows are packed, and whose
/// privileges, row security and masks the memory ops, reading and writing rows as they are, wouldn't apply).
fn table_in(db: &Core, world: &str, a: &Map<String, Value>) -> Result<String> {
    let t = table(a)?;
    plain(&db.view(world)?, &t)?;
    Ok(t)
}

/// Refuses a SQL table as memory's (see `table_in`).
pub(crate) fn plain(v: &crate::View, table: &str) -> Result<()> {
    if v.get(&format!("{}/{table}", crate::sql::SCHEMAS))?.is_some() {
        return Err(Error::Constraint {
            code: "42809",
            message: format!(
                "memory: {table} is a SQL table; memories go in a table of their own (the default agent_memory, or \
                 give 'table')"
            ),
        });
    }
    Ok(())
}

/// The table a call names, checked.
fn table(a: &Map<String, Value>) -> Result<String> {
    let t = a.get("table").and_then(Value::as_str).unwrap_or(TABLE);
    if t.is_empty() || t.contains(['/', '@']) || t.chars().any(char::is_whitespace) || crate::reserved_table(t) {
        return Err(bad(format!("memory: '{t}' can't be a memory table")));
    }
    Ok(t.to_string())
}

fn now_ms() -> u64 {
    crate::disk::now_ms()
}

/// A new memory id: `m`, the time in ms and a per-process count, in hex, so ids sort by when they
/// were made and never read as numbers.
fn new_id() -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    static SALT: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    let salt = *SALT.get_or_init(|| {
        use std::hash::{BuildHasher, Hasher};
        let mut h = std::collections::hash_map::RandomState::new().build_hasher();
        h.write_u128(std::process::id() as u128);
        h.finish() & 0xffff
    });
    let n = SEQ.fetch_add(1, Ordering::Relaxed) & 0xffff;
    format!("m{:011x}{salt:04x}{n:04x}", now_ms())
}

/// The id of a memory a call names.
fn id_arg(a: &Map<String, Value>) -> Result<String> {
    let id = a.get("id").and_then(Value::as_str).ok_or_else(|| bad("memory: 'id' is required"))?;
    if id.is_empty() || id.contains('/') {
        return Err(bad(format!("memory: '{id}' is not a memory id")));
    }
    Ok(id.to_string())
}

/// The scope a call gives: `scope: {...}` and/or the keys themselves at the top level.
fn scope_arg(a: &Map<String, Value>, required: bool) -> Result<Map<String, Value>> {
    let mut s = Map::new();
    let from = a.get("scope").and_then(Value::as_object);
    for k in SCOPE_KEYS {
        let v = a.get(k).or_else(|| from.and_then(|f| f.get(k)));
        match v {
            None | Some(Value::Null) => {}
            Some(Value::String(x)) if !x.is_empty() => {
                s.insert(k.into(), Value::String(x.clone()));
            }
            Some(Value::Number(n)) => {
                s.insert(k.into(), Value::String(n.to_string()));
            }
            Some(x) => return Err(bad(format!("memory: {k} must be a non-empty string, not {x}"))),
        }
    }
    if let Some(f) = from
        && let Some(k) = f.keys().find(|k| !SCOPE_KEYS.contains(&k.as_str()))
    {
        return Err(bad(format!("memory: scope key '{k}' is not one of {}", SCOPE_KEYS.join(", "))));
    }
    if required && s.is_empty() {
        return Err(bad(format!("memory: give a scope: at least one of {}", SCOPE_KEYS.join(", "))));
    }
    Ok(s)
}

/// The index filters for a scope: each key must match.
fn scope_filters(s: &Map<String, Value>) -> Vec<(String, Value)> {
    s.iter().map(|(k, v)| (format!("scope->>{k}"), v.clone())).collect()
}

/// A list of words (tags, entities) as an object of `true`s; a call may send a list or one string.
fn word_set(a: &Map<String, Value>, k: &str) -> Result<Option<Map<String, Value>>> {
    let words = match a.get(k) {
        None | Some(Value::Null) => return Ok(None),
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(xs)) => xs
            .iter()
            .map(|x| x.as_str().map(str::to_string).ok_or_else(|| bad(format!("memory: {k} must be strings"))))
            .collect::<Result<_>>()?,
        Some(Value::Object(o)) => o.keys().cloned().collect(),
        Some(x) => return Err(bad(format!("memory: {k} must be a list of strings, not {x}"))),
    };
    let mut m = Map::new();
    for w in words {
        let w = w.trim().to_lowercase();
        if w.is_empty() || w.contains("->>") {
            return Err(bad(format!("memory: '{w}' can't be one of {k}")));
        }
        m.insert(w, Value::Bool(true));
    }
    Ok(Some(m))
}

/// A vector a call sends, normalized (the index ranks by dot product, so this is cosine).
fn vector_arg(a: &Map<String, Value>) -> Result<Option<Vec<f32>>> {
    let Some(v) = a.get("vector").or_else(|| a.get("embedding")) else { return Ok(None) };
    if v.is_null() {
        return Ok(None);
    }
    let xs = v.as_array().ok_or_else(|| bad("memory: 'vector' must be a list of numbers"))?;
    let mut out = Vec::with_capacity(xs.len());
    for x in xs {
        let f = x.as_f64().ok_or_else(|| bad("memory: 'vector' must be a list of numbers"))? as f32;
        if !f.is_finite() {
            return Err(bad("memory: 'vector' has a number that isn't finite"));
        }
        out.push(f);
    }
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
    if out.is_empty() || norm == 0.0 {
        return Err(bad("memory: 'vector' must have at least one number that isn't 0"));
    }
    out.iter_mut().for_each(|x| *x /= norm);
    Ok(Some(out))
}

fn importance_arg(a: &Map<String, Value>) -> Result<Option<f64>> {
    match a.get("importance") {
        None | Some(Value::Null) => Ok(None),
        Some(v) => match v.as_f64() {
            Some(x) if (0.0..=1.0).contains(&x) => Ok(Some(x)),
            _ => Err(bad("memory: 'importance' must be a number from 0 to 1")),
        },
    }
}

fn str_arg<'a>(a: &'a Map<String, Value>, k: &str) -> Result<Option<&'a str>> {
    match a.get(k) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s)),
        Some(x) => Err(bad(format!("memory: '{k}' must be a string, not {x}"))),
    }
}

fn content_arg(a: &Map<String, Value>) -> Result<Option<String>> {
    let Some(c) = str_arg(a, "content")? else { return Ok(None) };
    let c = c.trim();
    if c.is_empty() {
        return Err(bad("memory: 'content' is empty"));
    }
    if c.len() > MAX_CONTENT {
        return Err(bad(format!("memory: 'content' is over {MAX_CONTENT} bytes; store a summary")));
    }
    Ok(Some(c.to_string()))
}

/// The world to read: `world` now, or as it was at `as_of` (a time, or a time ago like `-2 days`).
/// `as_of` is a time (`2026-11-20 10:00`, UTC unless it says), a time ago (`-2 days`) or ms since 1970.
fn read_world(world: &str, a: &Map<String, Value>) -> Result<(String, u64)> {
    let ms = match a.get("as_of") {
        None | Some(Value::Null) => return Ok((world.to_string(), now_ms())),
        Some(Value::Number(n)) => n.as_u64().ok_or_else(|| bad(format!("memory: as_of {n} is not a time")))?,
        Some(Value::String(t)) => {
            crate::sql::moment(t).ok_or_else(|| bad(format!("memory: as_of '{t}' is not a time or a time ago")))?
        }
        Some(x) => return Err(bad(format!("memory: as_of must be a time, not {x}"))),
    };
    if world.contains('@') {
        return Err(bad("memory: 'as_of' with a world that is already in the past"));
    }
    Ok((format!("{world}@{}", crate::sql::show_moment(ms)), ms))
}

/// The words of a text, for comparing two memories without vectors.
fn words(s: &str) -> HashSet<String> {
    s.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_lowercase).collect()
}

fn word_overlap(a: &str, b: &str) -> f32 {
    let (a, b) = (words(a), words(b));
    let union = a.union(&b).count();
    if union == 0 { 0.0 } else { a.intersection(&b).count() as f32 / union as f32 }
}

fn row_of(h: &Hit) -> Map<String, Value> {
    serde_json::from_str::<Value>(&h.row).ok().and_then(|v| v.as_object().cloned()).unwrap_or_default()
}

fn embedding_of(row: &Map<String, Value>) -> Option<Vec<f32>> {
    let xs = row.get("embedding")?.as_array()?;
    xs.iter().map(|x| x.as_f64().map(|f| f as f32)).collect()
}

fn dot(a: &[f32], b: &[f32]) -> Option<f32> {
    (a.len() == b.len()).then(|| a.iter().zip(b).map(|(x, y)| x * y).sum())
}

fn status(row: &Map<String, Value>) -> &str {
    row.get("meta").and_then(|m| m.get("status")).and_then(Value::as_str).unwrap_or("active")
}

fn keys_of(row: &Map<String, Value>, k: &str) -> Vec<Value> {
    row.get(k).and_then(Value::as_object).map(|o| o.keys().map(|k| Value::String(k.clone())).collect()).unwrap_or_default()
}

/// A memory as calls return it: its id, the row's fields (tags and entities as lists), and, in
/// place of the embedding, its length.
fn shown(id: &str, row: &Map<String, Value>, with_vector: bool) -> Value {
    let mut out = Map::new();
    out.insert("id".into(), Value::String(id.into()));
    for (k, v) in row {
        match k.as_str() {
            "embedding" => {
                let n = v.as_array().map_or(0, Vec::len);
                out.insert("dims".into(), json!(n));
                if with_vector {
                    out.insert("embedding".into(), v.clone());
                }
            }
            "tags" | "entities" => {
                out.insert(k.clone(), Value::Array(keys_of(row, k)));
            }
            _ => {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    Value::Object(out)
}

fn key(table: &str, id: &str) -> String {
    format!("{table}/{id}")
}

fn load(db: &Core, world: &str, table: &str, id: &str) -> Result<Option<Map<String, Value>>> {
    let Some(v) = db.get(world, &key(table, id))? else { return Ok(None) };
    Ok(serde_json::from_str::<Value>(&v).ok().and_then(|v| v.as_object().cloned()))
}

fn store(db: &Core, world: &str, table: &str, id: &str, row: &Map<String, Value>) -> Result<u64> {
    db.put(world, &key(table, id), &Value::Object(row.clone()).to_string())
}

/// One candidate of a search, with the signals behind its score.
struct Cand {
    id: String,
    row: Map<String, Value>,
    text_rank: Option<usize>,
    vector_rank: Option<usize>,
    similarity: Option<f32>,
}

/// Candidates for a text and/or a vector in scope `s` of `world`: the index's best `fetch` for
/// each, merged by id.
fn candidates(
    find: &dyn Fn(&Query) -> Result<(usize, Vec<Hit>)>,
    table: &str,
    filters: &[(String, Value)],
    text: Option<&str>,
    vector: Option<&[f32]>,
    fetch: usize,
) -> Result<Vec<Cand>> {
    let mut by_id: HashMap<String, Cand> = HashMap::new();
    let prefix = format!("{table}/");
    let mut take = |hits: Vec<Hit>, text: bool| {
        for (rank, h) in hits.into_iter().enumerate() {
            let Some(id) = h.key.strip_prefix(&prefix).map(str::to_string) else { continue };
            let c = by_id.entry(id.clone()).or_insert_with(|| Cand {
                id,
                row: row_of(&h),
                text_rank: None,
                vector_rank: None,
                similarity: None,
            });
            if text {
                c.text_rank = Some(rank + 1);
            } else {
                c.vector_rank = Some(rank + 1);
                c.similarity = Some(h.score);
            }
        }
    };
    let q = |text: Option<&str>, vector: Option<&[f32]>| Query {
        table: table.into(),
        filters: filters.to_vec(),
        text: text.map(str::to_string),
        vector: vector.map(|v| ("embedding".to_string(), v.to_vec())),
        k: fetch,
        ..Default::default()
    };
    if let Some(t) = text.filter(|t| !t.trim().is_empty()) {
        take(find(&q(Some(t), None))?.1, true);
    }
    if let Some(v) = vector {
        take(find(&q(None, Some(v)))?.1, false);
    }
    Ok(by_id.into_values().collect())
}

/// `add`: stores a memory. Arguments: `content` (required), a scope (`user_id`, `agent_id`,
/// `session_id`, `app_id`, at least one), `vector`, `kind`, `source`, `tags`, `entities`,
/// `importance` (0 to 1, default 0.5), `dry_run`, `on_conflict` (`add`, the default, or `skip`).
///
/// It first looks for memories in the same scope that say nearly the same, and returns them as
/// `near` with a `suggestion`: `add`, `update:<id>` (an existing memory is close: the caller may
/// update it instead) or `duplicate:<id>` (one says exactly this). With `dry_run` nothing is
/// written; with `on_conflict: skip` nothing is written unless the suggestion is `add`.
fn add(db: &Core, world: &str, a: &Map<String, Value>) -> Result<Value> {
    let table = table_in(db, world, a)?;
    let content = content_arg(a)?.ok_or_else(|| bad("memory: 'content' is required"))?;
    let scope = scope_arg(a, true)?;
    let vector = vector_arg(a)?;
    let importance = importance_arg(a)?.unwrap_or(0.5);
    let tags = word_set(a, "tags")?.unwrap_or_default();
    let entities = word_set(a, "entities")?.unwrap_or_default();
    let dry = a.get("dry_run").and_then(Value::as_bool).unwrap_or(false);
    let skip = match str_arg(a, "on_conflict")?.unwrap_or("add") {
        "add" => false,
        "skip" => true,
        x => return Err(bad(format!("memory: on_conflict '{x}' is not add or skip"))),
    };

    let mut filters = scope_filters(&scope);
    filters.push(("meta->>status".into(), json!("active")));
    let mut near: Vec<(f32, Cand)> = candidates(&|q| db.find(world, q), &table, &filters, Some(&content), vector.as_deref(), 5)?
        .into_iter()
        .map(|c| {
            let text = c.row.get("content").and_then(Value::as_str).unwrap_or_default();
            let sim = match (&vector, embedding_of(&c.row)) {
                (Some(v), Some(e)) => dot(v, &e).unwrap_or_else(|| word_overlap(&content, text)),
                _ => word_overlap(&content, text),
            };
            (sim, c)
        })
        .collect();
    near.sort_by(|x, y| y.0.total_cmp(&x.0));
    near.truncate(5);
    let same = |c: &Cand| c.row.get("content").and_then(Value::as_str).is_some_and(|t| words(t) == words(&content));
    let suggestion = match near.first() {
        Some((_, c)) if same(c) => format!("duplicate:{}", c.id),
        Some((s, c)) if (vector.is_some() && embedding_of(&c.row).is_some() && *s >= SAME_VECTOR) || *s >= SAME_WORDS => {
            format!("update:{}", c.id)
        }
        _ => "add".into(),
    };
    let near_out: Vec<Value> = near
        .iter()
        .map(|(s, c)| json!({"id": c.id, "content": c.row.get("content"), "similarity": s}))
        .collect();

    let write = !dry && !(skip && suggestion != "add");
    let mut out = json!({"written": write, "suggestion": suggestion, "near": near_out});
    if write {
        let id = new_id();
        let now = now_ms();
        let mut meta = Map::new();
        meta.insert("status".into(), json!("active"));
        for k in ["kind", "source"] {
            if let Some(v) = str_arg(a, k)? {
                meta.insert(k.into(), json!(v));
            }
        }
        let mut row = Map::new();
        row.insert("content".into(), json!(content));
        row.insert("scope".into(), Value::Object(scope));
        row.insert("meta".into(), Value::Object(meta));
        row.insert("tags".into(), Value::Object(tags));
        row.insert("entities".into(), Value::Object(entities));
        row.insert("importance".into(), json!(importance));
        row.insert("created_ms".into(), json!(now));
        row.insert("updated_ms".into(), json!(now));
        if let Some(v) = &vector {
            row.insert("embedding".into(), json!(v));
        }
        store(db, world, &table, &id, &row)?;
        out["id"] = json!(id);
    }
    Ok(out)
}

/// `update`: changes a memory (`id`): any of `content`, `vector`, `tags`, `entities`,
/// `importance`, `kind`, `source`. Its earlier versions stay in its history. New content without a
/// new vector drops the old vector (it described the old text): the reply says so.
/// A forgotten memory is made active again with `restore: true`.
fn update(db: &Core, world: &str, a: &Map<String, Value>, me: Option<&str>) -> Result<Value> {
    let table = table_in(db, world, a)?;
    let id = id_arg(a)?;
    let mut row = load(db, world, &table, &id)?.ok_or_else(|| bad(format!("memory: no memory {id}")))?;
    mine(me, &id, &row)?;
    let (mut dropped, vector) = (false, vector_arg(a)?);
    if let Some(c) = content_arg(a)? {
        // the old vector embeds the old words: without a new one it goes
        if row.get("content").and_then(Value::as_str) != Some(&c) && vector.is_none() {
            dropped = row.remove("embedding").is_some();
        }
        row.insert("content".into(), json!(c));
    }
    if let Some(v) = vector {
        row.insert("embedding".into(), json!(v));
    }
    for k in ["tags", "entities"] {
        if let Some(s) = word_set(a, k)? {
            row.insert(k.into(), Value::Object(s));
        }
    }
    if let Some(i) = importance_arg(a)? {
        row.insert("importance".into(), json!(i));
    }
    let meta = row.entry("meta").or_insert_with(|| json!({}));
    for k in ["kind", "source"] {
        if let Some(v) = str_arg(a, k)? {
            meta[k] = json!(v);
        }
    }
    if a.get("restore").and_then(Value::as_bool) == Some(true) {
        meta["status"] = json!("active");
        if let Some(m) = meta.as_object_mut() {
            m.remove("forgotten_ms");
            m.remove("reason");
        }
    }
    row.insert("updated_ms".into(), json!(now_ms()));
    store(db, world, &table, &id, &row)?;
    Ok(json!({"id": id, "updated": true, "vector_dropped": dropped}))
}

/// `forget`: hides a memory (`id`) from searches and profiles, keeping it in history and
/// restorable (`update` with `restore`); `reason` is kept with it. `hard: true` deletes the row.
fn forget(db: &Core, world: &str, a: &Map<String, Value>, me: Option<&str>) -> Result<Value> {
    let table = table_in(db, world, a)?;
    let id = id_arg(a)?;
    let mut row = load(db, world, &table, &id)?.ok_or_else(|| bad(format!("memory: no memory {id}")))?;
    mine(me, &id, &row)?;
    if a.get("hard").and_then(Value::as_bool) == Some(true) {
        db.del(world, &key(&table, &id))?;
        return Ok(json!({"id": id, "forgotten": true, "deleted": true}));
    }
    let now = now_ms();
    let meta = row.entry("meta").or_insert_with(|| json!({}));
    meta["status"] = json!("forgotten");
    meta["forgotten_ms"] = json!(now);
    if let Some(r) = str_arg(a, "reason")? {
        meta["reason"] = json!(r);
    }
    row.insert("updated_ms".into(), json!(now));
    store(db, world, &table, &id, &row)?;
    Ok(json!({"id": id, "forgotten": true, "deleted": false}))
}

/// `get`: one memory by `id`, now or `as_of` a past time; `with_vector` includes its embedding.
fn get(db: &Core, world: &str, a: &Map<String, Value>, me: Option<&str>) -> Result<Value> {
    let table = table_in(db, world, a)?;
    let id = id_arg(a)?;
    let (w, _) = read_world(world, a)?;
    let with_vector = a.get("with_vector").and_then(Value::as_bool).unwrap_or(false);
    Ok(match load(db, &w, &table, &id)? {
        Some(row) => {
            mine(me, &id, &row)?;
            shown(&id, &row, with_vector)
        }
        None => Value::Null,
    })
}

/// `search`: the memories of a scope that best match `query` (text) and/or `vector`, best first,
/// each with its `score` and the `signals` behind it so the caller's LLM can rank them again.
///
/// Arguments: a scope (required), `query` and/or `vector`, `k` (default 10), `tags` (each must be
/// on the memory), `entities` (each one on a memory lifts it), `kind`, `since_ms`, `until_ms`
/// (by when it was last changed), `min_importance`, `include_forgotten`, `as_of` (search the world
/// as it was then), and the score's weights: `half_life_days` (30), `w_recency` (0.005),
/// `w_importance` (0.005), `w_entity` (0.003).
///
/// Score: `1/(60 + text rank) + 1/(60 + vector rank)` (reciprocal rank fusion, as `find` fuses)
/// `+ w_recency * 2^(-age / half life) + w_importance * importance + w_entity * entities matched`.
fn search(db: &Core, world: &str, a: &Map<String, Value>) -> Result<Value> {
    table_in(db, world, a)?;
    let (w, now) = read_world(world, a)?;
    let mut out = search_with(&|q| db.find(&w, q), now, a)?;
    out["world"] = json!(w);
    Ok(out)
}

/// `search` over what `find` finds (a world now or then, or a SQL statement's view of one), with recency
/// measured from `now` (ms since 1970). Answers `{"memories": [...]}`.
pub fn search_with(find: &dyn Fn(&Query) -> Result<(usize, Vec<Hit>)>, now: u64, a: &Map<String, Value>) -> Result<Value> {
    let table = table(a)?;
    let scope = scope_arg(a, true)?;
    let text = str_arg(a, "query")?.map(str::trim).filter(|t| !t.is_empty());
    let vector = vector_arg(a)?;
    if text.is_none() && vector.is_none() {
        return Err(bad("memory: search needs a 'query', a 'vector' or both (for everything in a scope: profile)"));
    }
    let k = a.get("k").and_then(Value::as_u64).unwrap_or(10).clamp(1, MAX_K as u64) as usize;
    let num = |k: &str, d: f64| a.get(k).and_then(Value::as_f64).unwrap_or(d);
    let (half_life, wr, wi, we) =
        (num("half_life_days", 30.0).max(0.001) * 86_400_000.0, num("w_recency", 0.005), num("w_importance", 0.005), num("w_entity", 0.003));
    let (since, until) = (a.get("since_ms").and_then(Value::as_u64), a.get("until_ms").and_then(Value::as_u64));
    let min_importance = a.get("min_importance").and_then(Value::as_f64);
    let entities = word_set(a, "entities")?.unwrap_or_default();

    let mut filters = scope_filters(&scope);
    if !a.get("include_forgotten").and_then(Value::as_bool).unwrap_or(false) {
        filters.push(("meta->>status".into(), json!("active")));
    }
    if let Some(kind) = str_arg(a, "kind")? {
        filters.push(("meta->>kind".into(), json!(kind)));
    }
    for t in word_set(a, "tags")?.unwrap_or_default().keys() {
        filters.push((format!("tags->>{t}"), json!("true")));
    }
    // post-filters drop some candidates: fetch more when there are any
    let post = since.is_some() || until.is_some() || min_importance.is_some();
    let fetch = (k * if post { 8 } else { 4 }).clamp(20, 4 * MAX_K);
    let cands = candidates(find, &table, &filters, text, vector.as_deref(), fetch)?;

    let mut scored: Vec<(f64, Value)> = cands
        .into_iter()
        .filter_map(|c| {
            let num = |k: &str| c.row.get(k).and_then(Value::as_f64);
            let updated = c.row.get("updated_ms").and_then(Value::as_u64).unwrap_or(0);
            let importance = num("importance").unwrap_or(0.5);
            if since.is_some_and(|s| updated < s)
                || until.is_some_and(|u| updated > u)
                || min_importance.is_some_and(|m| importance < m)
            {
                return None;
            }
            let rrf = |r: Option<usize>| r.map_or(0.0, |r| 1.0 / (RRF_K as f64 + r as f64));
            let age = now.saturating_sub(updated) as f64;
            let recency = (-age / half_life).exp2();
            let matched = keys_of(&c.row, "entities").iter().filter(|e| e.as_str().is_some_and(|e| entities.contains_key(e))).count();
            let score =
                rrf(c.text_rank) + rrf(c.vector_rank) + wr * recency + wi * importance + we * matched as f64;
            let mut m = shown(&c.id, &c.row, false);
            m["score"] = json!(score);
            m["signals"] = json!({
                "text_rank": c.text_rank, "vector_rank": c.vector_rank, "similarity": c.similarity,
                "recency": recency, "importance": importance, "entities_matched": matched,
            });
            Some((score, m))
        })
        .collect();
    scored.sort_by(|x, y| y.0.total_cmp(&x.0));
    scored.truncate(k);
    Ok(json!({"memories": scored.into_iter().map(|(_, m)| m).collect::<Vec<_>>()}))
}

/// `profile`: what is known about a scope, for the start of a session: its active memories, most
/// important first, then most recently changed. Arguments: a scope (required), `limit` (default
/// 50), `kind`, `as_of`.
fn profile(db: &Core, world: &str, a: &Map<String, Value>) -> Result<Value> {
    let table = table_in(db, world, a)?;
    let scope = scope_arg(a, true)?;
    let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, PROFILE_SCAN as u64) as usize;
    let (w, _) = read_world(world, a)?;
    let mut filters = scope_filters(&scope);
    filters.push(("meta->>status".into(), json!("active")));
    if let Some(kind) = str_arg(a, "kind")? {
        filters.push(("meta->>kind".into(), json!(kind)));
    }
    let q = Query { table: table.clone(), filters, k: PROFILE_SCAN, ..Default::default() };
    let (total, hits) = db.find(&w, &q)?;
    let prefix = format!("{table}/");
    let mut rows: Vec<(String, Map<String, Value>)> =
        hits.iter().filter_map(|h| Some((h.key.strip_prefix(&prefix)?.to_string(), row_of(h)))).collect();
    let n = |r: &Map<String, Value>, k: &str| r.get(k).and_then(Value::as_f64).unwrap_or(0.0);
    rows.sort_by(|(_, x), (_, y)| n(y, "importance").total_cmp(&n(x, "importance")).then(n(y, "updated_ms").total_cmp(&n(x, "updated_ms"))));
    rows.truncate(limit);
    Ok(json!({
        "world": w,
        "total": total,
        "memories": rows.iter().map(|(id, r)| shown(id, r, false)).collect::<Vec<_>>(),
    }))
}

/// `history`: every version of a memory (`id`) the log still holds, newest first: when, in
/// which world, by whom (an agent's name; empty for the database's own users), what changed
/// (`added`, `updated`, `forgotten`, `restored`, `deleted`) and the memory as it was then.
/// Versions written in other worlds of the same line (a world forked from this one, or the one
/// this was forked from) are included, with their world, so a memory an agent wrote in its own
/// world and merged shows where it came from. `limit` (default 50).
fn history(db: &Core, world: &str, a: &Map<String, Value>, me: Option<&str>) -> Result<Value> {
    let table = table_in(db, world, a)?;
    let id = id_arg(a)?;
    let limit = a.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 1000) as usize;
    // (another agent's memory is refused as it is now, before any history is read)
    if let Some(r) = db.get(world, &key(&table, &id))?.and_then(|s| serde_json::from_str::<Value>(&s).ok())
        && let Some(r) = r.as_object()
    {
        mine(me, &id, r)?;
    }
    let mut versions = db.key_history(world, &key(&table, &id))?; // oldest first
    let mut out = Vec::with_capacity(versions.len());
    let mut before: Option<Map<String, Value>> = None;
    for v in versions.drain(..) {
        let row = v.value.as_deref().and_then(|s| serde_json::from_str::<Value>(s).ok()).and_then(|v| v.as_object().cloned());
        if let Some(r) = &row {
            mine(me, &id, r)?; // every version it shows: each one the agent's own
        }
        let change = match (&before, &row) {
            (_, None) => "deleted",
            (None, Some(_)) => "added",
            (Some(b), Some(r)) if status(b) != "forgotten" && status(r) == "forgotten" => "forgotten",
            (Some(b), Some(r)) if status(b) == "forgotten" && status(r) != "forgotten" => "restored",
            _ => "updated",
        };
        out.push(json!({
            "at": v.at,
            "at_text": crate::sql::show_moment(v.at),
            "world": v.world,
            "by": v.actor,
            "change": change,
            "memory": row.as_ref().map(|r| shown(&id, r, false)),
        }));
        before = row;
    }
    out.reverse();
    out.truncate(limit);
    Ok(json!({"id": id, "versions": out, "retention_ms": db.retention()}))
}
