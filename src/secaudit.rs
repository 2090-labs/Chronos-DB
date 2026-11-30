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
//!
//! The lines are chained: each new one carries `prev`, a hash of the line stored before it (keyed with a key
//! derived from the database's key when encrypted, so only a holder of the key can forge one; plain BLAKE3
//! otherwise, which finds careless edits only). `verify` walks the chain: a line removed, changed or moved
//! breaks it. Lines written before the chain (no `prev`) verify as an unchained prefix. The oldest month
//! kept starts the chain (older ones are pruned).
//!
//! The chain's head is kept apart from the months, in `audit/head` (sealed with the database's key when
//! encrypted): the oldest month kept, and the newest line synced (its month, its number there and its link).
//! It is rewritten, durably, after each privileged action's line is synced, and when pruning moves the oldest
//! month on. `verify` checks the files reach it: lines after it are fine (logins written since, not yet synced),
//! but fewer lines, another line in its place, or its oldest month gone is tampering. Lines written with a head
//! carry `anchored`, so a head deleted from such a trail is found too; a trail with no head and no such line
//! (an older Chronos's) verifies as before. At open, a trail that doesn't reach its head is reported in the log
//! (as an ERROR) and anchored anew from what's there.
//! ponytail: the head is in the folder, so whoever puts back an older folder (months and head together) isn't
//! found here (`--anchor` finds a rolled-back folder); unencrypted, whoever can write the folder can rewrite the
//! head as they can the lines.
//!
//! With `audit_required` on (off by default), a privileged action that goes through `Core::audited` is
//! written before it runs, and refused when its line can't be written; one that then fails gets a second
//! line, `failed`. Off, the line is written after the action, and a write that fails is logged only.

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

/// What the chain's key is derived for, from the database's key (see `Crypt::subkey`).
const CHAIN: &str = "chronos 2026-11 security audit chain";

/// The file in `audit` that keeps the chain's head (see the module docs).
const HEAD: &str = "head";

/// The chain's head: the oldest month kept, and the newest line synced: its month (empty: no line yet), its number
/// in that month's file (from 1, as `str::lines` counts) and its link.
#[derive(Clone, Debug, Default, PartialEq)]
struct Head {
    first: String,
    month: String,
    line: usize,
    link: String,
}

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
        self.value().to_string()
    }

    fn value(&self) -> serde_json::Value {
        serde_json::json!({
            "at": self.at,
            "actor": self.actor,
            "action": self.action,
            "target": self.target,
            "addr": self.addr,
            "outcome": self.outcome,
        })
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
    /// the chain's key (None: plain BLAKE3, an unencrypted database)
    key: Option<[u8; 32]>,
    /// the link to the line stored last (None: no line yet)
    last: Option<String>,
    /// lines in the open month's file
    lines: usize,
    /// the head as last written to `audit/head`
    head: Head,
}

/// What `verify` found: lines read, lines that carry a link, lines that can't be read (the tail of one being
/// written when the process stopped, or one changed), and the breaks in the chain (none: it holds).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Verified {
    pub lines: usize,
    pub chained: usize,
    pub unreadable: usize,
    pub problems: Vec<String>,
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
        let key = crypt.as_ref().map(|c| c.subkey(CHAIN));
        // the files must reach the head left last time (checked before pruning, which may take its oldest month):
        // a trail that doesn't was cut while the database was down
        let c = crypt.as_deref();
        let found = match read_head(&dir, c) {
            Ok(Some(h)) => check_head(&dir, key.as_ref(), &h),
            Ok(None) => match head_now(&dir, key.as_ref(), c) {
                Ok((_, true)) => vec!["its head (audit/head) is missing: deleted?".to_string()],
                _ => vec![], // (an older Chronos's trail, or a new one)
            },
            Err(e) => vec![format!("its head (audit/head) can't be read: {e}")],
        };
        if !found.is_empty() {
            let why = format!("the security audit was cut or changed: {}; anchored anew", found.join("; "));
            crate::obs::log_line("ERROR", "security", &[("error", why.into())]);
        }
        prune(&dir, crate::disk::now_ms(), retention_ms);
        // (a month that can't be read doesn't stop the database: the chain then restarts, which `verify` says)
        let head = head_now(&dir, key.as_ref(), c).map(|(h, _)| h).unwrap_or_default();
        if let Err(e) = write_head(&dir, c, &head) {
            // (nor a head that can't be written: the next privileged action's line tries again)
            let why = format!("the security audit's head can't be written: {e}");
            crate::obs::log_line("ERROR", "security", &[("error", why.into())]);
        }
        let last = Some(head.link.clone()).filter(|l| !l.is_empty());
        let sink = Sink { dir, crypt, open: None, retention_ms, unsynced: false, key, last, lines: 0, head };
        *self.sink.lock().unwrap_or_else(|p| p.into_inner()) = Some(sink);
        Ok(())
    }

    /// A new `audit_retention`: the months now past it go.
    pub(crate) fn set_retention(&self, ms: u64) {
        if let Some(s) = self.sink.lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            s.retention_ms = ms;
            // the head's oldest month moves on with the pruning, so it isn't taken for months cut
            if prune(&s.dir, crate::disk::now_ms(), ms)
                && let Err(e) = s.reanchor()
            {
                let why = format!("the security audit's head can't be written: {e}");
                crate::obs::log_line("ERROR", "security", &[("error", why.into())]);
            }
        }
    }

    /// Records one privileged action by `actor` (empty is the database's own user), synced to disk before it returns.
    pub fn record(&self, actor: &str, action: &str, target: &str) {
        let _ = self.add(Event::now(actor, action, target, "", "ok"), true);
    }

    /// As `record`, with its outcome (`ok`, `failed`), saying whether its line reached the file (an in-memory
    /// trail's always does).
    pub(crate) fn try_record(&self, actor: &str, action: &str, target: &str, outcome: &str) -> io::Result<()> {
        self.add(Event::now(actor, action, target, "", outcome), true)
    }

    /// Checks the chain over the trail's lines (see the module docs). An in-memory trail has none.
    pub fn verify(&self) -> io::Result<Verified> {
        let sink = self.sink.lock().unwrap_or_else(|p| p.into_inner());
        match sink.as_ref() {
            Some(s) => verify_dir(&s.dir, s.crypt.as_deref()),
            None => {
                let lines = self.ring.lock().unwrap_or_else(|p| p.into_inner()).len();
                Ok(Verified { lines, ..Verified::default() })
            }
        }
    }

    /// Records a login or a token's use: by the name it gave (`actor`), how (`target`, like `postgres scram`), from
    /// `addr`, `ok` or not. Written at once, synced with the next privileged action (see the module docs).
    pub fn login(&self, actor: &str, target: &str, addr: Option<std::net::IpAddr>, ok: bool) {
        let addr = addr.map(|a| a.to_string()).unwrap_or_default();
        let outcome = if ok { "ok" } else { "refused" };
        let action = if ok { "login" } else { "login failed" };
        let _ = self.add(Event::now(actor, action, target, &addr, outcome), false);
    }

    fn add(&self, event: Event, sync: bool) -> io::Result<()> {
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
                    // (unless audit_required refuses it, the action goes ahead without its line: the operator
                    // hears of it)
                    crate::obs::log_line(
                        "ERROR",
                        "security",
                        &[("error", format!("the security audit file can't be written: {e}").into())],
                    );
                    return Err(e);
                }
                Ok(())
            }
            None => {
                let mut q = self.ring.lock().unwrap_or_else(|p| p.into_inner());
                if q.len() >= MAX {
                    q.pop_front();
                }
                q.push_back(event);
                Ok(())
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
    fn append(&mut self, e: &Event, mut sync: bool) -> io::Result<()> {
        let month = month_of(e.at);
        if self.open.as_ref().is_none_or(|(m, _)| *m != month) {
            if let Some((_, f)) = self.open.take() {
                if self.unsynced {
                    f.sync_data()?;
                }
            }
            let path = self.dir.join(format!("{month}.jsonl"));
            let fresh = !path.exists();
            let mut f = append_private(&path)?;
            // a line cut short (a crash, a full disk) ends where the next begins: it is closed first
            if !fresh && ends_torn(&path)? {
                f.write_all(b"\n")?;
            }
            self.lines = match fresh {
                true => 0,
                false => String::from_utf8_lossy(&fs::read(&path)?).lines().count(),
            };
            if fresh {
                crate::disk::sync_dir(&self.dir)?;
                // (months pruned: this line is synced and anchored, so the head's oldest month moves on now)
                sync |= prune(&self.dir, e.at, self.retention_ms);
            }
            self.open = Some((month, f));
        }
        // linked to the line stored before it (a new trail's first line: an empty link), and marked as written
        // with a head (see the module docs)
        let mut v = e.value();
        v["prev"] = self.last.clone().unwrap_or_default().into();
        v["anchored"] = true.into();
        let line = match &self.crypt {
            Some(c) => format!("enc:{}", to_hex(&c.seal(AAD, v.to_string().as_bytes()))),
            None => v.to_string(),
        };
        let (month, f) = self.open.as_mut().unwrap();
        if let Err(e) = f.write_all(format!("{line}\n").as_bytes()) {
            self.open = None; // (reopened, and its tail closed, at the next line)
            return Err(e);
        }
        self.lines += 1;
        let mine = link(self.key.as_ref(), &line);
        self.last = Some(mine.clone());
        if !sync {
            self.unsynced = true;
            return Ok(());
        }
        f.sync_data()?;
        self.unsynced = false;
        // synced: the head moves on to it
        self.head = Head { first: oldest(&self.dir), month: month.clone(), line: self.lines, link: mine };
        write_head(&self.dir, self.crypt.as_deref(), &self.head)
    }

    /// Rewrites the head after pruning: its oldest month is the oldest left, and if the month of its newest line
    /// went too, its newest line is the newest left (synced first).
    fn reanchor(&mut self) -> io::Result<()> {
        if !self.head.month.is_empty() && !self.dir.join(format!("{}.jsonl", self.head.month)).exists() {
            if let Some((_, f)) = &self.open
                && self.unsynced
            {
                f.sync_data()?;
                self.unsynced = false;
            }
            self.head = head_now(&self.dir, self.key.as_ref(), self.crypt.as_deref())?.0;
        }
        self.head.first = oldest(&self.dir);
        write_head(&self.dir, self.crypt.as_deref(), &self.head)
    }
}

/// The oldest month kept in `dir` (empty: none).
fn oldest(dir: &Path) -> String {
    months(dir).into_iter().next().map(|(m, _)| m).unwrap_or_default()
}

/// The head as the files in `dir` are now (at their newest line), and whether that line was written with a head.
fn head_now(dir: &Path, key: Option<&[u8; 32]>, crypt: Option<&Crypt>) -> io::Result<(Head, bool)> {
    let first = oldest(dir);
    for (month, path) in months(dir).into_iter().rev() {
        let text = match fs::read(&path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        if let Some((n, l)) = text.lines().enumerate().filter(|(_, l)| !l.is_empty()).last() {
            let marked = line_value(l, crypt).is_some_and(|v| v.get("anchored").is_some());
            return Ok((Head { first, month, line: n + 1, link: link(key, l) }, marked));
        }
    }
    Ok((Head { first, ..Head::default() }, false))
}

/// The head kept in `dir`; None if there is none (a trail an older Chronos wrote).
fn read_head(dir: &Path, crypt: Option<&Crypt>) -> io::Result<Option<Head>> {
    let bytes = match fs::read(dir.join(HEAD)) {
        Ok(b) => b,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    let plain = crate::crypt::open_file(crypt, bytes, "the security audit's head")?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "the security audit's head is corrupt");
    let v: serde_json::Value = serde_json::from_slice(&plain).map_err(|_| bad())?;
    let s = |k: &str| v.get(k).and_then(|x| x.as_str()).map(String::from).ok_or_else(bad);
    let line = v.get("line").and_then(|x| x.as_u64()).ok_or_else(bad)? as usize;
    Ok(Some(Head { first: s("first")?, month: s("month")?, line, link: s("link")? }))
}

/// Writes the head to `dir`, durably (sealed when the trail is encrypted).
fn write_head(dir: &Path, crypt: Option<&Crypt>, h: &Head) -> io::Result<()> {
    let plain = serde_json::json!({ "first": h.first, "month": h.month, "line": h.line, "link": h.link })
        .to_string()
        .into_bytes();
    let bytes = match crypt {
        Some(c) => c.seal_file(&plain),
        None => plain,
    };
    crate::disk::write_file(&dir.join(HEAD), &bytes)
}

/// Whether the files in `dir` reach head `h` (see the module docs): what doesn't, one problem each.
fn check_head(dir: &Path, key: Option<&[u8; 32]>, h: &Head) -> Vec<String> {
    let mut out = vec![];
    if !h.first.is_empty() && !dir.join(format!("{}.jsonl", h.first)).exists() {
        out.push(format!("month {} is gone, though its head keeps it (deleted, not pruned)", h.first));
    }
    if h.month.is_empty() {
        return out;
    }
    let text = match fs::read(dir.join(format!("{}.jsonl", h.month))) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(_) => {
            out.push(format!("month {}, which holds the newest line its head records, is gone", h.month));
            return out;
        }
    };
    match text.lines().nth(h.line.saturating_sub(1)) {
        None => out.push(format!(
            "{} has {} lines, its head records {}: lines were cut from its end",
            h.month,
            text.lines().count(),
            h.line
        )),
        Some(l) if link(key, l) != h.link => {
            out.push(format!("line {} of {}: not the line its head records (changed or replaced)", h.line, h.month))
        }
        Some(_) => {}
    }
    out
}

/// A stored line's JSON, opened with `crypt` when sealed; None if it can't be read.
fn line_value(line: &str, crypt: Option<&Crypt>) -> Option<serde_json::Value> {
    match (line.strip_prefix("enc:"), crypt) {
        (Some(hex), Some(c)) => from_hex(hex)
            .and_then(|b| c.open(AAD, &b, "a security audit line").ok())
            .and_then(|p| serde_json::from_slice(&p).ok()),
        (None, _) => serde_json::from_str(line).ok(),
        (Some(_), None) => None,
    }
}

/// Whether the file's last line has no newline (a write cut short).
fn ends_torn(path: &Path) -> io::Result<bool> {
    use std::io::{Read, Seek, SeekFrom};
    let mut f = File::open(path)?;
    if f.metadata()?.len() == 0 {
        return Ok(false);
    }
    f.seek(SeekFrom::End(-1))?;
    let mut b = [0];
    f.read_exact(&mut b)?;
    Ok(b[0] != b'\n')
}

/// A line's link: what the line stored after it carries as `prev`. Keyed with the chain's key when the trail is
/// encrypted (see the module docs).
fn link(key: Option<&[u8; 32]>, line: &str) -> String {
    let h = match key {
        Some(k) => blake3::keyed_hash(k, line.as_bytes()),
        None => blake3::hash(line.as_bytes()),
    };
    h.to_hex().to_string()
}

/// Walks the chain over the trail kept in `dir`, oldest line first (see the module docs and `Verified`).
pub(crate) fn verify_dir(dir: &Path, crypt: Option<&Crypt>) -> io::Result<Verified> {
    let key = crypt.map(|c| c.subkey(CHAIN));
    let mut out = Verified::default();
    // the link to the line before (None: the oldest line kept), and the one before that when the line before
    // couldn't be read (a line cut short: the next was linked past it)
    let (mut before, mut past): (Option<String>, Option<String>) = (None, None);
    let (mut begun, mut marked) = (false, false);
    for (month, path) in months(dir) {
        let text = match fs::read(&path) {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e),
        };
        for (n, line) in text.lines().enumerate().filter(|(_, l)| !l.is_empty()) {
            out.lines += 1;
            let at = format!("line {} of {month}", n + 1);
            let value = line_value(line, crypt);
            let mine = link(key.as_ref(), line);
            let Some(v) = value.filter(|v| v.get("at").is_some_and(|a| a.is_u64())) else {
                out.unreadable += 1;
                past = past.or(before.take());
                before = Some(mine);
                continue;
            };
            marked |= v.get("anchored").is_some();
            match v.get("prev").and_then(|p| p.as_str()) {
                Some(prev) => {
                    out.chained += 1;
                    begun = true;
                    let fits = |l: &Option<String>| l.as_deref() == Some(prev);
                    if before.is_some() && !fits(&before) && !fits(&past) {
                        out.problems.push(format!(
                            "{at}: its link doesn't match the line before it (a line was removed, changed or moved)"
                        ));
                    }
                }
                None if begun => out.problems.push(format!("{at}: a line without a link after the chain began")),
                None => {}
            }
            if crypt.is_some() && begun && !line.starts_with("enc:") {
                out.problems.push(format!("{at}: a line in the clear in an encrypted trail"));
            }
            before = Some(mine);
            past = None;
        }
    }
    // the files must reach the head (see the module docs)
    match read_head(dir, crypt) {
        Ok(Some(h)) => out.problems.extend(check_head(dir, key.as_ref(), &h)),
        Ok(None) if marked => out.problems.push("its head (audit/head) is missing: deleted?".into()),
        Ok(None) => {} // (an older Chronos's trail: as before)
        Err(e) => out.problems.push(format!("its head (audit/head) can't be read: {e}")),
    }
    Ok(out)
}

/// `verify` for the folder `dir`, read from its files only (as `export`); an encrypted folder needs its `key`.
pub fn verify(dir: &Path, key: Option<&[u8; 32]>) -> io::Result<Verified> {
    let crypt = crate::crypt::setup(dir, key, false)?;
    verify_dir(&dir.join("audit"), crypt.as_ref())
}

fn append_private(path: &Path) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    fs::OpenOptions::new().create(true).append(true).mode(0o600).open(path)
}

/// Removes the months' files of `dir` that end before `now - retention_ms` (0 keeps every month); whether any went.
fn prune(dir: &Path, now: u64, retention_ms: u64) -> bool {
    if retention_ms == 0 {
        return false;
    }
    let cutoff = now.saturating_sub(retention_ms);
    let mut gone = false;
    for (month, path) in months(dir) {
        if month_end(&month).is_some_and(|end| end <= cutoff) {
            gone |= fs::remove_file(path).is_ok();
        }
    }
    gone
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
