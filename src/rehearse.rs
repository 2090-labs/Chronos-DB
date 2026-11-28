//! `chronos <folder> rehearse <migration.sql> [--checks checks.sql] [--json]`: a migration tried on a copy of main
//! before it reaches main. The copy is a world forked from main at one moment; the migration runs there a statement
//! at a time, each timed, and stops at the first that fails.
//!
//!   fork main into _rehearse_<stamp> ─> each statement, timed ─> DIFF WORLD (rows rewritten per table)
//!     ─> the world's rows that break a constraint ─> checks.sql (each query a check: any row it returns fails it)
//!     ─> the merge's dry run (conflicts with main, what would block it) ─> the report ─> drop the world
//!
//! A NOT NULL that fails (a column added without a default, SET NOT NULL over nulls) is told with how many rows hold
//! the null. Nothing is merged and main is never written: the world goes when the report is made.

use chronos::sql::{Output, Session, Value};
use chronos::{Db, MAIN, MergeOptions};
use serde_json::{Value as Json, json};
use std::collections::BTreeMap;
use std::time::Instant;

/// At most this many keys (or rows) shown for each failure.
const SHOWN: usize = 5;

/// One statement of the migration, run.
#[derive(Debug, Clone, Default)]
pub struct Step {
    /// its text's first line, cut short
    pub sql: String,
    pub ms: f64,
    pub error: Option<String>,
    /// a NOT NULL that failed: the rows holding the null
    pub bad_rows: Option<u64>,
}

/// A check of checks.sql that returned rows.
#[derive(Debug, Clone, Default)]
pub struct Failed {
    pub check: String,
    pub rows: u64,
    pub first: Vec<String>,
}

/// What the rehearsal found.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub world: String,
    pub steps: Vec<Step>,
    pub ms: f64,
    /// rows the migration rewrote, per table
    pub rewritten: BTreeMap<String, usize>,
    /// how many rows break a constraint, and the first few
    pub violations: usize,
    pub first_violations: Vec<String>,
    pub checks: Vec<Failed>,
    pub checks_run: usize,
    pub conflicts: usize,
    pub blocked: Option<String>,
}

impl Report {
    /// Whether the migration ran to its end and left nothing broken.
    pub fn ok(&self) -> bool {
        self.steps.iter().all(|s| s.error.is_none()) && self.violations == 0 && self.checks.is_empty()
    }

    pub fn would_merge(&self) -> bool {
        self.ok() && self.conflicts == 0 && self.blocked.is_none()
    }
}

/// `sql` cut into statements as written: at the semicolons outside quotes, dollar quotes and comments. Only to show
/// them; what runs is what the parser makes of the whole file.
pub fn texts(sql: &str) -> Vec<String> {
    let b = sql.as_bytes();
    let (mut out, mut start, mut i) = (vec![], 0, 0);
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    i += 1;
                }
            }
            b'-' if b.get(i + 1) == Some(&b'-') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i += 1;
            }
            b'$' => {
                // $tag$ ... $tag$
                let tag_end = sql[i + 1..].find('$').map(|n| i + 1 + n);
                if let Some(e) = tag_end.filter(|&e| sql[i + 1..e].chars().all(|c| c.is_alphanumeric() || c == '_')) {
                    let tag = &sql[i..=e];
                    match sql[e + 1..].find(tag) {
                        Some(n) => i = e + n + tag.len(),
                        None => i = b.len(),
                    }
                }
            }
            b';' => {
                out.push(sql[start..i].to_string());
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(sql[start.min(sql.len())..].to_string());
    out.into_iter().map(|s| s.trim().to_string()).filter(|s| !s.is_empty() && !only_comments(s)).collect()
}

fn only_comments(s: &str) -> bool {
    s.lines().all(|l| l.trim().is_empty() || l.trim_start().starts_with("--"))
}

/// A statement's text for the report: its first line that isn't a comment, at most 60 characters.
fn shown(s: &str) -> String {
    let line = s.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("--")).unwrap_or("");
    match line.chars().count() > 60 {
        true => format!("{}...", line.chars().take(57).collect::<String>()),
        false => line.to_string(),
    }
}

fn quoted(w: &str) -> String {
    format!("\"{}\"", w.replace('"', "\"\""))
}

/// The one number of `select count(*) ...` in `world`.
fn count(db: &Db, world: &str, sql: &str) -> Option<u64> {
    let out = Session::new(world).run(db, sql, &[]).ok()?;
    let v = out.last()?.rows.first()?.first()?.to_text();
    v.parse().ok()
}

/// A failed NOT NULL's rows holding the null: from Postgres's message, `column "c" of relation "t" contains null
/// values`, or the engine's `column "c" of table "t" would be null in existing rows`. A column being added doesn't
/// exist once its statement rolls back, so then every row of the table.
fn null_rows(db: &Db, world: &str, message: &str) -> Option<u64> {
    let between = |from: &str| -> Option<String> {
        let s = message.find(from)? + from.len();
        let e = message[s..].find('"')? + s;
        Some(message[s..e].to_string())
    };
    // Postgres's wording, and the engine's own for a column added NOT NULL without a default
    if !message.contains("contains null values") && !message.contains("would be null in existing rows") {
        return None;
    }
    let col = between("column \"")?;
    let table = between("relation \"").or_else(|| between("table \""))?;
    count(db, world, &format!("select count(*) from {} where {} is null", quoted(&table), quoted(&col)))
        .or_else(|| count(db, world, &format!("select count(*) from {}", quoted(&table))))
}

/// Rows of `DIFF WORLD ...` per table: its inserts, updates and deletes, not the schema changes it also lists
/// (`create table`, `alter table`, ...).
fn per_table(db: &Db, diff: &str) -> Result<BTreeMap<String, usize>, String> {
    let mut out = BTreeMap::new();
    for o in Session::new(MAIN).run(db, diff, &[]).map_err(|e| e.message)? {
        let col = |name: &str| o.columns.as_ref().and_then(|c| c.iter().position(|(n, _)| n == name));
        let (at, change) = (col("table"), col("change"));
        for r in &o.rows {
            let kind = change.and_then(|i| r.get(i)).map(|v| v.to_text()).unwrap_or_default();
            if change.is_some() && !matches!(kind.as_str(), "insert" | "update" | "delete") {
                continue;
            }
            let t = at.and_then(|i| r.get(i)).map(|v| v.to_text()).unwrap_or_default();
            *out.entry(t).or_insert(0) += 1;
        }
    }
    Ok(out)
}

/// A row as text: its values joined.
fn row_text(o: &Output, r: &[Value]) -> String {
    let names: Vec<&str> = o.columns.as_ref().map(|c| c.iter().map(|(n, _)| n.as_str()).collect()).unwrap_or_default();
    r.iter()
        .enumerate()
        .map(|(i, v)| match names.get(i) {
            Some(n) => format!("{n}={}", v.to_text()),
            None => v.to_text(),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Rehearses `migration` (and then `checks`) on a world forked from main, dropped after.
pub fn run(db: &Db, migration: &str, checks: Option<&str>) -> Result<Report, String> {
    if chronos::sql::parse(migration).map_err(|e| format!("the migration: {}", e.message))?.iter().any(|s| s.ends_tx())
    {
        return Err("leave BEGIN/COMMIT/ROLLBACK out of the migration: its statements run one at a time".into());
    }
    let checks_parsed = match checks {
        Some(c) => Some(chronos::sql::parse(c).map_err(|e| format!("the checks: {}", e.message))?),
        None => None,
    };
    let stamp =
        format!("{:x}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis());
    let world = format!("_rehearse_{stamp}");
    db.fork(MAIN, &world).map_err(|e| e.to_string())?;
    let r = rehearse(db, &world, migration, checks, checks_parsed.map_or(0, |c| c.len()));
    let _ = db.discard(&world);
    r
}

fn rehearse(db: &Db, world: &str, migration: &str, checks: Option<&str>, n_checks: usize) -> Result<Report, String> {
    let mut rep = Report { world: world.to_string(), ..Default::default() };
    let mut s = Session::new(world);
    s.confined = true; // main is never written: the migration may change its copy only
    let stmts = s.parse(db, migration).map_err(|e| format!("the migration: {}", e.message))?;
    let parts = texts(migration);
    let texts_fit = parts.len() == stmts.len();
    let all = Instant::now();
    for (i, st) in stmts.iter().enumerate() {
        let sql = match texts_fit {
            true => shown(&parts[i]),
            false => format!("statement {}", i + 1),
        };
        let t = Instant::now();
        let r = s.params(db, st, &[]).and_then(|types| s.execute(db, st, &[], &types));
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        match r {
            Ok(_) => rep.steps.push(Step { sql, ms, ..Default::default() }),
            Err(e) => {
                let bad_rows = null_rows(db, world, &e.message);
                rep.steps.push(Step { sql, ms, error: Some(format!("{} ({})", e.message, e.code)), bad_rows });
                break;
            }
        }
    }
    rep.ms = all.elapsed().as_secs_f64() * 1000.0;
    s.close(db);
    rep.rewritten = per_table(db, &format!("diff world {}", quoted(world)))?;
    let v = db.world_violations(world).map_err(|e| e.to_string())?;
    rep.violations = v.len();
    rep.first_violations = v.into_iter().take(SHOWN).collect();
    // the checks, once the migration ran to its end: a query a check, any row it returns fails it
    if let Some(c) = checks.filter(|_| rep.steps.iter().all(|s| s.error.is_none())) {
        rep.checks_run = n_checks;
        let ctexts = texts(c);
        let fit = ctexts.len() == n_checks;
        let mut cs = Session::new(world);
        cs.confined = true;
        let parsed = cs.parse(db, c).map_err(|e| format!("the checks: {}", e.message))?;
        for (i, st) in parsed.iter().enumerate() {
            let check = match fit {
                true => shown(&ctexts[i]),
                false => format!("check {}", i + 1),
            };
            match cs.params(db, st, &[]).and_then(|types| cs.execute(db, st, &[], &types)) {
                Ok(o) if o.rows.is_empty() => {}
                Ok(o) => rep.checks.push(Failed {
                    check,
                    rows: o.rows.len() as u64,
                    first: o.rows.iter().take(SHOWN).map(|r| row_text(&o, r)).collect(),
                }),
                Err(e) => rep.checks.push(Failed { check, rows: 0, first: vec![format!("failed: {}", e.message)] }),
            }
        }
        cs.close(db);
    }
    match db.merge_preview(world, &MergeOptions::default()) {
        Ok(p) => {
            rep.conflicts = p.conflicts;
            rep.blocked = p.blocked;
        }
        Err(e) => rep.blocked = Some(e.to_string()),
    }
    Ok(rep)
}

/// The report as text.
pub fn table(r: &Report) -> String {
    let mut lines = vec![format!("{:>10}  {}", "ms", "statement")];
    for s in &r.steps {
        lines.push(format!("{:>10.1}  {}", s.ms, s.sql));
        if let Some(e) = &s.error {
            lines.push(format!("{:>10}  failed: {e}", ""));
            if let Some(n) = s.bad_rows {
                lines.push(format!("{:>10}  {n} row{} hold the null", "", if n == 1 { "" } else { "s" }));
            }
        }
    }
    lines.push(format!(
        "{:>10.1}  in all, {} statement{}",
        r.ms,
        r.steps.len(),
        if r.steps.len() == 1 { "" } else { "s" }
    ));
    let rewritten: Vec<String> = r.rewritten.iter().map(|(t, n)| format!("{t} {n}")).collect();
    lines.push(format!(
        "rows rewritten: {}",
        if rewritten.is_empty() { "none".to_string() } else { rewritten.join(", ") }
    ));
    match r.violations {
        0 => lines.push("constraints: ok".into()),
        n => {
            lines.push(format!("constraints: {n} row{} break one", if n == 1 { "" } else { "s" }));
            lines.extend(r.first_violations.iter().map(|v| format!("  {v}")));
        }
    }
    if r.checks_run > 0 {
        lines.push(format!("checks: {} of {} failed", r.checks.len(), r.checks_run));
        for c in &r.checks {
            lines.push(format!("  {}: {} row{}", c.check, c.rows, if c.rows == 1 { "" } else { "s" }));
            lines.extend(c.first.iter().map(|f| format!("    {f}")));
        }
    }
    if r.conflicts > 0 {
        lines.push(format!("conflicts with main: {} rows", r.conflicts));
    }
    if let Some(b) = &r.blocked {
        lines.push(format!("a merge would be refused: {b}"));
    }
    lines.push(format!("would merge: {}", if r.would_merge() { "yes" } else { "no" }));
    lines.join("\n")
}

/// The report as JSON, one line.
pub fn json(r: &Report) -> String {
    let steps: Vec<Json> =
        r.steps.iter().map(|s| json!({ "sql": s.sql, "ms": s.ms, "error": s.error, "bad_rows": s.bad_rows })).collect();
    let checks: Vec<Json> =
        r.checks.iter().map(|c| json!({ "check": c.check, "rows": c.rows, "first": c.first })).collect();
    json!({ "world": r.world, "ok": r.ok(), "would_merge": r.would_merge(), "ms": r.ms, "statements": steps,
            "rewritten": r.rewritten, "violations": r.violations, "first_violations": r.first_violations,
            "checks_run": r.checks_run, "checks_failed": checks, "conflicts": r.conflicts, "blocked": r.blocked })
    .to_string()
}

#[cfg(test)]
mod tests {
    use super::texts;

    #[test]
    fn statements_are_cut_outside_quotes_and_comments() {
        let t = texts(
            "-- a note; not a statement\nalter table t add c int;\ninsert into t values ('a;b');\n\
             create function f() returns int as $$ select 1; $$ language sql; /* x; */ select 2",
        );
        assert_eq!(t.len(), 4, "{t:?}");
        assert!(t[0].ends_with("add c int"));
        assert!(t[2].contains("$$ select 1; $$"));
    }
}
