//! Pending-request recovery decisions for a restarted process (#1298).
//!
//! Pure planning: the flow engine owns the locks, backend calls and logs; this
//! module matches a replayed connection-scoped neutral id to its persisted card
//! and classifies what a sweep did not list.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::backend::PendingRequestRecovery;

/// A persisted surface whose process is gone (ADR-0038 restart re-adoption):
/// the request's owning directory and Session.
#[derive(Clone)]
pub(super) struct RecoveredRequest {
    pub directory: String,
    pub session_id: String,
}

/// What a sweep's first pass decided about recovered pending surfaces.
pub(super) struct RecoveryPlan {
    /// Persistent entries whose owning directory is no longer mapped or whose
    /// client lists pending requests server-side: drop silently.
    pub silent: Vec<String>,
    /// Connection-scoped entries that were previously attempted and are still
    /// absent, or whose directory cannot be listed: report as unrecovered.
    pub lost: Vec<String>,
    /// `(session_id, directory) -> request ids` to reattach this sweep.
    pub attempts: BTreeMap<(String, String), Vec<String>>,
}

/// Classify recovered entries against this sweep's pending set, directories and
/// failed list calls. Mutates `waiting` to clear entries that arrived or left.
pub(super) fn plan_recovery(
    recovered: &HashMap<String, RecoveredRequest>,
    waiting: &mut HashSet<String>,
    pending: &HashSet<String>,
    failed_dirs: &HashSet<String>,
    directories: &[String],
    mode: PendingRequestRecovery,
) -> RecoveryPlan {
    waiting.retain(|id| recovered.contains_key(id) && !pending.contains(id));
    let mut silent = Vec::new();
    let mut lost = Vec::new();
    let mut attempts: BTreeMap<(String, String), Vec<String>> = BTreeMap::new();
    for (id, entry) in recovered {
        if pending.contains(id) || failed_dirs.contains(&entry.directory) {
            continue;
        }
        if !directories.contains(&entry.directory) {
            if mode == PendingRequestRecovery::Reattach {
                lost.push(id.clone());
            } else {
                silent.push(id.clone());
            }
            continue;
        }
        if waiting.remove(id) {
            lost.push(id.clone());
            continue;
        }
        match mode {
            PendingRequestRecovery::Reattach => {
                if entry.session_id.is_empty() {
                    lost.push(id.clone());
                    continue;
                }
                attempts
                    .entry((entry.session_id.clone(), entry.directory.clone()))
                    .or_default()
                    .push(id.clone());
            }
            PendingRequestRecovery::ServerListed => silent.push(id.clone()),
        }
    }
    RecoveryPlan {
        silent,
        lost,
        attempts,
    }
}

/// Match a replayed request's fresh connection-tagged id to the one persisted
/// card id with the same wire id, Session and directory. Ambiguity is refused.
pub(super) fn match_recovered_wire_id(
    recovered: &HashMap<String, RecoveredRequest>,
    new_id: &str,
    session_id: &str,
    dir: &str,
) -> Option<String> {
    let (new_wire, _) = new_id.rsplit_once('@')?;
    let mut matches: Vec<String> = recovered
        .iter()
        .filter_map(|(old_id, entry)| {
            if old_id == new_id || entry.directory != dir || entry.session_id != session_id {
                return None;
            }
            let (old_wire, _) = old_id.rsplit_once('@')?;
            (old_wire == new_wire).then(|| old_id.clone())
        })
        .collect();
    matches.sort();
    (matches.len() == 1).then(|| matches.remove(0))
}
