//! The incremental session round: splice the rows a rescan produced into the
//! shared list and re-derive only what those rows can affect, so a round's CPU
//! follows how much changed rather than how many sessions exist.
//!
//! A desktop round used to rescan every Claude transcript, re-merge and
//! re-enrich all ~1.5k rows, serialize and hash every one of them for the
//! frontend, and hand the whole list to the tray, the usage cache and the
//! search indexer — ~270ms of CPU per round with one transcript moving
//! (`examples/session_round_bench.rs`, release, 1,500 rows). Here a round takes
//! a [`PathScan`] (Claude transcripts by path) and/or the fresh rows of whole
//! sources that cannot rescan by path, and reports which ids it touched, so
//! every consumer downstream can do the same.
//!
//! What a touched-rows round cannot see — time passing for rows nobody
//! mentioned, out-of-jsonl state the CLI wrote (marks, titles, outcomes),
//! sessions appearing in other ways — is the job of the periodic full round
//! ([`commit_full`]), which the caller runs every [`CALIBRATE_EVERY`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::Duration;

use serde_json::Value;

use crate::session::{self, PathScan, SessionInfo, SessionStatus};
use crate::session_delta::{DeltaTracker, SessionsFrame};

/// How often the caller should run a full round instead of a touched-rows one.
pub const CALIBRATE_EVERY: Duration = Duration::from_secs(30);

/// What a round changed in the list.
#[derive(Debug, Default, Clone)]
pub struct RoundChange {
    /// Everything may have changed (a full round): consumers refresh whole.
    pub full: bool,
    /// Ids of rows that were inserted or may have changed.
    pub touched: HashSet<String>,
    /// Ids no longer in the list.
    pub removed: Vec<String>,
}

impl RoundChange {
    pub fn full() -> Self {
        Self {
            full: true,
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        !self.full && self.touched.is_empty() && self.removed.is_empty()
    }

    /// The rows of `list` this round touched, in list order (all of them for a
    /// full round).
    pub fn touched_rows<'a>(&'a self, list: &'a [SessionInfo]) -> impl Iterator<Item = &'a SessionInfo> {
        list.iter()
            .filter(move |s| self.full || self.touched.contains(&s.id))
    }
}

/// Does this row's displayed state depend on the clock or on a process, so it
/// has to be re-derived every round even when its transcript did not move?
/// Status age-out, pid liveness and the speed decay all act on rows like this;
/// an idle row with no process and no speed has nothing left to decay.
pub fn needs_rederive(s: &SessionInfo) -> bool {
    s.status != SessionStatus::Idle
        || s.proc_alive
        || s.pid.is_some()
        || s.token_speed != 0.0
        || s.agent_token_speed != 0.0
        || s.current_tool.is_some()
}

/// The Claude transcripts a touched-rows round should rescan on top of the
/// ones the file watcher reported: every time-sensitive Claude row (see
/// [`needs_rederive`]), and the parent transcript of every subagent among all
/// of them — a subagent's change can promote or demote its parent, and the
/// parent's own status has to be re-derived from its transcript for that.
pub fn claude_round_paths(list: &[SessionInfo], changed: &HashSet<PathBuf>) -> Vec<PathBuf> {
    let mut out: Vec<PathBuf> = changed.iter().cloned().collect();
    for s in list {
        if s.agent_source == "claude-code" && needs_rederive(s) {
            out.push(PathBuf::from(&s.jsonl_path));
        }
    }
    let parents: Vec<PathBuf> = out
        .iter()
        .filter_map(|p| session::parent_transcript_of(p))
        .collect();
    out.extend(parents);
    let mut seen = HashSet::new();
    out.retain(|p| seen.insert(p.clone()));
    out
}

/// The input of one touched-rows round.
#[derive(Debug, Default)]
pub struct RoundInput {
    /// Claude transcripts rescanned by path.
    pub paths: Option<PathScan>,
    /// Whole sources rescanned: each source's `name()` with every row it has
    /// now. Its rows already in the list are replaced wholesale.
    pub sources: Vec<(String, Vec<SessionInfo>)>,
    /// Sources whose retained rows must not be aged out (they poll a roster,
    /// so their status is not file-age based — see the desktop's
    /// `merge_incremental_sessions`).
    pub poll_sources: HashSet<String>,
}

/// Splice one touched-rows round into `list`, under the caller's session lock.
///
/// In order: drop and replace the rows the input covers; re-age the
/// time-sensitive rows of the other non-polling sources (the Claude ones came
/// back from the path scan already re-derived); redo the subagent promotion
/// and rollup for the families involved; run the per-row enrichers over the
/// touched rows; recompute the task summaries of the tasks involved; stamp
/// outcome tags; sort. Everything is in memory apart from the enrichers' small
/// state reads, and nothing walks the list more than a few cheap times.
pub fn commit_round(
    list: &mut Vec<SessionInfo>,
    input: RoundInput,
    outcome_tags: &HashMap<String, Vec<String>>,
    now_ms: u64,
) -> RoundChange {
    let mut change = RoundChange::default();
    // Main-session ids whose family (the session and its subagents) changed.
    let mut families: HashSet<String> = HashSet::new();
    // Top-level tasks whose summary may have changed.
    let mut tops: HashSet<String> = HashSet::new();
    let note_old = |s: &SessionInfo, families: &mut HashSet<String>, tops: &mut HashSet<String>| {
        families.insert(s.parent_session_id.clone().unwrap_or_else(|| s.id.clone()));
        if let Some(line) = s.task_id.as_deref() {
            tops.insert(s.parent_task_id.clone().unwrap_or_else(|| line.to_string()));
        }
    };

    // ── Removals and whole-source replacements ──────────────────────────────
    let replaced_sources: HashSet<&str> = input.sources.iter().map(|(n, _)| n.as_str()).collect();
    let mut gone_paths: HashSet<String> = HashSet::new();
    let mut upserts: Vec<SessionInfo> = Vec::new();
    if let Some(scan) = input.paths {
        gone_paths.extend(scan.removed_paths);
        upserts.extend(scan.upserts);
    }
    if !gone_paths.is_empty() || !replaced_sources.is_empty() {
        list.retain(|s| {
            let drop = gone_paths.contains(&s.jsonl_path)
                || replaced_sources.contains(s.agent_source.as_str());
            if drop {
                note_old(s, &mut families, &mut tops);
                change.removed.push(s.id.clone());
            }
            !drop
        });
    }
    for (_, rows) in input.sources {
        upserts.extend(rows);
    }

    // ── Upserts, keyed on the transcript path ───────────────────────────────
    if !upserts.is_empty() {
        // Where each upsert lands, looked up through a map that borrows the
        // paths: cloning every row's path for the map was most of what this
        // step cost on a 1,500-row list.
        let slots: Vec<Option<usize>> = {
            let pos: HashMap<&str, usize> = list
                .iter()
                .enumerate()
                .map(|(i, s)| (s.jsonl_path.as_str(), i))
                .collect();
            upserts
                .iter()
                .map(|u| pos.get(u.jsonl_path.as_str()).copied())
                .collect()
        };
        // A path seen twice in one input (two sources reporting it) lands once.
        let mut appended: HashMap<String, usize> = HashMap::new();
        for (info, slot) in upserts.into_iter().zip(slots) {
            families.insert(info.parent_session_id.clone().unwrap_or_else(|| info.id.clone()));
            change.touched.insert(info.id.clone());
            match slot.or_else(|| appended.get(&info.jsonl_path).copied()) {
                Some(i) => {
                    note_old(&list[i], &mut families, &mut tops);
                    list[i] = info;
                }
                None => {
                    appended.insert(info.jsonl_path.clone(), list.len());
                    list.push(info);
                }
            }
        }
    }
    // A row removed and re-added (a source replaced wholesale) is an update.
    change.removed.retain(|id| !change.touched.contains(id));

    // ── Re-age the other sources' time-sensitive rows ───────────────────────
    // What `merge_incremental_sessions` does to every retained row; only rows
    // that can still change with time are worth the pass.
    for s in list.iter_mut() {
        if s.agent_source == "claude-code"
            || change.touched.contains(&s.id)
            || input.poll_sources.contains(&s.agent_source)
            || !needs_rederive(s)
        {
            continue;
        }
        reage_retained(s, now_ms);
        change.touched.insert(s.id.clone());
        families.insert(s.parent_session_id.clone().unwrap_or_else(|| s.id.clone()));
    }

    if change.touched.is_empty() && change.removed.is_empty() {
        return change;
    }

    // ── Subagent promotion and rollup, per family ───────────────────────────
    let fam_idx: Vec<usize> = list
        .iter()
        .enumerate()
        .filter(|(_, s)| {
            let head = if s.is_subagent {
                s.parent_session_id.as_deref()
            } else {
                Some(s.id.as_str())
            };
            head.is_some_and(|h| families.contains(h))
        })
        .map(|(i, _)| i)
        .collect();
    let mut fam: Vec<SessionInfo> = fam_idx.iter().map(|&i| list[i].clone()).collect();
    session::promote_delegating_parents(&mut fam);
    session::aggregate_subagent_rollup(&mut fam);
    for (k, &i) in fam_idx.iter().enumerate() {
        if !fam[k].is_subagent {
            change.touched.insert(fam[k].id.clone());
        }
        list[i] = std::mem::take(&mut fam[k]);
    }

    // ── Per-row enrichers over the touched rows ─────────────────────────────
    let idx: Vec<usize> = list
        .iter()
        .enumerate()
        .filter(|(_, s)| change.touched.contains(&s.id))
        .map(|(i, _)| i)
        .collect();
    let mut rows: Vec<SessionInfo> = idx.iter().map(|&i| std::mem::take(&mut list[i])).collect();
    session::enrich_rows(&mut rows);
    for (row, &i) in rows.into_iter().zip(&idx) {
        if let Some(line) = row.task_id.as_deref() {
            tops.insert(row.parent_task_id.clone().unwrap_or_else(|| line.to_string()));
        }
        list[i] = row;
    }

    // ── Task summaries of the tasks involved ────────────────────────────────
    for i in crate::task_model::enrich_summaries_for(list, &tops) {
        change.touched.insert(list[i].id.clone());
    }

    // ── Outcome tags, then order ────────────────────────────────────────────
    for s in list.iter_mut() {
        if change.touched.contains(&s.id) {
            if let Some(tags) = outcome_tags.get(&s.id) {
                s.last_outcome = Some(tags.clone());
            }
        }
    }
    session::sort_sessions(list);
    change
}

/// Re-age a row its source did not rescan this round: the retain branch of the
/// desktop's legacy merge, for one row. See the comments there
/// (`merge_incremental_sessions`) for why each step is needed.
pub fn reage_retained(s: &mut SessionInfo, now_ms: u64) {
    let age_secs = now_ms.saturating_sub(s.last_activity_ms) as f64 / 1000.0;
    let before = s.status.clone();
    session::age_out_status(s, age_secs);
    let hook = match before {
        SessionStatus::Executing => Some(crate::hooks::HookState::ToolExecuting),
        SessionStatus::Thinking => Some(crate::hooks::HookState::ModelProcessing),
        _ => None,
    };
    let proc_alive = s.proc_alive;
    session::apply_pid_liveness(s, proc_alive, hook.as_ref(), age_secs);
    let parent_alive = s.pid.is_some();
    session::apply_subagent_tool_liveness(s, parent_alive, age_secs);
}

/// Frame `list` after a round into `tracker`. A full round (or an unseeded
/// tracker) serializes and hashes every row; a touched-rows round serializes
/// just the touched rows and lets the tracker settle the rest by id. Spawns no
/// scan has surfaced yet go first as provisional rows (`fresh_spawns`).
pub fn frame_round(
    tracker: &mut DeltaTracker,
    list: &[SessionInfo],
    change: &RoundChange,
) -> Option<SessionsFrame> {
    crate::fresh_spawns::observe(list);
    let provisional = crate::fresh_spawns::provisional_rows(list);
    let to_row = |s: &SessionInfo| serde_json::to_value(s).ok();
    if change.full || !tracker.is_seeded() {
        let rows: Vec<Value> = provisional
            .iter()
            .chain(list.iter())
            .filter_map(to_row)
            .collect();
        return tracker.frame(&rows);
    }
    let order: Vec<String> = provisional
        .iter()
        .chain(list.iter())
        .map(|s| s.id.clone())
        .collect();
    let candidates: Vec<Value> = provisional
        .iter()
        .chain(change.touched_rows(list))
        .filter_map(to_row)
        .collect();
    tracker.frame_partial(order, candidates)
}

/// A full round, for the periodic calibration and for callers that rescanned
/// whole sources: the legacy merge's tail — rollup over the whole list, every
/// enricher, outcome tags, sort.
pub fn commit_full(list: &mut Vec<SessionInfo>, outcome_tags: &HashMap<String, Vec<String>>) -> RoundChange {
    session::promote_delegating_parents(list);
    session::aggregate_subagent_rollup(list);
    session::enrich_all(list);
    for s in list.iter_mut() {
        if let Some(tags) = outcome_tags.get(&s.id) {
            s.last_outcome = Some(tags.clone());
        }
    }
    session::sort_sessions(list);
    RoundChange::full()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::test_session;

    fn row(id: &str, path: &str) -> SessionInfo {
        let mut s = test_session(id);
        s.jsonl_path = path.into();
        s.agent_source = "claude-code".into();
        s
    }

    fn sub(id: &str, parent: &str, status: SessionStatus) -> SessionInfo {
        let mut s = row(id, &format!("/p/{parent}/subagents/{id}.jsonl"));
        s.is_subagent = true;
        s.parent_session_id = Some(parent.into());
        s.status = status;
        s
    }

    fn ids(list: &[SessionInfo]) -> Vec<&str> {
        list.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn path_round_replaces_inserts_and_removes_by_path() {
        let _g = crate::session::fleet_home_lock();
        let mut list = vec![row("a", "/p/a.jsonl"), row("b", "/p/b.jsonl"), row("c", "/p/c.jsonl")];
        let mut a2 = row("a", "/p/a.jsonl");
        a2.last_activity_ms = 5;
        let input = RoundInput {
            paths: Some(PathScan {
                upserts: vec![a2, row("d", "/p/d.jsonl")],
                removed_paths: vec!["/p/c.jsonl".into()],
            }),
            ..Default::default()
        };
        let change = commit_round(&mut list, input, &HashMap::new(), 0);
        assert_eq!(ids(&list), ["a", "b", "d"]);
        assert_eq!(list[0].last_activity_ms, 5);
        assert!(change.touched.contains("a") && change.touched.contains("d"));
        assert!(!change.touched.contains("b"), "an untouched row stays out of the change");
        assert_eq!(change.removed, ["c"]);
    }

    #[test]
    fn subagent_change_rolls_up_onto_its_parent_only() {
        let _g = crate::session::fleet_home_lock();
        let mut list = vec![
            row("m", "/p/m.jsonl"),
            sub("s", "m", SessionStatus::Idle),
            row("x", "/p/x.jsonl"),
        ];
        let mut s2 = sub("s", "m", SessionStatus::Executing);
        s2.total_cost_usd = 1.0;
        let input = RoundInput {
            paths: Some(PathScan {
                upserts: vec![s2],
                removed_paths: vec![],
            }),
            ..Default::default()
        };
        let change = commit_round(&mut list, input, &HashMap::new(), 0);
        let m = list.iter().find(|s| s.id == "m").unwrap();
        assert_eq!(m.status, SessionStatus::Delegating);
        assert_eq!(m.running_subagent_count, 1);
        assert!((m.agent_total_cost_usd - 1.0).abs() < 1e-9);
        assert!(change.touched.contains("m"));
        assert!(!change.touched.contains("x"));
    }

    #[test]
    fn whole_source_replacement_reports_dropped_rows() {
        let _g = crate::session::fleet_home_lock();
        let mut d1 = row("d1", "dsh://1");
        d1.agent_source = "dsh".into();
        let mut d2 = row("d2", "dsh://2");
        d2.agent_source = "dsh".into();
        let mut list = vec![row("a", "/p/a.jsonl"), d1.clone(), d2];
        let input = RoundInput {
            sources: vec![("dsh".into(), vec![d1])],
            ..Default::default()
        };
        let change = commit_round(&mut list, input, &HashMap::new(), 0);
        assert_eq!(ids(&list), ["a", "d1"]);
        assert_eq!(change.removed, ["d2"]);
        assert!(change.touched.contains("d1"));
    }

    #[test]
    fn partial_frame_matches_a_full_diff() {
        let _g = crate::session::fleet_home_lock();
        let mut list = vec![row("a", "/p/a.jsonl"), row("b", "/p/b.jsonl")];
        let mut full = DeltaTracker::new();
        let mut part = DeltaTracker::new();
        frame_round(&mut full, &list, &RoundChange::full());
        frame_round(&mut part, &list, &RoundChange::full());

        list[1].last_activity_ms = 9;
        list.push(row("c", "/p/c.jsonl"));
        let change = RoundChange {
            touched: ["b".to_string(), "c".to_string()].into(),
            ..Default::default()
        };
        let f_full = frame_round(&mut full, &list, &RoundChange::full()).unwrap();
        let f_part = frame_round(&mut part, &list, &change).unwrap();
        assert_eq!(
            serde_json::to_value(&f_full).unwrap(),
            serde_json::to_value(&f_part).unwrap()
        );
        assert_eq!(full.snapshot(), part.snapshot());
        // A touched row whose content did not change is not resent.
        let none = frame_round(&mut part, &list, &change);
        assert!(none.is_none());
    }
}
