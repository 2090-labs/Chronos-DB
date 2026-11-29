//! The background scrub: every `scrub_interval` (`ALTER SYSTEM SET scrub_interval = '7 days'`; off by default) a
//! running database re-reads every page any world, reader or kept history still needs, checking each against its
//! hash, and every log record against its checksum, as `VERIFY DATABASE` does, but slowly (`scrub_mb_per_sec`, 10 MB
//! a second by default) and without holding up checkpoints: the pages to read are listed under the checkpoint lock,
//! then read without it. It reports, never repairs: `SHOW METRICS` (`scrub_last_run`, `scrub_errors`,
//! `scrub_pages`, `scrub_running`) and a structured log line per bad page or log record (`event=scrub_corrupt`) and
//! per run (`event=scrub_done`). What to do about what it finds is the runbook in docs/operations.md ("When a page is
//! corrupt").
//!
//! When the next run is due is kept in the folder (`scrub_last`), so restarts don't put it off. A database closed
//! mid-run runs it again at its next open. Not scrubbed: a cloud-backed database (reading every page would download
//! the bucket), and the log segment being written (read up to its first frame that doesn't read whole, which may be
//! mid-write; it is checked once it's sealed). A page that cleanup freed while the scrub was reading isn't a fault:
//! one that can't be found after a cleanup ran is let go, so a page lost at that moment waits for the next run.

use crate::sync::Arc;
use crate::sync::atomic::AtomicBool;
use crate::{Core, Setting, disk, obs, prolly};
use std::io;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

/// How fast the scrub reads with `scrub_mb_per_sec` unset, in MB a second.
pub const DEFAULT_MB_PER_SEC: u64 = 10;

/// The file in the folder that says when the scrub last ran (see `State`).
const LAST: &str = "scrub_last";

/// How often the scrub's thread looks at the clock and the setting.
const TICK: Duration = Duration::from_secs(1);

/// How long the scrub's thread sleeps at a time: a database closing waits for it at most this long (every open and
/// close of a folder starts and joins it).
const SLICE: Duration = Duration::from_millis(50);

/// Sleeps `d`, in slices, waking early once `stop` is set.
#[cfg_attr(feature = "shuttle", allow(dead_code))]
fn nap(d: Duration, stop: &AtomicBool) {
    let began = Instant::now();
    while !stop.load(Ordering::Relaxed) && began.elapsed() < d {
        std::thread::sleep(SLICE.min(d.saturating_sub(began.elapsed())));
    }
}

/// Bad pages and log records logged one by one, per run (the count goes on past them).
const LOGGED: usize = 20;

/// What a scrub run read and found.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Scrubbed {
    pub pages: usize,
    pub bytes: u64,
    pub log_records: u64,
    /// each bad page or log record, with what was wrong
    pub errors: Vec<String>,
    /// whether it stopped before the end, because the database closed
    pub stopped: bool,
}

/// What `scrub_last` holds: when the next interval counts from (the end of the last run, or when the scrub was first
/// turned on), and the last run's end and the bad pages and records it found.
#[derive(Clone, Copy, Default)]
struct State {
    from: u64,
    ran: u64,
    errors: u64,
}

impl State {
    #[cfg_attr(feature = "shuttle", allow(dead_code))]
    fn load(dir: &Path) -> State {
        let v: serde_json::Value = std::fs::read_to_string(dir.join(LAST))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        let n = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0);
        State { from: n("from"), ran: n("ran"), errors: n("errors") }
    }

    fn save(&self, dir: &Path) {
        let v = serde_json::json!({"from": self.from, "ran": self.ran, "errors": self.errors});
        if let Err(e) = disk::write_file(&dir.join(LAST), v.to_string().as_bytes()) {
            obs::log_line("WARN", "persist_failed", &[("what", "scrub schedule".into()), ("error", format!("{e}"))]);
        }
    }
}

/// Reads at a steady `rate` bytes a second: `wait` sleeps until the bytes read so far are due, in slices, so a
/// database closing isn't held up.
struct Pace {
    began: Instant,
    rate: u64,
    read: u64,
}

impl Pace {
    /// Counts `n` more bytes read and waits until they're due; false if `stop` was set meanwhile.
    fn wait(&mut self, n: u64, stop: Option<&AtomicBool>) -> bool {
        self.read += n;
        let due = Duration::from_secs_f64(self.read as f64 / self.rate.max(1) as f64);
        loop {
            if stop.is_some_and(|s| s.load(Ordering::Relaxed)) {
                return false;
            }
            let now = self.began.elapsed();
            if now >= due {
                return true;
            }
            std::thread::sleep((due - now).min(SLICE));
        }
    }
}

/// Starts the scrub's thread for an open database folder: it wakes every `TICK` and runs a scrub when one is due,
/// until `stop`. None in memory, for a cloud-backed database, and under the simulator.
#[cfg(feature = "shuttle")]
pub(crate) fn start(_core: Arc<Core>, _stop: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    None
}

/// Starts the scrub's thread for an open database folder: it wakes every `TICK` and runs a scrub when one is due,
/// until `stop`. None in memory, for a cloud-backed database, and under the simulator.
#[cfg(not(feature = "shuttle"))]
pub(crate) fn start(core: Arc<Core>, stop: Arc<AtomicBool>) -> Option<std::thread::JoinHandle<()>> {
    let dir = core.log.as_ref()?.dir.clone();
    if core.remote().is_some() {
        return None;
    }
    let mut st = State::load(&dir);
    core.metrics.scrub_last_ms.store(st.ran, Ordering::Relaxed);
    core.metrics.scrub_errors.store(st.errors, Ordering::Relaxed);
    let t = std::thread::Builder::new().name("chronos-scrub".into()).spawn(move || {
        while !stop.load(Ordering::Relaxed) {
            nap(TICK, &stop);
            let every = core.setting(Setting::ScrubInterval);
            if every == 0 || stop.load(Ordering::Relaxed) {
                continue;
            }
            let now = disk::now_ms();
            if st.from == 0 {
                // just turned on: the first run is one interval from now
                st.from = now;
                st.save(&dir);
                continue;
            }
            if now < st.from.saturating_add(every) {
                continue;
            }
            match core.scrub_run(Some(&*stop)) {
                Ok(r) if r.stopped => break, // (closing: due still, so the next open runs it)
                Ok(r) => {
                    let end = disk::now_ms();
                    st = State { from: end, ran: end, errors: r.errors.len() as u64 };
                    st.save(&dir);
                }
                Err(e) => {
                    // (couldn't list the pages or the log: tried again in an interval, not every second)
                    obs::log_line("ERROR", "scrub_failed", &[("error", format!("{e}"))]);
                    st.from = disk::now_ms();
                    st.save(&dir);
                }
            }
        }
    });
    t.ok()
}

impl Core {
    /// Runs one scrub now, at `scrub_mb_per_sec`, and reports it as the background scrub does (`SHOW METRICS`,
    /// the log). In memory, nothing to read.
    pub fn scrub(&self) -> io::Result<Scrubbed> {
        let r = self.scrub_run(None)?;
        if let Some(log) = &self.log {
            let end = disk::now_ms();
            State { from: end, ran: end, errors: r.errors.len() as u64 }.save(&log.dir);
        }
        Ok(r)
    }

    /// One scrub, stopping early if `stop` is set; records its metrics and log lines.
    fn scrub_run(&self, stop: Option<&AtomicBool>) -> io::Result<Scrubbed> {
        self.metrics.scrub_running.store(1, Ordering::Relaxed);
        let r = self.scrub_pass(stop);
        self.metrics.scrub_running.store(0, Ordering::Relaxed);
        let r = r?;
        if r.stopped {
            return Ok(r);
        }
        for e in r.errors.iter().take(LOGGED) {
            obs::log_line("ERROR", "scrub_corrupt", &[("error", e.clone())]);
        }
        obs::log_line(
            if r.errors.is_empty() { "INFO" } else { "ERROR" },
            "scrub_done",
            &[
                ("pages", r.pages.to_string()),
                ("bytes", r.bytes.to_string()),
                ("log_records", r.log_records.to_string()),
                ("errors", r.errors.len().to_string()),
            ],
        );
        let m = &self.metrics;
        m.scrub_last_ms.store(disk::now_ms(), Ordering::Relaxed);
        m.scrub_errors.store(r.errors.len() as u64, Ordering::Relaxed);
        m.scrub_pages.store(r.pages as u64, Ordering::Relaxed);
        Ok(r)
    }

    fn scrub_pass(&self, stop: Option<&AtomicBool>) -> io::Result<Scrubbed> {
        let mut out = Scrubbed::default();
        let (Some(log), Some(pages)) = (&self.log, &self.pages) else { return Ok(out) };
        if self.remote().is_some() {
            return Err(io::Error::other(
                "a cloud-backed database isn't scrubbed: reading every page would download the bucket",
            ));
        }
        let mb = match self.setting(Setting::ScrubMbPerSec) {
            0 => DEFAULT_MB_PER_SEC,
            v => v,
        };
        let mut pace = Pace { began: Instant::now(), rate: mb.saturating_mul(1 << 20), read: 0 };
        let gcs = self.metrics.gcs.load(Ordering::Relaxed);
        let (live, bad) = {
            let _one = log.ckpt.lock().unwrap(); // (the roots and their pages as of one moment: no cleanup meanwhile)
            let (mut roots, history) = self.roots()?;
            roots.extend(history);
            prolly::reachable_round(pages, &roots)
        };
        let unread: std::collections::HashSet<_> = bad.iter().map(|(h, _)| *h).collect();
        out.errors.extend(bad.into_iter().map(|(_, e)| e.to_string()));
        for h in live.iter().filter(|h| !unread.contains(*h)) {
            match pages.check(h) {
                Ok(n) => {
                    out.pages += 1;
                    out.bytes += n;
                    if !pace.wait(n, stop) {
                        out.stopped = true;
                        return Ok(out);
                    }
                }
                // (freed by a cleanup since the pages were listed, most likely: not a fault)
                Err(e) if e.kind() == io::ErrorKind::NotFound && self.metrics.gcs.load(Ordering::Relaxed) != gcs => {}
                Err(e) => {
                    let e = match e.kind() {
                        io::ErrorKind::NotFound => format!("{e}; its pack is corrupt or lost"),
                        _ => e.to_string(),
                    };
                    out.errors.push(e);
                }
            }
        }
        let mut stopped = false;
        let (records, bad) = disk::scrub_log(&log.dir, log.crypt.as_deref(), &mut |n: u64| {
            stopped = !pace.wait(n, stop);
            !stopped
        })?;
        out.log_records = records;
        out.errors.extend(bad);
        out.stopped = stopped;
        Ok(out)
    }
}
