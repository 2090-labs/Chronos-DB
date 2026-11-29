//! `chronos verify <folder> --salvage <new folder>`: what can still be read of a damaged database, copied into a new
//! one. A page that is missing or fails its hash stops any read that reaches it, so a database with one opens but
//! some tables can't be read; salvage reads every world's tree round its bad pages (see `prolly::salvage`) and writes
//! every entry it could read into a fresh folder, world by world, with a report of what was lost.
//!
//! The damaged folder is only read: it is copied first (under its lock, so nothing writes it meanwhile) and the copy
//! is opened, replayed and read, then removed. Nothing is repaired in place.
//!
//! What it can't help: a manifest or a log record that fails its checksum (the database doesn't open at all; restore
//! a backup). A lost page held a range of keys: the rows there are gone, and with them maybe some of a table's
//! index entries or its schema row, so check the new folder (`chronos verify`, and the constraints) before using it.
//! Limit: it holds every world's readable entries in memory at once; a database bigger than memory needs a streamed
//! version (one world, one range at a time).

use crate::{Core, Db, MAIN, Open, Recovering, Val};
use std::collections::{BTreeMap, BTreeSet};
use std::io;
use std::path::Path;

/// One world's salvage: rows written, and the key ranges of the pages that couldn't be read.
pub struct WorldSalvage {
    pub world: String,
    pub rows: usize,
    /// per lost page: its keys, after the first (exclusive, none: from the start) up to the second (none: the end)
    pub lost: Vec<(Option<String>, Option<String>)>,
}

/// What a salvage did.
pub struct Salvage {
    pub worlds: Vec<WorldSalvage>,
    /// pages that couldn't be read, each once (a page several worlds share is lost to each)
    pub pages_lost: usize,
    /// worlds that couldn't be made in the new folder, and why
    pub skipped: Vec<String>,
}

impl Salvage {
    /// Whether anything was lost.
    pub fn whole(&self) -> bool {
        self.pages_lost == 0 && self.skipped.is_empty()
    }
}

/// Rows written to the new folder at a time.
const BATCH: usize = 1000;

impl Core {
    /// World `b` as far as it can be read: its tree round the pages that can't be (see `prolly::salvage`), with the
    /// writes since the last checkpoint over it; and the lost pages, with the keys each held.
    fn salvage_world(&self, b: &str) -> crate::Result<(BTreeMap<String, Val>, crate::prolly::Salvaged)> {
        Ok(self.salvage_state(self.branch(b)?.snapshot()))
    }

    /// World `b`'s fork point (what it merges against: its parent as it was when `b` was made, moved on by partial
    /// merges), as far as it can be read, as `salvage_world` reads the world itself.
    fn salvage_base(&self, b: &str) -> crate::Result<(BTreeMap<String, Val>, crate::prolly::Salvaged)> {
        Ok(self.salvage_state(self.branch(b)?.base()))
    }

    /// World `b`'s fork point made what it holds now: a salvaged world given its old base (see `copy_worlds`), so a
    /// merge of it judges its own changes, not what its parent did since. Written with the checkpoint salvage ends on.
    fn base_here(&self, b: &str) -> crate::Result<()> {
        let br = self.branch(b)?;
        *br.base.write().unwrap() = br.snapshot();
        Ok(())
    }

    /// Every sequence counter of `from` (its highest step handed out, and its origin), logged here: they live in no
    /// world's tree, so copying rows alone would start every sequence and SERIAL over.
    fn restore_counters(&self, from: &Core) {
        let theirs: Vec<(String, (i64, Option<String>))> =
            from.counters.lock().unwrap().iter().map(|(n, c)| (n.clone(), c.clone())).collect();
        let mut pos = 0;
        let mut all = self.counters.lock().unwrap();
        for (name, c) in theirs {
            pos = self.append(self.record(|| crate::Op::Seq(name.as_str(), c.0, c.1.as_deref())));
            all.insert(name, c);
        }
        drop(all);
        if let Some(log) = &self.log {
            log.sync(pos);
        }
    }

    /// World `b`'s metadata whole, keys only the database sets too (its owner, expiry, pin, scope, tenant: `World`'s
    /// `meta` leaves those out), less what names the old folder's trees and history (its pinned roots and named
    /// moments), which the new folder hasn't got.
    fn salvage_meta(&self, b: &str) -> serde_json::Value {
        let all = self.branches.read().unwrap();
        let Some(e) = all.get(b) else { return serde_json::Value::Null };
        let mut meta = e.br.info.read().unwrap().meta.clone();
        meta.remove(crate::durable::PINS);
        meta.remove(crate::agents::CHECKPOINTS);
        serde_json::Value::Object(meta)
    }

    fn salvage_state(&self, s: crate::State) -> (BTreeMap<String, Val>, crate::prolly::Salvaged) {
        let mut tree = match (self.tree(&s), &self.pages) {
            (Some(t), Some(p)) => crate::prolly::salvage(p, t),
            _ => crate::prolly::Salvaged::default(),
        };
        let mut rows: BTreeMap<String, Val> = std::mem::take(&mut tree.entries).into_iter().collect();
        for (k, v) in s.over.iter() {
            match v {
                Some(v) => rows.insert(k.to_string(), v.clone()),
                None => rows.remove(&**k),
            };
        }
        (rows, tree)
    }
}

/// Copies what can be read of the database folder `from` into `to` (a new or empty folder), world by world. `key`
/// opens an encrypted folder; the new one is encrypted with it too. `from` is only read.
pub fn salvage(from: &Path, to: &Path, key: Option<[u8; 32]>) -> io::Result<Salvage> {
    if !from.join("manifest").exists() {
        return Err(io::Error::other(format!(
            "{} is not a Chronos database folder: it has no manifest",
            from.display()
        )));
    }
    if std::fs::read_dir(to).is_ok_and(|mut d| d.next().is_some()) {
        return Err(io::Error::other(format!("{} is not empty: salvage into a new folder", to.display())));
    }
    let name = to.file_name().ok_or_else(|| io::Error::other(format!("{} is not a folder name", to.display())))?;
    let copy = to.with_file_name(format!(".{}.damaged-copy", name.to_string_lossy()));
    let _ = std::fs::remove_dir_all(&copy);
    {
        // (its LOCK is there already: taking it changes no file, and keeps a process from opening it meanwhile)
        let _lock = crate::disk::lock(from)?;
        crate::disk::copy_database(from, &copy, None, None)?;
    }
    let out = (|| {
        let open = Open { key, ..Default::default() };
        let old = Db::open_with(&copy, &open).map_err(|e| {
            io::Error::other(format!(
                "{} doesn't open ({e}): its manifest or log is damaged, which salvage can't read round; restore a \
                 backup",
                from.display()
            ))
        })?;
        let new = Db::open_with(to, &open)?;
        let r = copy_worlds(&old, &new);
        drop(new);
        drop(old);
        r
    })();
    let _ = std::fs::remove_dir_all(&copy);
    out
}

/// Every world of `old` (parents before their forks) into `new`, as far as it can be read.
fn copy_worlds(old: &Db, new: &Db) -> io::Result<Salvage> {
    let err = |e: crate::Error| io::Error::other(e.to_string());
    let mut worlds = old.worlds();
    worlds.retain(|w| !old.private_world(&w.name));
    worlds.sort_by(|a, b| (a.depth, &a.name).cmp(&(b.depth, &b.name)));
    let mut report = Salvage { worlds: vec![], pages_lost: 0, skipped: vec![] };
    let mut pages = BTreeSet::new();
    // each world's rows as written in the new folder, for its forks to start from
    let mut made: BTreeMap<String, BTreeMap<String, Val>> = BTreeMap::new();
    // each world's expiry, set once every world's rows are back: one that passed while the database was closed
    // would refuse the writes that put its rows (and its forks' fork points) back
    let mut expiries: Vec<(String, serde_json::Value)> = vec![];
    let _back = Recovering::enter(); // rows put back: main's protection lets them through
    new.core.restore_counters(&old.core); // (sequences go on from where they were, not from their start)
    for w in worlds {
        let (rows, tree) = old.core.salvage_world(&w.name).map_err(err)?;
        pages.extend(tree.lost.iter().map(|(h, ..)| *h));
        let lost: Vec<(Option<String>, Option<String>)> = tree.lost.into_iter().map(|(_, a, b)| (a, b)).collect();
        let parent = w.parent.clone().unwrap_or_else(|| MAIN.to_string());
        let start = match w.name == MAIN {
            true => BTreeMap::new(),
            false => {
                let mut meta = old.core.salvage_meta(&w.name);
                if let Some(x) = meta.as_object_mut().and_then(|m| m.remove(crate::agents::EXPIRES)) {
                    expiries.push((w.name.clone(), x));
                }
                if let Err(e) = new.core.restore_fork(&parent, &w.name, meta) {
                    report.skipped.push(format!("world {}: {e}", w.name));
                    continue;
                }
                // its fork point first, made its base: forked from its parent as that is now, a row its parent
                // changed since would read as the world's own change and be undone by its merge
                let (base, base_tree) = old.core.salvage_base(&w.name).map_err(err)?;
                pages.extend(base_tree.lost.iter().map(|(h, ..)| *h));
                let base_lost: Vec<(Option<String>, Option<String>)> =
                    base_tree.lost.into_iter().map(|(_, a, b)| (a, b)).collect();
                let parent_now = made.get(&parent).cloned().unwrap_or_default();
                put(new, &w.name, &parent_now, &base, &base_lost).map_err(err)?;
                new.core.base_here(&w.name).map_err(err)?;
                base
            }
        };
        put(new, &w.name, &start, &rows, &lost).map_err(err)?;
        report.worlds.push(WorldSalvage { world: w.name.clone(), rows: rows.len(), lost });
        made.insert(w.name, rows);
    }
    for (w, x) in expiries {
        new.core
            .put_meta(&w, |m| {
                m.insert(crate::agents::EXPIRES.into(), x);
                Ok(())
            })
            .map_err(err)?;
    }
    report.pages_lost = pages.len();
    new.core.checkpoint()?;
    Ok(report)
}

/// Writes to world `world` what turns `from` (what it holds) into `to`: what `to` has that `from` hasn't, or has
/// otherwise; and what `from` has that `to` hasn't, outside the ranges `to` lost (there, what `from` had stays: better
/// a row it may not have had than none it had).
fn put(
    new: &Db,
    world: &str,
    from: &BTreeMap<String, Val>,
    to: &BTreeMap<String, Val>,
    lost: &[(Option<String>, Option<String>)],
) -> crate::Result<()> {
    let in_lost =
        |k: &str| lost.iter().any(|(a, b)| a.as_deref().is_none_or(|a| k > a) && b.as_deref().is_none_or(|b| k <= b));
    let mut writes: Vec<(String, Option<String>)> = to
        .iter()
        .filter(|(k, v)| from.get(*k) != Some(*v))
        .map(|(k, v)| (k.clone(), Some(v.to_string())))
        .collect();
    writes.extend(from.keys().filter(|k| !to.contains_key(*k) && !in_lost(k)).map(|k| (k.clone(), None)));
    for chunk in writes.chunks(BATCH) {
        let batch: Vec<(&str, Option<&str>)> = chunk.iter().map(|(k, v)| (k.as_str(), v.as_deref())).collect();
        new.core.write(world, &batch)?;
    }
    Ok(())
}

/// The report `chronos verify --salvage` prints.
pub fn report(s: &Salvage, to: &Path) -> String {
    let mut out = vec![];
    for w in &s.worlds {
        out.push(format!("{}: {} rows", w.world, w.rows));
        for (a, b) in &w.lost {
            let from = a.as_deref().map_or("the start".to_string(), |a| format!("after {a}"));
            let upto = b.as_deref().map_or("the end".to_string(), |b| format!("up to {b}"));
            out.push(format!("  lost: the keys {from}, {upto}"));
        }
    }
    for s in &s.skipped {
        out.push(format!("not made: {s}"));
    }
    out.push(match s.whole() {
        true => format!("nothing was lost: every page read back whole; the copy is in {}", to.display()),
        false => format!(
            "{} page(s) couldn't be read; what could is in {}. Check it before using it (chronos verify {}): a lost \
             range may have held a table's schema or index entries as well as rows",
            s.pages_lost,
            to.display(),
            to.display()
        ),
    });
    out.join("\n")
}
