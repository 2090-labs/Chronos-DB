//! Sandbox worlds: worlds that never merge (`WITH (sandbox = true)`), for a developer's staging database.
//!
//! A world is a place to try changes that may land. A sandbox is one whose changes never do: every merge of it, whole
//! or part, into any world that isn't a sandbox itself, is refused, whoever asks and whatever policy they keep to. It
//! is made one when it is forked, stays one, and so is every world forked from it.
//!
//! That is what lets a folder attached to Postgres take table changes in it (CREATE, ALTER, DROP TABLE, an index: an
//! app's migrations), which no other world of such a folder takes, its tables being Postgres's to shape: see
//! `sql::attached_refusal`. Nothing of them can reach main, so main's tables stay Postgres's.

use crate::{Core, Error, MAIN, Result};
use serde_json::{Map, Value as Json};

/// Metadata key marking a sandbox.
pub(crate) const SANDBOX: &str = "_sonos_sandbox";

/// `sandbox` in a new world's metadata, as the database's own key.
pub(crate) fn from_meta(meta: &mut Map<String, Json>) -> Result<()> {
    match meta.remove("sandbox") {
        None | Some(Json::Bool(false)) => {}
        Some(Json::Bool(true)) => {
            meta.insert(SANDBOX.into(), Json::Bool(true));
        }
        Some(_) => return Err(crate::bad_meta("sandbox must be true or false".into())),
    }
    Ok(())
}

impl Core {
    /// Whether `b` (a world by name or ID, or a transaction in one) is a sandbox, or was forked from one.
    pub(crate) fn sandboxed(&self, b: &str) -> bool {
        let w = self.intent_world(b.split_once('@').map_or(b, |(n, _)| n));
        let w = self.world(&w).map_or(w, |w| w.name); // (forks name their parent either way)
        w != MAIN && self.branch(&w).is_ok_and(|br| br.info.read().unwrap().meta.contains_key(SANDBOX))
    }

    /// Refuses bringing sandbox `b`'s changes into `into`, unless that is a sandbox too.
    pub(crate) fn never_merges(&self, b: &str, into: &str) -> Result<()> {
        if b.starts_with("_tx_") || !self.sandboxed(b) || self.sandboxed(into) {
            return Ok(());
        }
        Err(Error::Constraint {
            code: "0A000",
            message: format!("{b} is a sandbox: it never merges, so its changes stay in it; nothing was merged"),
        })
    }
}
