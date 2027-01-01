//! Live worlds: a world that follows its parent as it moves, its own changes kept on top, with no REBASE to run.
//! Beside a database a folder is attached to (`chronos serve --follow`), production's changes reach main as they
//! commit, and go on from there into every live world.
//!
//!   production ─(logical decoding: `attach::follow`)─> main ─(`Core::keep_live`)─> each live world
//!
//! Bringing a world up is a rebase (`Core::rebase`) that a conflict doesn't stop. Per row:
//!
//!   only the parent changed it            ─> the world takes the parent's
//!   only the world changed it             ─> the world's stays, on the parent as it is now
//!   both, to the same row                 ─> nothing of the world's is left to merge
//!   both, differently: a conflict         ─> the world's stays, and so does the row's old fork point
//!
//! That last part is the flag. The world's fork point moves on to the parent for every row but those in conflict,
//! which keep the value both sides started from. So the row is still changed on both sides for everything that looks:
//! a merge is refused for it (40001) or settles it as asked, a dry run shows it, a merge policy judges it, and no
//! merge can write over the parent's change without someone having said so. `REBASE WORLD w RESOLVE (...)` settles it
//! in the world.
//!
//! How: mostly by the parent's changes alone (`Core::follow_changes`): each row it changed since the fork point goes
//! into the world as it is, with the world's own index and constraint rows for it. That costs what the parent changed,
//! whatever the world changed itself (a migration that filled a column of a million rows). Where the parent changed a
//! table's definition, or anything else that isn't a row, the two are merged whole, as a rebase does (`merge_locked`).
//!
//! What bringing a world up never does: write the parent (so never the attached database), or go round a check. A
//! world waiting for a person (a merge held, a proposal open) stays as that person sees it, and follows again after.
//! What can't be brought up as a whole (rows both added under one unique value, a row whose parent row is gone)
//! leaves the world as it was, blocked, saying why, and is tried again when either side moves.
//!
//! A world that checks its reads (see `stale`) decided on what it read. Rows it read that the parent changed come in
//! all the same, but first why goes in its metadata (`READS`), and its merge is held for that as for any stale read.
//!
//! The world's version stays: a version is what someone saw of its own changes, and those are as they were.

use crate::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use crate::sync::{Arc, Mutex};
use crate::{
    Change, Core, Disposition, Error, MAIN, Merged, Publish, Resolve, Resolved, Result, State, Val, View, agents, attach,
    json_object, lock, reserved_table, sql,
};
use serde_json::{Map, Value as Json, json};
use std::collections::{HashMap, HashSet};

/// Metadata key marking a live world.
pub(crate) const LIVE: &str = "_sonos_live";
/// Metadata key: why a live world's merge is to be held for what it read, though its fork point has moved on past it
/// (a list of reasons, as `stale` gives them).
pub(crate) const READS: &str = "_sonos_live_reads";
/// Reasons `READS` keeps; past it, it holds the merge just the same.
const MOST_READS: usize = 20;
/// Conflicts `live_status` lists at most (it counts them all).
const SHOWN: usize = 100;

/// What this process knows of its live worlds.
pub(crate) struct Live {
    /// there may be one: false lets the timer pass without looking at every world
    any: AtomicBool,
    /// one bringing-up at a time
    turn: Mutex<()>,
    /// main has an attached table's new columns and not yet its rows (see `Core::hold_live`)
    landing: AtomicBool,
    worlds: Mutex<HashMap<String, Seen>>,
    /// when the attached database's changes were last read, all of them (ms since 1970; 0: never by this process)
    followed: AtomicU64,
    /// why they can't be read now
    failing: Mutex<Option<String>>,
    /// always merge whole (a test's: see `Core::live_whole`)
    whole: AtomicBool,
}

impl Default for Live {
    fn default() -> Live {
        Live {
            any: AtomicBool::new(true), // (a folder just opened may hold some)
            turn: Default::default(),
            landing: AtomicBool::new(false),
            worlds: Default::default(),
            followed: AtomicU64::new(0),
            failing: Default::default(),
            whole: AtomicBool::new(false),
        }
    }
}

/// Held by a refresh of an attached database: once it ends, however it does, live worlds move again.
pub(crate) struct Landing<'a>(pub(crate) &'a Core);

impl Drop for Landing<'_> {
    fn drop(&mut self) {
        self.0.live.landing.store(false, Ordering::Relaxed);
    }
}

/// A live world as it was last brought up, by its ID.
#[derive(Clone, Default)]
struct Seen {
    /// its parent's stamp and its own then
    stamps: (u64, u64),
    at: u64,
    /// why it couldn't be, if so
    why: Option<String>,
}

/// `live` in a new world's metadata, as the database's own key.
pub(crate) fn from_meta(meta: &mut Map<String, Json>) -> Result<()> {
    match meta.remove("live") {
        None | Some(Json::Bool(false)) => {}
        Some(Json::Bool(true)) => {
            meta.insert(LIVE.into(), Json::Bool(true));
        }
        Some(_) => return Err(crate::bad_meta("live must be true or false".into())),
    }
    Ok(())
}

/// The reasons `READS` keeps in `meta`.
pub(crate) fn reads_noted(meta: &Map<String, Json>) -> Vec<String> {
    let all = meta.get(READS).and_then(Json::as_array);
    all.into_iter().flatten().filter_map(|r| r.as_str().map(String::from)).collect()
}

/// Whether every one of `reasons` is in `meta` already (or it keeps no more).
pub(crate) fn all_noted(meta: &Map<String, Json>, reasons: &[String]) -> bool {
    let noted = reads_noted(meta);
    noted.len() >= MOST_READS || reasons.iter().all(|r| noted.contains(r))
}

impl Core {
    /// Makes world `b` live, or stops it following (from `set_meta`). Stopped, it stays where it is, its conflicts
    /// conflicts.
    pub(crate) fn set_live(&self, b: &str, on: Json) -> Result<()> {
        match on {
            Json::Bool(true) if b == MAIN => return Err(crate::bad_meta("main has no parent to follow".into())),
            Json::Bool(true) => {
                self.set_reserved(b, LIVE, Some(Json::Bool(true)))?;
                self.live.any.store(true, Ordering::Relaxed);
            }
            Json::Bool(false) => self.set_reserved(b, LIVE, None)?,
            _ => return Err(crate::bad_meta("live must be true or false".into())),
        }
        Ok(())
    }

    pub(crate) fn live_born(&self, b: &str) {
        if self.branch(b).is_ok_and(|br| br.info.read().unwrap().meta.contains_key(LIVE)) {
            self.live.any.store(true, Ordering::Relaxed);
        }
    }

    /// Whether a live world may be open: what follows an attached database looks more often then.
    pub fn any_live(&self) -> bool {
        self.live.any.load(Ordering::Relaxed)
    }

    /// The attached database's changes were read, all of them, at `at`; or couldn't be, and why.
    pub(crate) fn followed(&self, how: std::result::Result<u64, &str>) {
        *lock(&self.live.failing) = how.err().map(String::from);
        if let Ok(at) = how {
            self.live.followed.store(at, Ordering::Relaxed);
        }
    }

    /// A refresh is about to give main an attached table's new columns, whose values come after, in another write: no
    /// live world is brought up between the two (`Landing`, which the refresh holds, ends it), where a row it changed
    /// would be in conflict with the values alone. Waits for the one being brought up.
    pub(crate) fn hold_live(&self) {
        let _turn = lock(&self.live.turn);
        self.live.landing.store(true, Ordering::Relaxed);
    }

    /// Brings every live world whose parent moved up to it (see the module docs), parents before their children.
    /// What was done: each world with the rows it took, or why it couldn't. Nothing for a world already there, or
    /// refused as it was the last time with neither side moved since.
    pub fn keep_live(&self) -> Vec<(String, std::result::Result<usize, String>)> {
        if !self.any_live() {
            return vec![];
        }
        let _turn = lock(&self.live.turn);
        if self.live.landing.load(Ordering::Relaxed) {
            return vec![]; // (at the next look, which is soon)
        }
        // (cleared before looking: a world made live meanwhile sets it again)
        self.live.any.store(false, Ordering::Relaxed);
        let mut worlds: Vec<(usize, String, String)> = {
            let m = self.branches.read().unwrap();
            m.iter()
                .filter(|(n, e)| !n.starts_with("_tx_") && e.br.info.read().unwrap().meta.contains_key(LIVE))
                .filter_map(|(n, e)| Some((e.depth, n.clone(), e.parent.clone()?)))
                .collect()
        };
        if worlds.is_empty() {
            lock(&self.live.worlds).clear();
            return vec![];
        }
        self.live.any.store(true, Ordering::Relaxed);
        worlds.sort();
        let (mut out, mut open) = (vec![], HashSet::new());
        for (_, w, parent) in worlds {
            let (Ok(br), Ok(p)) = (self.branch(&w), self.branch(&parent)) else { continue };
            let id = br.info.read().unwrap().id.clone();
            open.insert(id.clone());
            let now = || (p.stamp.load(Ordering::Relaxed), br.stamp.load(Ordering::Relaxed));
            let stamps = now(); // before: what lands meanwhile is for the next look
            let seen = lock(&self.live.worlds).get(&id).cloned();
            if let Some(s) = &seen
                && s.stamps.0 == stamps.0
                && (s.why.is_none() || s.stamps.1 == stamps.1)
                && s.why.as_deref() != Some(PAUSED)
            {
                continue;
            }
            let done = match self.waiting(&w) {
                true => Err(PAUSED.to_string()),
                false => self.bring_up(&w).map_err(|e| said(&e)),
            };
            let why = done.as_ref().err().cloned();
            // (its own stamp as this left it: only a write of someone else's is news. Refused, as it was before: a write
            // that landed since may be what lets it through, and is looked at next time)
            let own = if why.is_some() { stamps.1 } else { br.stamp.load(Ordering::Relaxed) };
            let at = match why.is_none() {
                true => crate::now_ms(),
                false => seen.as_ref().map_or(0, |s| s.at),
            };
            let again = seen.is_some_and(|s| s.why == why && why.is_some());
            lock(&self.live.worlds).insert(id, Seen { stamps: (stamps.0, own), at, why });
            if !again && !matches!(done, Ok(0)) {
                out.push((w, done));
            }
        }
        lock(&self.live.worlds).retain(|id, _| open.contains(id));
        out
    }

    /// Whether world `b` waits for a person: its merge is held for review, or proposed.
    fn waiting(&self, b: &str) -> bool {
        self.branch(b).is_ok_and(|br| br.info.read().unwrap().meta.contains_key(agents::REVIEW))
            || self.frozen(b).is_err()
    }

    /// Brings live world `b` up to its parent as it is now. Returns the rows it took.
    fn bring_up(&self, b: &str) -> Result<usize> {
        // (what it read that is gone goes in its metadata first, and the world up after: stopped between the two, its
        // merge is held for nothing worse than a change it hasn't taken yet)
        for _ in 0..5 {
            match self.rebase_as(b, &Default::default(), true)? {
                Ok(n) => return Ok(n),
                Err(reasons) => self.put_meta(b, |meta| {
                    let mut all = reads_noted(meta);
                    for r in reasons {
                        if all.len() < MOST_READS && !all.contains(&r) {
                            all.push(r);
                        }
                    }
                    meta.insert(READS.into(), json!(all));
                    Ok(())
                })?,
            }
        }
        Err(Error::Constraint {
            code: "40001",
            message: format!("{b}'s parent keeps changing what it read; tried again"),
        })
    }

    /// Where tables of `diff` (a world's changes, `base` to `ours`) have other columns in the parent (`theirs`) than
    /// they had at the fork point, and the world left them alone: its rows as the parent's table holds them, each
    /// column found by its ID (so a renamed one keeps the world's value), converted if it was retyped, gone if it was
    /// dropped. A column the parent added isn't the world's to have changed: it has the parent's value on both sides.
    /// A row the parent changed in nothing else then isn't a conflict. Which rows were restated.
    pub(crate) fn restate(&self, diff: &mut [Change], [base, ours, theirs]: [&State; 3]) -> Result<HashSet<String>> {
        type Shape = Vec<(u32, String, String)>;
        let mut shapes: HashMap<String, Option<(Shape, Shape)>> = HashMap::new();
        let into = self.past_view(theirs);
        let show = |s: &State, k: &str, v: &Val| -> Result<Map<String, Json>> {
            let v = self.show(s, k, v.clone(), &mut HashMap::new())?;
            json_object(&v).ok_or_else(|| Error::Constraint {
                code: "22000",
                message: format!("{} doesn't read as a row", sql::show_key(k)),
            })
        };
        let mut done = HashSet::new();
        for c in diff.iter_mut() {
            let Some((t, _)) = c.key.split_once('/') else { continue };
            if reserved_table(t) {
                continue;
            }
            if !shapes.contains_key(t) {
                let k = format!("{}/{t}", sql::SCHEMAS);
                let shape = match (self.val(base, &k)?, self.val(ours, &k)?, self.val(theirs, &k)?) {
                    (Some(b), Some(o), Some(p)) if b == o && b != p => {
                        sql::column_shapes(&b).zip(sql::column_shapes(&p)).filter(|(b, p)| b != p)
                    }
                    _ => None,
                };
                shapes.insert(t.into(), shape);
            }
            let Some((had, now)) = &shapes[t] else { continue };
            let there = self.val(theirs, &c.key)?;
            let there_row = there.as_ref().map(|v| show(theirs, &c.key, v)).transpose()?;
            let put = |v: &Val| -> Result<Val> {
                let was = show(base, &c.key, v)?;
                let mut row = Map::new();
                for (id, name, _) in now {
                    let v = match had.iter().find(|(h, ..)| h == id) {
                        Some((_, old, _)) => was.get(old),
                        None => there_row.as_ref().and_then(|r| r.get(name)),
                    };
                    if let Some(v) = v {
                        row.insert(name.clone(), v.clone());
                    }
                }
                sql::stored(&into, &c.key, &Json::Object(row).to_string()).map_err(|e| Error::Constraint {
                    code: "40001",
                    message: format!(
                        "table {t}'s columns changed in its parent, and {} as this world has it doesn't fit them: {}",
                        sql::show_key(&c.key),
                        said(&e)
                    ),
                })
            };
            let (before, after) = (c.before.as_ref().map(put).transpose()?, c.after.as_ref().map(put).transpose()?);
            c.after = after;
            c.before = match (&before, &there_row) {
                (Some(b), Some(r)) if show(theirs, &c.key, b)? == *r => there,
                _ => before,
            };
            done.insert(c.key.clone());
        }
        Ok(done)
    }

    /// For tests: bring live worlds up the whole way only, to compare with `follow_changes`.
    #[doc(hidden)]
    pub fn live_whole(&self, on: bool) {
        self.live.whole.store(on, Ordering::Relaxed);
    }

    /// Brings live world `b` up by its parent's changes since its fork point (see the module docs), under the locks a
    /// merge takes (the caller holds the gate). None: they aren't rows alone, or settle by a rule of the merge's own (a
    /// column merged as a delta), so the two are to be merged whole; nothing was changed.
    pub(crate) fn follow_changes(&self, b: &str) -> Result<Option<Merged>> {
        if self.live.whole.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let (child, parent, name) = {
            let m = self.branches.read().unwrap();
            let e = m.get(b).ok_or_else(|| Error::NoBranch(b.into()))?;
            let p = e.parent.as_ref().ok_or(Error::IsMain)?;
            (e.br.clone(), m[p].br.clone(), p.clone())
        };
        let (gone, _parent_writer) = if parent.born > child.born {
            let p = lock(&parent.writer);
            (lock(&child.writer), p)
        } else {
            let c = lock(&child.writer);
            (c, lock(&parent.writer))
        };
        if *gone {
            return Err(Error::NoBranch(b.into()));
        }
        self.check_held(b, &child)?;
        self.check_held(&name, &parent)?;
        self.check_consolidated(b, &child)?;
        if child.flagged.load(Ordering::Relaxed) {
            return Ok(None); // (what may be lost is said there)
        }
        let (base, ours, theirs) = (child.base(), child.snapshot(), parent.snapshot());
        let view = |born: u64, s: &State| View { core: self, born, s: s.clone(), branch: String::new(), reads: None };
        let (world, there) = (view(child.born, &ours), view(parent.born, &theirs));
        let sandbox = self.sandboxed(b);
        let rules = match self.attached.as_deref().filter(|_| attach::writes_back(self, &name, false)) {
            Some(att) => att.rules().unwrap_or_default(),
            None => Default::default(),
        };
        // per table: whether the world dropped it, combines rows by columns, has columns that merge as deltas
        let mut tables: HashMap<String, (bool, bool, bool)> = HashMap::new();
        let (mut set, mut kept, mut behind) = (vec![], vec![], vec![]);
        let (mut taken, mut moved) = (0, false);
        for c in self.state_diff_iter(&base, &theirs, None)? {
            let c = c?;
            if c.key.starts_with("_sonos_seq/") {
                return Ok(None);
            }
            if sql::internal(&c.key) {
                behind.push(c); // (the world's own are made from its rows, below)
                continue;
            }
            let is = self.val(&ours, &c.key)?;
            if reserved_table(&c.key) {
                // the database's own rows (the merge ledger, statistics) come along; a definition is merged whole
                if crate::shown(&c.key) || is != c.before {
                    return Ok(None);
                }
                set.push((c.key, c.after));
                moved = true;
                continue;
            }
            let t = c.key.split_once('/').map_or("", |(t, _)| t);
            if !tables.contains_key(t) {
                let def = format!("{}/{t}", sql::SCHEMAS);
                let dropped = self.val(&theirs, &def)?.is_some() && self.val(&ours, &def)?.is_none();
                let deltas = !sql::merge_deltas(&there, t).is_empty() || !rules.table(t).delta.is_empty();
                tables.insert(t.into(), (dropped, sandbox || sql::merges_by_columns(&there, t), deltas));
            }
            let (dropped, combine, deltas) = tables[t];
            if dropped || is == c.before {
                if !dropped {
                    set.push((c.key, c.after));
                }
                (taken, moved) = (taken + 1, true);
                continue;
            }
            if deltas {
                return Ok(None);
            }
            // both changed it: as `merge_locked` settles a live world's
            let shown = |s: &State, v: &Option<Val>| {
                v.clone().map(|v| self.show(s, &c.key, v, &mut HashMap::new())).transpose()
            };
            let mine = shown(&ours, &is)?;
            let settled = if mine == shown(&theirs, &c.after)? {
                Some(c.after.clone())
            } else if sandbox && c.after.is_none() && only_added(&shown(&base, &c.before)?, &mine) {
                Some(None)
            } else if combine {
                let vals = [&c.before, &is, &c.after];
                self.by_columns(&c.key, [&base, &ours, &theirs], vals, Resolve::Fail, &world, &[])?.map(|x| Some(x.1))
            } else {
                None
            };
            match settled {
                Some(v) => {
                    set.push((c.key, v));
                    (taken, moved) = (taken + 1, true);
                }
                None => kept.push((c.key, c.before)),
            }
        }
        if !moved {
            return Ok(Some(Merged::Done(0, 0, vec![], None)));
        }
        let rows: HashSet<String> = kept.iter().map(|(k, _)| k.clone()).collect();
        for c in behind {
            if behind_one(&c.key, [&c.before, &c.after], &rows) {
                kept.push((c.key, c.before));
            }
        }
        // what it read that is gone: said before it moves on (see `bring_up`)
        let meta = child.info.read().unwrap().meta.clone();
        if meta.contains_key(crate::stale::CHECK_READS)
            && let Some(reads) = child.recorder()
        {
            let wrote = self.state_diff_iter(&base, &ours, None)?.map(|c| c.map(|c| c.key)).collect::<Result<_>>()?;
            let stale = self.stale_reasons(&reads, &name, &base, &theirs, &wrote)?;
            if !all_noted(&meta, &stale) {
                return Ok(Some(Merged::Reads(stale)));
            }
        }
        let mut next = ours.clone();
        for (k, v) in &set {
            next.set(k, v.clone());
        }
        let refused = |e: sql::SqlError| Error::Constraint { code: e.code, message: e.message };
        let mut keys: Vec<String> = set.iter().map(|(k, _)| k.clone()).collect();
        let rows = sql::refit(&view(child.born, &next), &world, &there, &keys, b, "").map_err(refused)?;
        put_rows(&mut next, &mut set, rows);
        let after = view(child.born, &next);
        let mut more = self.moved_constraint_rows(&after, &world, &keys, b).map_err(refused)?;
        keys.extend(more.iter().map(|(k, _)| k.clone()));
        more.extend(sql::reindex(&after, &world, &keys, b).map_err(refused)?);
        for (k, v) in &more {
            next.set(k, v.clone());
        }
        set.extend(more);
        set.extend(self.recheck(&mut next, &world, &keys).map_err(refused)?);
        sql::check_merge(&view(child.born, &next), &world, &keys, b, "").map_err(refused)?;
        let mut to = theirs;
        for (k, v) in &kept {
            to.set(k, v.clone());
        }
        let publish = Publish {
            b,
            name: &name,
            o: &Default::default(),
            child: &child,
            parent: &parent,
            logged: vec![],
            next,
            n: set.len(),
            set,
            version: child.version.load(Ordering::Relaxed),
            audit: None,
        };
        self.publish(publish, Disposition::Rebased { base: to, kept, live: true, own: true, taken }).map(Some)
    }

    /// The UNIQUE and reference rows that rows `keys`, changed from what `before` has to what `after` has, take away and
    /// need. An entry another row still holds is left to it, for `sql::check_merge` to find.
    pub(crate) fn moved_constraint_rows(
        &self,
        after: &View,
        before: &View,
        keys: &[String],
        world: &str,
    ) -> std::result::Result<Vec<(String, Option<Val>)>, sql::SqlError> {
        let rows = |v: &View| -> std::result::Result<Vec<(String, Val)>, sql::SqlError> {
            let mut out = vec![];
            for k in keys.iter().filter(|k| !reserved_table(k)) {
                out.extend(v.get(k)?.map(|raw| (k.clone(), raw)));
            }
            Ok(out)
        };
        let mut out: std::collections::BTreeMap<String, Option<Val>> = Default::default();
        let reference = |k: &str| k.starts_with("_sonos_ref/");
        for (k, id) in sql::constraint_rows(before, &rows(before)?, true, world)? {
            if before.get(&k)?.is_some_and(|h| reference(&k) || *h == *id) {
                out.insert(k, None);
            }
        }
        for (k, id) in sql::constraint_rows(after, &rows(after)?, false, world)? {
            if reference(&k) {
                out.insert(k, Some(Val::from("")));
                continue;
            }
            let held = match out.get(&k) {
                Some(x) => x.clone(),
                None => before.get(&k)?,
            };
            if held.is_none_or(|h| *h == *id) {
                out.insert(k, Some(Val::from(id)));
            }
        }
        Ok(out.into_iter().collect())
    }

    /// The UNIQUE and reference rows that rows `keys` of `v`, a merge's result, need and it hasn't: of a constraint the
    /// side they come from never had. Of two rows with one value, the first has it, for `sql::check_merge` to find.
    pub(crate) fn missing_constraint_rows(
        &self,
        v: &View,
        keys: &[String],
        world: &str,
    ) -> std::result::Result<Vec<(String, Option<Val>)>, sql::SqlError> {
        let mut rows = vec![];
        for k in keys.iter().filter(|k| !reserved_table(k)) {
            rows.extend(v.get(k)?.map(|raw| (k.clone(), raw)));
        }
        let mut out: std::collections::BTreeMap<String, Option<Val>> = Default::default();
        for (k, id) in sql::constraint_rows(v, &rows, false, world)? {
            if !out.contains_key(&k) && v.get(&k)?.is_none() {
                let held = if k.starts_with("_sonos_ref/") { Val::from("") } else { Val::from(id) };
                out.insert(k, Some(held));
            }
        }
        Ok(out.into_iter().collect())
    }

    /// Tables whose definition both sides changed (in `diff`, a world's changes from `base`), settled where they can be:
    ///
    /// - the world dropped it: it stays dropped. Those tables' names are given back;
    /// - each changed other columns, or both made the same ones (the world tried a migration, and its parent then got
    ///   it): left to the merge of the two (`sql::merge_table_def`), unless the parent gave a column of rows the world
    ///   changed another type, which that would misread.
    ///
    /// What is left is refused there, as for any merge.
    pub(crate) fn settle_tables(&self, diff: &mut [Change], [base, theirs]: [&State; 2]) -> Result<Vec<String>> {
        let mut gone = vec![];
        let changed: HashSet<String> =
            diff.iter().filter_map(|c| c.key.split_once('/').map(|(t, _)| t.to_string())).collect();
        for c in diff.iter_mut() {
            let Some(t) = c.key.strip_prefix(sql::SCHEMAS).and_then(|k| k.strip_prefix('/')) else { continue };
            let Some(there) = self.val(theirs, &c.key)? else { continue };
            let Some(ours) = &c.after else {
                gone.push(t.to_string());
                c.before = Some(there);
                continue;
            };
            if Some(&there) == c.before.as_ref() || there == *ours {
                continue;
            }
            let was = self.val(base, &c.key)?.as_ref().and_then(sql::column_shapes).unwrap_or_default();
            let now = sql::column_shapes(&there).unwrap_or_default();
            let retyped = now.iter().any(|(id, _, ty)| was.iter().any(|(i, _, old)| i == id && old != ty));
            if retyped && changed.contains(t) {
                return Err(Error::Constraint {
                    code: "40001",
                    message: format!("both sides changed table {t}, and its parent gave a column of it another type"),
                });
            }
        }
        Ok(gone)
    }

    /// The conflicts of `r`, a live world's three-way result, settled as the module docs say, in `r`: each row both sides
    /// changed keeps the world's, unless both made it the same, or a sandbox (`sandbox`) changed only what it added to a
    /// row its parent deleted. Given back: the rows left in conflict with the fork point they keep, and those rows' keys.
    /// Left in `r`: what isn't a row's (a function both made differently), and index and constraint rows.
    #[allow(clippy::type_complexity)]
    pub(crate) fn keep_conflicts(
        &self,
        r: &mut Resolved,
        [base, ours, theirs]: [&State; 3],
        restated: &HashSet<String>,
        gone: &[String],
        sandbox: bool,
    ) -> Result<(Vec<(String, Option<Val>)>, HashSet<String>)> {
        let (mut kept, mut rows) = (vec![], HashSet::new());
        for c in std::mem::take(&mut r.conflicts) {
            if gone.iter().any(|t| of_table(&c.key, t)) {
                continue;
            }
            if c.key.starts_with("_sonos_seq/") {
                kept.push((c.key.clone(), c.base.clone()));
                r.apply.push(Change { key: c.key, before: c.base, after: c.ours });
                continue;
            }
            if sql::internal(&c.key) || reserved_table(&c.key) {
                r.conflicts.push(c);
                continue;
            }
            let show = |s: &State, v: &Option<Val>| {
                v.clone().map(|v| self.show(s, &c.key, v, &mut HashMap::new())).transpose()
            };
            let (was, is) = if restated.contains(&c.key) { (theirs, theirs) } else { (base, ours) };
            let mine = show(is, &c.ours)?;
            // (how each ends is an outcome of the merge, which its index and constraint rows are made from after: see
            // `Core::settle_constraint_rows`)
            if mine == show(theirs, &c.theirs)?
                || (sandbox && c.theirs.is_none() && only_added(&show(was, &c.base)?, &mine))
            {
                r.outcomes.insert(c.key, ("kept theirs", c.theirs));
                continue;
            }
            rows.insert(c.key.clone());
            kept.push((c.key.clone(), c.base.clone()));
            r.outcomes.insert(c.key.clone(), ("kept ours", c.ours.clone()));
            r.apply.push(Change { key: c.key, before: c.base, after: c.ours });
        }
        Ok((kept, rows))
    }

    /// Every row of `tables` in `state`, with the index and constraint rows behind them.
    pub(crate) fn rows_of_tables(&self, tables: &[String], state: &State) -> Result<Vec<String>> {
        let v = self.past_view(state);
        let mut out = vec![];
        for t in tables {
            for p in
                [format!("{t}/"), format!("_sonos_uniq/{t}/"), format!("_sonos_ref/{t}/"), format!("_sonos_idx/{t}/")]
            {
                for r in v.prefix(&p)? {
                    out.push(r?.0);
                }
            }
        }
        Ok(out)
    }

    /// The index and constraint rows of rows `kept` (in conflict: see the module docs) that the parent changed since
    /// `base`: a UNIQUE value's holder, a foreign key's reference, an index's entry.
    pub(crate) fn behind(&self, kept: &HashSet<String>, base: &State, theirs: &State) -> Result<Vec<String>> {
        let mut out = vec![];
        if kept.is_empty() {
            return Ok(out);
        }
        for c in self.state_diff_iter(base, theirs, None)? {
            let c = c?;
            if behind_one(&c.key, [&c.before, &c.after], kept) {
                out.push(c.key);
            }
        }
        Ok(out)
    }

    /// Where live world `b` is (or one that isn't live): `state` is `current`, `behind` (its parent moved, and it is
    /// about to be brought up), `paused` (it waits for a person), `blocked` (`reason` says why) or `off`; the rows in
    /// conflict, each as it was, as the world has it and as its parent has it (with `rows`; else without them); and,
    /// beside an attached database, when its changes were last read, or why they can't be.
    pub fn live_status(&self, b: &str, rows: bool) -> Result<Json> {
        let w = self.world(b)?;
        let parent = w.parent.clone().ok_or(Error::IsMain)?;
        let (br, p) = (self.branch(&w.name)?, self.branch(&parent)?);
        let meta = br.info.read().unwrap().meta.clone();
        let seen = lock(&self.live.worlds).get(&w.id).cloned().unwrap_or_default();
        let (base, ours) = (br.base(), br.snapshot());
        let theirs = p.snapshot();
        let (mut count, mut conflicts) = (0, vec![]);
        for c in self.state_diff_iter(&base, &ours, None)? {
            let c = c?;
            if reserved_table(c.key.split('/').next().unwrap_or_default()) {
                continue;
            }
            let there = self.val(&theirs, &c.key)?;
            if there == c.before {
                continue;
            }
            let show = |s: &State, v: Option<Val>| v.map(|v| self.show(s, &c.key, v, &mut HashMap::new())).transpose();
            let k = crate::Conflict {
                base: show(&base, c.before.clone())?,
                ours: show(&ours, c.after.clone())?,
                theirs: show(&theirs, there)?,
                key: c.key.clone(),
            };
            if k.ours == k.theirs {
                continue;
            }
            count += 1;
            if conflicts.len() < SHOWN {
                let mut j = json!({ "key": sql::show_key(&k.key), "detail": k.explain() });
                if rows {
                    let row = |v: &Option<Val>| v.as_deref().map(|v| serde_json::from_str(v).unwrap_or(json!(v)));
                    j["base"] = json!(row(&k.base));
                    j["ours"] = json!(row(&k.ours));
                    j["theirs"] = json!(row(&k.theirs));
                }
                conflicts.push(j);
            }
        }
        let live = meta.contains_key(LIVE);
        let state = match &seen.why {
            _ if !live => "off",
            Some(w) if w == PAUSED => "paused",
            Some(_) => "blocked",
            None if self.waiting(&w.name) => "paused",
            None if seen.stamps.0 == p.stamp.load(Ordering::Relaxed) => "current",
            None => "behind",
        };
        Ok(json!({
            "world": w.name, "parent": parent, "live": live, "state": state,
            "reason": seen.why.filter(|_| live),
            "brought_up_at": (seen.at > 0).then_some(seen.at),
            "conflicts": conflicts, "conflict_count": count,
            "stale_reads": reads_noted(&meta),
            "source": self.live_source(),
        }))
    }

    /// The attached database, if there is one: when its changes were last read, all of them (null: this server hasn't
    /// followed it), or why they can't be now.
    pub fn live_source(&self) -> Json {
        let followed = self.live.followed.load(Ordering::Relaxed);
        json!(self.attached.as_ref().map(|a| json!({
            "name": a.source(),
            "read_at": (followed > 0).then_some(followed),
            "error": lock(&self.live.failing).clone(),
        })))
    }

    /// The live worlds, by name.
    pub fn live_worlds(&self) -> Vec<String> {
        let m = self.branches.read().unwrap();
        let live = |e: &Arc<crate::Branch>| e.info.read().unwrap().meta.contains_key(LIVE);
        let mut v: Vec<String> = m.iter().filter(|(_, e)| live(&e.br)).map(|(n, _)| n.clone()).collect();
        v.sort();
        v
    }
}

/// `rows` in `next`, a merge's result, and in `set`, what it sets there, in place of what it had of them.
pub(crate) fn put_rows(next: &mut State, set: &mut Vec<(String, Option<Val>)>, rows: Vec<(String, Option<Val>)>) {
    if rows.is_empty() {
        return;
    }
    let at: HashMap<String, usize> = set.iter().enumerate().map(|(i, (k, _))| (k.clone(), i)).collect();
    for (k, v) in rows {
        next.set(&k, v.clone());
        match at.get(&k) {
            Some(&i) => set[i].1 = v,
            None => set.push((k, v)),
        }
    }
}

/// Whether a world changed row `was` (as JSON, as is `is`) only in columns `was` hasn't: ones the world added.
pub(crate) fn only_added(was: &Option<Val>, is: &Option<Val>) -> bool {
    let row = |v: &Option<Val>| v.as_deref().and_then(json_object);
    matches!((row(was), row(is)), (Some(was), Some(is)) if was.iter().all(|(k, v)| is.get(k) == Some(v)))
}

/// In a live world's rebase record (`disk::Applied::ledger`, which a rebase has no other use for): its rows are set in
/// the world's own state (see `Core::follow_changes`), not over its parent's.
pub(crate) const OWN: &str = "_sonos_live_own";

/// Whether `key` (with `vals`, what it holds or held) is an index or constraint row behind one of `rows`: a UNIQUE
/// value and an index entry hold their row's id, a reference ends with it.
pub(crate) fn behind_one(key: &str, vals: [&Option<Val>; 2], rows: &HashSet<String>) -> bool {
    if rows.is_empty() || !sql::internal(key) {
        return false;
    }
    let mut parts = key.splitn(3, '/');
    let (Some(kind), Some(t)) = (parts.next(), parts.next()) else { return false };
    let row = |id: &str| rows.contains(&format!("{t}/{id}"));
    match kind {
        "_sonos_ref" => key.rsplit('/').next().is_some_and(row),
        _ => vals.into_iter().flatten().any(|id| row(id)),
    }
}

/// Whether row `key` is one of table `t`'s, or an index or constraint row behind one.
pub(crate) fn of_table(key: &str, t: &str) -> bool {
    let mut parts = key.splitn(3, '/');
    match (parts.next(), parts.next()) {
        (Some("_sonos_uniq" | "_sonos_ref" | "_sonos_idx"), Some(of)) => of == t,
        (Some(of), Some(_)) => of == t,
        _ => false,
    }
}

const PAUSED: &str = "it waits for a person (its merge is held or proposed), and stays as that person sees it";

/// `e` for a person: conflicts by their rows.
fn said(e: &Error) -> String {
    match e {
        Error::Conflicts(c) => {
            let shown: Vec<String> = c.iter().take(5).map(|c| sql::show_key(&c.key).into_owned()).collect();
            format!("both sides changed {}", shown.join(", "))
        }
        e => e.to_string(),
    }
}
