//! A security audit trail of privileged, security-relevant actions: agents and merge policies
//! created, changed or dropped, tokens rotated, system settings changed (ALTER SYSTEM), and logins:
//! those that succeed and fail over the Postgres port, and over HTTP the wrong tokens and the
//! admin token's use. These are done by the database's own user, an admin or a client not yet
//! known, so the per-world audit (`Core::audit`, reconstructed from the log) doesn't show them;
//! this records them directly.
//!
//! A database in a folder keeps the trail in `<folder>/audit/YYYY-MM.jsonl`, one JSON object a
//! line (`at`, `actor`, `action`, `target`, `addr`, `outcome`), appended and never rewritten, a
//! file a month (UTC). With encryption on, each line is sealed with the database's key (`enc:` and
//! the sealed bytes in hex). A privileged action is synced to disk before it returns; a login is
//! written to the file at once but synced with the next privileged action (or the next month's
//! file), so a login costs no fsync: a crash of the process loses none, a power cut may lose the
//! last ones. Months wholly older than `audit_retention` (365 days by default, apart from
//! `history_retention`) are removed when a month's file is started, at open, and when the setting
//! is lowered. `SHOW SECURITY AUDIT [SINCE t] [LIMIT n]` reads the files, newest first;
//! `chronos audit export <folder> [--since t]` prints them as JSON lines; backups carry them.
//!
//! An in-memory database (no folder) keeps the newest `MAX` events in a ring, as before. Every
//! event is also written to the structured log (see `obs`), for shipping elsewhere. Passwords and
//! tokens are never recorded.
//! ponytail: no hash chain over the lines (the merge ledger, `ledger`, is the model for one).

use crate::crypt::Crypt;
use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// The most events an in-memory database keeps; the oldest fall off.
const MAX: usize = 1000;

/// `audit_retention`'s default: 365 days, in ms.
pub const DEFAULT_RETENTION_MS: u64 = 365 * 86_400_000;

/// What a sealed line is bound to, so a line can't be passed off as another file's.
const AAD: &[u8] = b"chronos security audit";

/// One action: when, who did it (empty is the database's own user; for a login, the name it gave), what, on what,
/// from which client address (empty: not over the network, or not known) and how it ended (`ok`, or `refused`).
#[derive(Clone, Debug, PartialEq)]
pub struct Event {
    pub at: u64,
    pub actor: String,
    pub action: String,
    pub target: String,
    pub addr: String,
    pub outcome: String,
}

impl Event {
    fn json(&self) -> String {
        serde_json::json!({
            "at": self.at,
            "actor": self.actor,
            "action": self.action,
            "target": self.target,
            "addr": self.addr,
            "outcome": self.outcome,
        })
        .to_string()
    }

    fn parse(line: &str) -> Option<Event> {
        let v: serde_json::Value = serde_json::from_str(line).ok()?;
        let s = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or_default().to_string();
        Some(Event {
            at: v.get("at")?.as_u64()?,
            actor: s("actor"),
            action: s("action"),
            target: s("target"),
            addr: s("addr"),
            outcome: s("outcome"),
        })
    }
}

/// The file the trail is appended to, in a database with a folder.
struct Sink {
    /// `<folder>/audit`
    dir: PathBuf,
    crypt: Option<Arc<Crypt>>,
    /// the month's file open for appending, and its month (`YYYY-MM`)
    open: Option<(String, File)>,
    /// whole months older than this many ms go (see `prune`)
    retention_ms: u64,
    /// a login was written since the last sync
    unsynced: bool,
}

/// The trail (see the module docs).
#[derive(Default)]
pub struct Log {
    ring: Mutex<VecDeque<Event>>,
    sink: Mutex<Option<Sink>>,
}

impl Log {
    /// Keeps the trail in `<dir>/audit` from now on, sealed with `crypt` when the database is encrypted, and removes
    /// the months past `retention_ms`.
    pub(crate) fn open(&self, dir: &Path, crypt: Option<Arc<Crypt>>, retention_ms: u64) -> io::Result<()> {
        let dir = dir.join("audit");
        crate::disk::private_dir_all(&dir)?;
        let sink = Sink { dir, crypt, open: None, retention_ms, unsynced: false };
        prune(&sink.dir, crate::disk::now_ms(), sink.retention_ms);
        *self.sink.lock().unwrap_or_else(|p| p.into_inner()) = Some(sink);
        Ok(())
    }

    /// A new `audit_retention`: the months now past it go.
    pub(crate) fn set_retention(&self, ms: u64) {
        if let Some(s) = self.sink.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            s.retention_ms = ms;
            prune(&s.dir, crate::disk::now_ms(), ms);
        }
    }

    /// Records one privileged action by `actor` (empty is the database's own user), synced to disk before it returns.
    pub fn record(&self, actor: &str, action: &str, target: &str) {
        self.add(Event::now(actor, action, target, "", "ok"), true);
    }

    /// Records a login or a token's use: by the name it gave (`actor`), how (`target`, like `postgres scram`), from
    /// `addr`, `ok` or not. Written at once, synced with the next privileged action (see the module docs).
    pub fn login(&self, actor: &str, target: &str, addr: Option<std::net::IpAddr>, ok: bool) {
        let addr = addr.map(|a| a.to_string()).unwrap_or_default();
        let outcome = if ok { "ok" } else { "refused" };
        let action = if ok { "login" } else { "login failed" };
        self.add(Event::now(actor, action, target, &addr, outcome), false);
    }

    fn add(&self, event: Event, sync: bool) {
        let who = if event.actor.is_empty() { "owner" } else { event.actor.as_str() };
        crate::obs::log_line(
            "INFO",
            "security",
            &[
                ("actor", who.into()),
                ("action", event.action.as_str().into()),
                ("target", event.target.as_str().into()),
                ("addr", event.addr.as_str().into()),
                ("outcome", event.outcome.as_str().into()),
            ],
        );
        let mut sink = self.sink.lock().unwrap_or_else(|p| p.into_inner());
        match sink.as_mut() {
            Some(s) => {
                if let Err(e) = s.append(&event, sync) {
                    // the action has happened: it isn't undone for want of its line, but the operator hears of it
                    crate::obs::log_line(
                        "ERROR",
                        "security",
                        &[("error", format!("the security audit file can't be written: {e}").into())],
                    );
                }
            }
            None => {
                let mut q = self.ring.lock().unwrap_or_else(|p| p.into_inner());
                if q.len() >= MAX {
                    q.pop_front();
                }
                q.push_back(event);
            }
        }
    }

    /// The most recent `limit` events at or after `since` (ms), newest first.
    pub fn recent(&self, since: u64, limit: usize) -> Vec<Event> {
        let sink = self.sink.lock().unwrap_or_else(|p| p.into_inner());
        match sink.as_ref() {
            Some(s) => read_dir(&s.dir, s.crypt.as_deref(), since, limit).unwrap_or_default(),
            None => {
                let q = self.ring.lock().unwrap_or_else(|p| p.into_inner());
                q.iter().rev().filter(|e| e.at >= since).take(limit).cloned().collect()
            }
        }
    }
}

impl Event {
    fn now(actor: &str, action: &str, target: &str, addr: &str, outcome: &str) -> Event {
        Event {
            at: crate::disk::now_ms(),
            actor: actor.into(),
            action: action.into(),
            target: target.into(),
            addr: addr.into(),
            outcome: outcome.into(),
        }
    }
}

impl Sink {
    fn append(&mut self, e: &Event, sync: bool) -> io::Result<()> {
        let month = month_of(e.at);
        if self.open.as_ref().is_none_or(|(m, _)| *m != month) {
            if let Some((_, f)) = self.open.take() {
                if self.unsynced {
                    f.sync_data()?;
                }
            }
            let path = self.dir.join(format!("{month}.jsonl"));
            let fresh = !path.exists();
            let f = append_private(&path)?;
            if fresh {
                crate::disk::sync_dir(&self.dir)?;
                prune(&self.dir, e.at, self.retention_ms);
            }
            self.open = Some((month, f));
        }
        let line = match &self.crypt {
            Some(c) => format!("enc:{}\n", to_hex(&c.seal(AAD, e.json().as_bytes()))),
            None => format!("{}\n", e.json()),
        };
        let (_, f) = self.open.as_mut().unwrap();
        f.write_all(line.as_bytes())?;
        if sync {
            f.sync_data()?;
            self.unsynced = false;
        } else {
            self.unsynced = true;
        }
        Ok(())
    }
}

fn append_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path)
}

/// Removes the months' files of `dir` that end before `now - retention_ms` (0 keeps every month).
fn prune(dir: &Path, now: u64, retention_ms: u64) {
    if retention_ms == 0 {
        return;
    }
    let cutoff = now.saturating_sub(retention_ms);
    for (month, path) in months(dir) {
        if month_end(&month).is_some_and(|end| end <= cutoff) {
            let _ = fs::remove_file(path);
        }
    }
}

/// The months' files in `dir`, oldest first.
fn months(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let month = name.strip_suffix(".jsonl")?;
            month_end(month)?;
            Some((month.to_string(), e.path()))
        })
        .collect();
    out.sort();
    out
}

/// Reads the trail kept in `dir` (a database's `audit` folder): the newest `limit` events at or after `since` (ms),
/// newest first. A line that can't be read (the tail of one being written when the process stopped) is skipped.
pub(crate) fn read_dir(dir: &Path, crypt: Option<&Crypt>, since: u64, limit: usize) -> io::Result<Vec<Event>> {
    let mut out = vec![];
    for (month, path) in months(dir).into_iter().rev() {
        if month_end(&month).is_some_and(|end| end <= since) || out.len() >= limit {
            break;
        }
        let text = match fs::read(&path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue, // pruned meanwhile
            Err(e) => return Err(e),
        };
        let mut lines: Vec<Event> =
            text.lines().filter_map(|l| line_event(l, crypt)).filter(|e| e.at >= since).collect();
        lines.reverse();
        out.extend(lines.into_iter().take(limit - out.len()));
    }
    Ok(out)
}

fn line_event(line: &str, crypt: Option<&Crypt>) -> Option<Event> {
    match (line.strip_prefix("enc:"), crypt) {
        (Some(hex), Some(c)) => {
            let plain = c.open(AAD, &from_hex(hex)?, "a security audit line").ok()?;
            Event::parse(std::str::from_utf8(&plain).ok()?)
        }
        (None, _) => Event::parse(line),
        (Some(_), None) => None,
    }
}

/// `chronos audit export`: the events of the folder `dir` at or after `since` (ms), oldest first, as JSON lines.
/// Reads the files only (a server may have the folder open); an encrypted folder needs its `key`.
pub fn export(dir: &Path, key: Option<&[u8; 32]>, since: u64) -> io::Result<Vec<String>> {
    if !dir.join("manifest").exists() && fs::read_dir(dir.join("pages")).is_err() {
        return Err(io::Error::other(format!("{} is not a Chronos database folder", dir.display())));
    }
    let crypt = crate::crypt::setup(dir, key, false)?;
    let mut events = read_dir(&dir.join("audit"), crypt.as_ref(), since, usize::MAX)?;
    events.reverse();
    Ok(events.iter().map(Event::json).collect())
}

/// The month (`YYYY-MM`, UTC) of a time in ms.
fn month_of(ms: u64) -> String {
    let (y, m, _) = civil_from_days((ms / 86_400_000) as i64);
    format!("{y:04}-{m:02}")
}

/// The first ms after month `YYYY-MM`; None if it isn't one.
fn month_end(month: &str) -> Option<u64> {
    let (y, m) = month.split_once('-')?;
    if y.len() != 4 || m.len() != 2 {
        return None;
    }
    let (y, m): (i64, u32) = (y.parse().ok()?, m.parse().ok()?);
    if !(1..=12).contains(&m) {
        return None;
    }
    let (ny, nm) = if m == 12 { (y + 1, 1) } else { (y, m + 1) };
    u64::try_from(days_from_civil(ny, nm, 1) * 86_400_000).ok()
}

/// Days since 1970-01-01 of a calendar date (as `sql::time`'s).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = (if y >= 0 { y } else { y - 399 }) / 400;
    let yoe = y - era * 400;
    let mp = (m as i64 + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The calendar date of a day number (as `sql::time`'s).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = (if z >= 0 { z } else { z - 146_096 }) / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32;
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn months_and_their_ends() {
        // 2026-11-28 12:00 UTC
        let t = days_from_civil(2026, 11, 28) as u64 * 86_400_000 + 43_200_000;
        assert_eq!(month_of(t), "2026-11");
        assert_eq!(month_end("2026-11"), Some(days_from_civil(2026, 12, 1) as u64 * 86_400_000));
        assert_eq!(month_end("2026-12"), Some(days_from_civil(2027, 1, 1) as u64 * 86_400_000));
        assert_eq!(month_end("2026-13"), None);
        assert_eq!(month_end("notes"), None);
        assert_eq!(from_hex(&to_hex(&[0, 1, 254, 255])), Some(vec![0, 1, 254, 255]));
    }

    #[test]
    fn the_trail_survives_a_new_log_and_old_months_go() {
        let dir = std::env::temp_dir().join(format!("chronos-secaudit-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let log = Log::default();
        log.open(&dir, None, DEFAULT_RETENTION_MS).unwrap();
        log.record("", "create agent", "bot");
        log.login("bot", "postgres scram", Some("203.0.113.9".parse().unwrap()), false);
        // a new process: the same files
        let again = Log::default();
        again.open(&dir, None, DEFAULT_RETENTION_MS).unwrap();
        let t = again.recent(0, 10);
        assert_eq!(t.len(), 2, "{t:?}");
        assert_eq!(
            (t[0].action.as_str(), t[0].addr.as_str(), t[0].outcome.as_str()),
            ("login failed", "203.0.113.9", "refused")
        );
        assert_eq!((t[1].action.as_str(), t[1].target.as_str()), ("create agent", "bot"));
        assert_eq!(again.recent(0, 1).len(), 1);
        assert!(again.recent(crate::disk::now_ms() + 60_000, 10).is_empty(), "nothing since the future");
        // a month two years old goes at the next open; this month stays
        fs::write(dir.join("audit/2000-01.jsonl"), "{\"at\":946684800000,\"action\":\"old\"}\n").unwrap();
        let third = Log::default();
        third.open(&dir, None, DEFAULT_RETENTION_MS).unwrap();
        assert!(!dir.join("audit/2000-01.jsonl").exists());
        assert_eq!(third.recent(0, 10).len(), 2);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_encrypted_trail_keeps_nothing_in_the_clear() {
        let dir = std::env::temp_dir().join(format!("chronos-secaudit-{}-{}", std::process::id(), line!()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let c = Arc::new(Crypt::new(&[7; 32]));
        let log = Log::default();
        log.open(&dir, Some(c.clone()), DEFAULT_RETENTION_MS).unwrap();
        log.record("", "rotate token", "secret-agent-name");
        let (_, path) = months(&dir.join("audit")).pop().unwrap();
        let text = fs::read_to_string(path).unwrap();
        assert!(text.starts_with("enc:") && !text.contains("secret-agent-name"), "{text}");
        assert_eq!(log.recent(0, 10)[0].target, "secret-agent-name");
        // without the key, its lines read as nothing
        assert!(read_dir(&dir.join("audit"), None, 0, 10).unwrap().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }
}
