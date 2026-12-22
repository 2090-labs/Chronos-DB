//! `chronos <folder> eval <runs.json> [--gold gold.sql] [--jobs N] [--keep] [--json]`: agent tests on copies of real
//! data. Each run (an agent, a prompt, a model: whatever a SQL file or a shell command stands for) gets a world of its
//! own forked from main at one moment, and the report compares what each would change: rows changed per table, the
//! merge policy rules it breaks, the merge checks it fails, and with `--gold` how many rows differ from the answer key.
//!
//!   runs.json ─> fork main: a world per run (and one for the gold file) ─> run each, up to --jobs at once
//!     ─> per run: DIFF WORLD (rows per table), the policy's broken rules (check_policy), the merge's dry run (merge
//!        checks, conflicts, what blocks it), DIFF WORLD gold TO run ─> the table (or --json) ─> drop the worlds
//!
//! `runs.json` is `{"policy": "<merge policy>", "runs": [{"name": "a", "sql": "a.sql"}, {"name": "b", "command": "python
//! agent.py", "policy": "<another>"}]}` (or the list alone; `"policy": null` judges a run by none). Paths are from the file's folder. A shell command runs
//! with `sh -c` in that folder, as the current user, with no sandbox: it gets `CHRONOS_WORLD` and `DATABASE_URL`
//! (`postgres://127.0.0.1:<port>/<its world>`, a Postgres port this process serves on loopback, as the database's own
//! user), and nothing stops it reaching other worlds. Nothing is merged: the worlds go when the report is made,
//! unless `--keep`.

use chronos::sql::Session;
use chronos::{Db, MAIN, MergeOptions};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

/// What `chronos eval` was asked.
pub struct Opts {
    pub runs: PathBuf,
    pub gold: Option<PathBuf>,
    pub jobs: usize,
    pub keep: bool,
    pub json: bool,
}

/// One run of runs.json.
#[derive(Debug, Clone)]
pub struct Run {
    pub name: String,
    /// the SQL to run in its world (a file's text)
    pub sql: Option<String>,
    /// or a shell command, run in runs.json's folder
    pub command: Option<String>,
    /// the merge policy it is judged by
    pub policy: Option<String>,
}

/// runs.json, read: its runs and the folder its paths and commands start from.
pub struct Plan {
    pub runs: Vec<Run>,
    pub dir: PathBuf,
    pub gold: Option<String>,
}

impl Plan {
    /// Whether a run is a shell command, which needs a Postgres port to connect to.
    pub fn has_commands(&self) -> bool {
        self.runs.iter().any(|r| r.command.is_some())
    }
}

/// What one run did.
#[derive(Debug, Clone, Default)]
pub struct Outcome {
    pub name: String,
    pub world: String,
    /// why it didn't run to the end (a SQL error, a command that exited non-zero); what it changed is still counted
    pub error: Option<String>,
    /// rows changed, per table
    pub changed: BTreeMap<String, usize>,
    pub policy: Option<String>,
    /// the policy's rules it breaks: merging it would wait for a person
    pub broken: Vec<String>,
    /// the merge checks it fails
    pub checks: Vec<String>,
    /// rows it and main both changed
    pub conflicts: usize,
    /// why a merge of it would be refused outright
    pub blocked: Option<String>,
    /// with a gold file: the rows of `DIFF WORLD gold TO it`
    pub gold_diff: Option<usize>,
    pub ms: u128,
}

impl Outcome {
    pub fn rows(&self) -> usize {
        self.changed.values().sum()
    }
}

/// A run's name as a world's part: letters, digits, `_` and `-`, at most 40.
fn name_ok(n: &str) -> bool {
    !n.is_empty() && n.len() <= 40 && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
}

/// Reads runs.json (and the gold file): every run named once, each a SQL file or a command, the files read.
pub fn read(o: &Opts) -> Result<Plan, String> {
    let text = std::fs::read_to_string(&o.runs).map_err(|e| format!("{}: {e}", o.runs.display()))?;
    let v: Json = serde_json::from_str(&text).map_err(|e| format!("{}: not JSON: {e}", o.runs.display()))?;
    let dir = o.runs.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new(".")).to_path_buf();
    let (list, policy) = match &v {
        Json::Array(a) => (a.clone(), None),
        Json::Object(m) => (
            m.get("runs").and_then(Json::as_array).cloned().ok_or("runs.json has no \"runs\": [...]")?,
            m.get("policy").and_then(Json::as_str).map(String::from),
        ),
        _ => return Err("runs.json is {\"runs\": [...]} or a list of runs".into()),
    };
    if list.is_empty() {
        return Err("runs.json lists no runs".into());
    }
    let mut runs: Vec<Run> = vec![];
    for (i, r) in list.iter().enumerate() {
        let name = r["name"].as_str().map(String::from).unwrap_or_else(|| format!("run{}", i + 1));
        if !name_ok(&name) {
            return Err(format!("run {}: its name {name:?} is letters, digits, _ and - (at most 40)", i + 1));
        }
        if runs.iter().any(|x| x.name == name) {
            return Err(format!("two runs are named {name}"));
        }
        let (sql, command) = match (r["sql"].as_str(), r["command"].as_str()) {
            (Some(f), None) => {
                let p = dir.join(f);
                (Some(std::fs::read_to_string(&p).map_err(|e| format!("run {name}: {}: {e}", p.display()))?), None)
            }
            (None, Some(c)) if !c.trim().is_empty() => (None, Some(c.to_string())),
            _ => return Err(format!("run {name}: give it \"sql\": \"<file>\" or \"command\": \"<shell command>\"")),
        };
        // (`"policy": null`: judged by none, whatever the file's is)
        let policy = match r.get("policy") {
            Some(Json::Null) => None,
            Some(p) => {
                Some(p.as_str().ok_or_else(|| format!("run {name}: its policy is a merge policy's name"))?.into())
            }
            None => policy.clone(),
        };
        runs.push(Run { name, sql, command, policy });
    }
    let gold = match &o.gold {
        Some(p) => Some(std::fs::read_to_string(p).map_err(|e| format!("--gold {}: {e}", p.display()))?),
        None => None,
    };
    Ok(Plan { runs, dir, gold })
}

/// A world's name as SQL takes it.
fn quoted(w: &str) -> String {
    format!("\"{}\"", w.replace('"', "\"\""))
}

/// The rows of `sql` run as the database's own user.
fn rows(db: &Db, sql: &str) -> Result<Vec<chronos::sql::Output>, String> {
    Session::new(MAIN).run(db, sql, &[]).map_err(|e| e.message)
}

/// Rows of `DIFF WORLD ...` per table.
fn per_table(db: &Db, diff: &str) -> Result<BTreeMap<String, usize>, String> {
    let mut out = BTreeMap::new();
    for o in rows(db, diff)? {
        let at = o.columns.as_ref().and_then(|c| c.iter().position(|(n, _)| n == "table"));
        for r in &o.rows {
            let t = at.and_then(|i| r.get(i)).map(|v| v.to_text()).unwrap_or_default();
            *out.entry(t).or_insert(0) += 1;
        }
    }
    Ok(out)
}

/// Runs every run of `plan` in a world of its own, up to `jobs` at once, and compares them. `port`: the Postgres port
/// the commands connect to (needed when a run is one). The worlds are dropped unless `keep`.
pub fn run(db: &Arc<Db>, plan: &Plan, jobs: usize, keep: bool, port: Option<u16>) -> Result<Vec<Outcome>, String> {
    let stamp =
        format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis());
    let prefix = format!("eval_{stamp}");
    let gold_world = format!("{prefix}_gold");
    // every world from the same moment of main: what main gets meanwhile shows in none of them
    let mut made = vec![];
    let forked = (|| {
        if plan.gold.is_some() {
            db.fork(MAIN, &gold_world).map_err(|e| e.to_string())?;
            made.push(gold_world.clone());
        }
        for r in &plan.runs {
            let w = format!("{prefix}_{}", r.name);
            db.fork(MAIN, &w).map_err(|e| e.to_string())?;
            made.push(w);
        }
        if let Some(g) = &plan.gold {
            Session::new(&gold_world).run(db, g, &[]).map_err(|e| format!("--gold: {}", e.message))?;
        }
        Ok::<(), String>(())
    })();
    if let Err(e) = forked {
        for w in &made {
            let _ = db.discard(w);
        }
        return Err(e);
    }
    let mut out: Vec<Outcome> = plan
        .runs
        .iter()
        .map(|r| Outcome {
            name: r.name.clone(),
            world: format!("{prefix}_{}", r.name),
            policy: r.policy.clone(),
            ..Default::default()
        })
        .collect();
    // the runs, up to `jobs` at once: each its error and how long it took
    let next = AtomicUsize::new(0);
    let done: Vec<std::sync::Mutex<(Option<String>, u128)>> =
        plan.runs.iter().map(|_| std::sync::Mutex::new((None, 0))).collect();
    std::thread::scope(|s| {
        for _ in 0..jobs.clamp(1, plan.runs.len()) {
            // (a connection's stack: a run's SQL nests as deep as a client's)
            let spawned = std::thread::Builder::new().stack_size(chronos::sql::STACK).spawn_scoped(s, || {
                loop {
                    let i = next.fetch_add(1, Ordering::Relaxed);
                    let Some(r) = plan.runs.get(i) else { break };
                    let world = format!("{prefix}_{}", r.name);
                    let t = Instant::now();
                    let error = match (&r.sql, &r.command) {
                        (Some(sql), _) => Session::new(&world).run(db, sql, &[]).err().map(|e| e.message),
                        (None, Some(cmd)) => command(cmd, &plan.dir, &world, port),
                        (None, None) => None,
                    };
                    *done[i].lock().unwrap() = (error, t.elapsed().as_millis());
                }
            });
            spawned.expect("a thread for an eval run");
        }
    });
    for (o, d) in out.iter_mut().zip(&done) {
        let (error, ms) = d.lock().unwrap().clone();
        o.error = error;
        o.ms = ms;
        let w = quoted(&o.world);
        match per_table(db, &format!("diff world {w}")) {
            Ok(c) => o.changed = c,
            Err(e) => o.error = o.error.take().or(Some(format!("its diff: {e}"))),
        }
        match db.check_policy(&o.world, o.policy.as_deref(), &Json::Null) {
            Ok(b) => o.broken = b,
            Err(e) => {
                o.broken = vec![format!("can't be judged by policy {}: {e}", o.policy.as_deref().unwrap_or("(none)"))]
            }
        }
        match db.merge_preview(&o.world, &MergeOptions::default()) {
            Ok(p) => {
                o.conflicts = p.conflicts;
                o.checks = p.reasons.into_iter().filter(|r| r.contains("merge check")).collect();
                o.blocked = p.blocked;
            }
            // (a merge check it fails refuses its dry run too, for the database's own user)
            Err(e) => {
                let e = e.to_string();
                match e.contains("merge check") {
                    true => o.checks.push(e),
                    false => o.blocked = Some(e),
                }
            }
        }
        if plan.gold.is_some() {
            o.gold_diff =
                per_table(db, &format!("diff world {} to {w}", quoted(&gold_world))).map(|t| t.values().sum()).ok();
        }
    }
    if !keep {
        for w in &made {
            let _ = db.discard(w);
        }
    }
    Ok(out)
}

/// Runs shell command `cmd` in `dir` against `world`: None if it exited 0, else why.
fn command(cmd: &str, dir: &Path, world: &str, port: Option<u16>) -> Option<String> {
    let Some(port) = port else { return Some("no Postgres port to connect to".into()) };
    let url = format!("postgres://127.0.0.1:{port}/{world}");
    // the command gets a clean environment: what it needs to run and reach the world, never this process's
    // secrets (CHRONOS_KEY, CHRONOS_SOURCE_URL's password, the tokens)
    let kept = ["PATH", "HOME", "USER", "LOGNAME", "SHELL", "LANG", "LC_ALL", "LC_CTYPE", "TERM", "TMPDIR", "TZ"];
    let o = std::process::Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(dir)
        .env_clear()
        .envs(kept.iter().filter_map(|k| std::env::var_os(k).map(|v| (*k, v))))
        .env("CHRONOS_WORLD", world)
        .env("DATABASE_URL", &url)
        .env("PGHOST", "127.0.0.1")
        .env("PGPORT", port.to_string())
        .env("PGDATABASE", world)
        .stdin(std::process::Stdio::null())
        .output();
    match o {
        Err(e) => Some(format!("couldn't start it: {e}")),
        Ok(o) if o.status.success() => None,
        Ok(o) => {
            let err = String::from_utf8_lossy(&o.stderr);
            let last = err.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("").trim();
            let code = o.status.code().map_or("a signal".to_string(), |c| c.to_string());
            Some(match last.is_empty() {
                true => format!("exited with {code}"),
                false => format!("exited with {code}: {last}"),
            })
        }
    }
}

/// The report as a table, a row per run, and what each broke beneath it.
pub fn table(out: &[Outcome], gold: bool) -> String {
    let mut lines = vec![format!(
        "{:<20} {:>7} {:>6} {:>7} {:>9} {:>8}  {}",
        "run",
        "changed",
        "policy",
        "checks",
        if gold { "vs gold" } else { "" },
        "ms",
        "tables"
    )];
    for o in out {
        let policy = match (&o.policy, o.broken.len()) {
            (None, 0) => "-".to_string(),
            (_, 0) => "ok".to_string(),
            (_, n) => format!("{n} rule{}", if n == 1 { "" } else { "s" }),
        };
        let checks = match o.checks.len() {
            0 => "ok".to_string(),
            n => format!("{n} fail"),
        };
        let vs = o.gold_diff.map_or(String::new(), |d| d.to_string());
        let tables: Vec<String> = o.changed.iter().map(|(t, n)| format!("{t} {n}")).collect();
        lines.push(format!(
            "{:<20} {:>7} {:>6} {:>7} {:>9} {:>8}  {}",
            o.name,
            o.rows(),
            policy,
            checks,
            vs,
            o.ms,
            tables.join(", ")
        ));
    }
    for o in out {
        let mut said = vec![];
        if let Some(e) = &o.error {
            said.push(format!("  failed: {e}"));
        }
        for b in &o.broken {
            said.push(format!("  policy {}: {b}", o.policy.as_deref().unwrap_or("")));
        }
        for c in &o.checks {
            said.push(format!("  check: {c}"));
        }
        if o.conflicts > 0 {
            said.push(format!("  conflicts with main: {} rows", o.conflicts));
        }
        if let Some(b) = &o.blocked {
            said.push(format!("  a merge would be refused: {b}"));
        }
        if !said.is_empty() {
            lines.push(format!("{}:", o.name));
            lines.extend(said);
        }
    }
    lines.join("\n")
}

/// The report as JSON: a line holding every run.
pub fn json(out: &[Outcome], kept: bool) -> String {
    let runs: Vec<Json> = out
        .iter()
        .map(|o| {
            json!({ "name": o.name, "world": o.world, "kept": kept, "error": o.error, "rows": o.rows(),
                    "changed": o.changed, "policy": o.policy, "broken": o.broken, "checks": o.checks,
                    "conflicts": o.conflicts, "blocked": o.blocked, "gold_diff": o.gold_diff, "ms": o.ms as u64 })
        })
        .collect();
    json!({ "runs": runs }).to_string()
}
