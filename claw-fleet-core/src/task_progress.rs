//! Per-session TASKS.md focus — "which plan / which P is THIS session working
//! on right now", captured by the `fleet plan` subcommands.
//!
//! Why a Fleet-maintained side-channel instead of markers in TASKS.md itself:
//! the "current" plan/task is *per-session* dynamic state. Multiple sessions
//! routinely share one workspace + one TASKS.md (simple mode, no worktree), so
//! an in-file in-progress marker would let sessions clobber each other and
//! couldn't be attributed. The agent also can't read the wall clock to stamp a
//! timestamp. The `fleet plan` subcommands run inside Fleet (they know
//! `FLEET_SESSION_ID` and the system clock), so they record focus here, keyed
//! by session id — TASKS.md stays the durable, shared, checkbox-only plan.
//!
//! File layout: `~/.fleet/task-progress/<session_id>.json`.

use std::fs;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TaskProgressRecord {
    /// Workspace the plan lives in — guards against a stale record from a
    /// different workspace bleeding into this session's card.
    pub workspace_path: String,
    /// Sentinel id of the plan this session is focused on.
    pub plan_id: String,
    /// First pending P text at the time of the update (e.g. `**P3** — …`).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub current_task: Option<String>,
    /// Epoch milliseconds of the update — newest wins when reconciling.
    pub updated: u64,
    /// Set only when `plan check` moved this focus here because the session
    /// ticked the last box of this plan (the one named). Any later focus write
    /// by the session itself clears it. The finish button reads it to tell
    /// "my plan is done, the tree moved me on" from "my plan is unfinished".
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub backtracked_from: Option<String>,
}

pub(crate) fn progress_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("task-progress"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Record this session's current plan focus. Idempotent — re-recording
/// refreshes the timestamp. `current_task` is the focused plan's first pending
/// P (None when the plan has none left).
pub fn set_current(
    session_id: &str,
    workspace_path: &str,
    plan_id: &str,
    current_task: Option<String>,
) -> Result<(), String> {
    let dir = progress_dir().ok_or("cannot determine home dir")?;
    set_current_in(&dir, session_id, workspace_path, plan_id, current_task)
}

/// [`set_current`] for a focus that `plan check` moved onto `plan_id` after
/// the session finished `finished_plan`.
pub fn set_backtracked(
    session_id: &str,
    workspace_path: &str,
    plan_id: &str,
    current_task: Option<String>,
    finished_plan: &str,
) -> Result<(), String> {
    let dir = progress_dir().ok_or("cannot determine home dir")?;
    write_in(&dir, session_id, workspace_path, plan_id, current_task, Some(finished_plan))
}

static CACHE: crate::json_dir_cache::JsonDirCache<TaskProgressRecord> =
    crate::json_dir_cache::JsonDirCache::new();

/// Read a session's current plan focus, if any.
///
/// The desktop watches the dir and answers from memory: every rescan round
/// asks for each session of the tasks it touched, which used to open ~200
/// files every two seconds (2026-12-29). A process that does not watch it
/// opens the one file.
pub fn read(session_id: &str) -> Option<TaskProgressRecord> {
    static BY_SESSION: crate::json_dir_cache::DerivedIndex<HashMap<String, TaskProgressRecord>> =
        crate::json_dir_cache::DerivedIndex::new();
    let dir = progress_dir()?;
    if !crate::json_dir_cache::is_gated(&dir) {
        return read_in(&dir, session_id);
    }
    BY_SESSION
        .get(&CACHE, &dir, |listing| listing.iter().cloned().collect())
        .get(session_id)
        .cloned()
}

/// Clear a session's focus record. Idempotent — missing file is OK.
pub fn clear(session_id: &str) {
    if let Some(d) = progress_dir() {
        clear_in(&d, session_id);
    }
}

// ── Directory-injecting variants ──────────────────────────────────────────────
//
// The public wrappers above resolve the record directory from `FLEET_HOME` /
// the passwd entry, which is process-global state that other tests mutate. Tests
// take these `_in` forms with a tempdir instead, so they neither race that env
// var nor touch the developer's real `~/.fleet`. Same split as `handoff.rs`'s
// `register_in`.

pub(crate) fn set_current_in(
    dir: &std::path::Path,
    session_id: &str,
    workspace_path: &str,
    plan_id: &str,
    current_task: Option<String>,
) -> Result<(), String> {
    write_in(dir, session_id, workspace_path, plan_id, current_task, None)
}

pub(crate) fn write_in(
    dir: &std::path::Path,
    session_id: &str,
    workspace_path: &str,
    plan_id: &str,
    current_task: Option<String>,
    backtracked_from: Option<&str>,
) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create task-progress dir: {e}"))?;
    let rec = TaskProgressRecord {
        workspace_path: workspace_path.to_string(),
        plan_id: plan_id.to_string(),
        current_task,
        updated: now_ms(),
        backtracked_from: backtracked_from.map(str::to_string),
    };
    let json = serde_json::to_string(&rec).map_err(|e| format!("serialize: {e}"))?;
    // Renamed into place: the dir cache tells a rewritten file by its inode.
    let path = dir.join(format!("{session_id}.json"));
    crate::atomic_json::write_atomic(&path, json.as_bytes())
        .map_err(|e| format!("write task-progress: {e}"))?;
    crate::json_dir_cache::note_changed(&path);
    Ok(())
}

pub(crate) fn read_in(dir: &std::path::Path, session_id: &str) -> Option<TaskProgressRecord> {
    let s = fs::read_to_string(dir.join(format!("{session_id}.json"))).ok()?;
    serde_json::from_str(&s).ok()
}

pub(crate) fn clear_in(dir: &std::path::Path, session_id: &str) {
    let path = dir.join(format!("{session_id}.json"));
    let _ = fs::remove_file(&path);
    crate::json_dir_cache::note_changed(&path);
}

/// Every session's focus record, as `(session_id, record)`. Soft: unreadable
/// files are skipped.
pub fn all_records() -> Vec<(String, TaskProgressRecord)> {
    progress_dir()
        .map(|d| all_records_in(&d))
        .unwrap_or_default()
}

pub(crate) fn all_records_in(dir: &std::path::Path) -> Vec<(String, TaskProgressRecord)> {
    CACHE.load(dir)
}

/// Newest focus timestamp per plan id, over every session's record.
///
/// "Which plans is somebody actually on" — the injection uses it to put those
/// first in the list an unattributed session sees. No age cutoff: a record only
/// exists because a session claimed that plan, and "claimed three days ago"
/// still outranks "nobody ever touched it" as a reason to show it. Records are
/// keyed by session, so several sessions on one plan collapse to the newest.
/// Ids are matched across every workspace — the same id in two repos can only
/// nudge one list's ordering, which is not worth a path-canonicalising filter.
pub fn latest_focus_by_plan() -> HashMap<String, u64> {
    progress_dir()
        .map(|d| latest_focus_by_plan_in(&d))
        .unwrap_or_default()
}

pub(crate) fn latest_focus_by_plan_in(
    dir: &std::path::Path,
) -> HashMap<String, u64> {
    let mut out: HashMap<String, u64> = HashMap::new();
    for (_, rec) in CACHE.load_versioned(dir).1.iter() {
        let slot = out.entry(rec.plan_id.clone()).or_insert(0);
        *slot = (*slot).max(rec.updated);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn record_roundtrips_through_serde() {
        let rec = TaskProgressRecord {
            workspace_path: "/ws".to_string(),
            plan_id: "auth".to_string(),
            current_task: Some("**P2** — swap".to_string()),
            updated: 123,
            backtracked_from: None,
        };
        let json = serde_json::to_string(&rec).unwrap();
        // camelCase on the wire
        assert!(json.contains("\"workspacePath\""));
        assert!(json.contains("\"planId\""));
        assert!(json.contains("\"currentTask\""));
        let back: TaskProgressRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back, rec);
    }

    #[test]
    fn a_later_focus_write_clears_the_backtrack_marker() {
        let tmp = tempfile::tempdir().unwrap();
        write_in(tmp.path(), "s", "/ws", "next", None, Some("done")).unwrap();
        assert_eq!(read_in(tmp.path(), "s").unwrap().backtracked_from.as_deref(), Some("done"));
        set_current_in(tmp.path(), "s", "/ws", "next", None).unwrap();
        assert_eq!(read_in(tmp.path(), "s").unwrap().backtracked_from, None);
    }

    #[test]
    fn current_task_omitted_when_none() {
        let rec = TaskProgressRecord {
            workspace_path: "/ws".to_string(),
            plan_id: "x".to_string(),
            current_task: None,
            updated: 1,
            backtracked_from: None,
        };
        let json = serde_json::to_string(&rec).unwrap();
        assert!(!json.contains("currentTask"));
        let back: TaskProgressRecord = serde_json::from_str(&json).unwrap();
        assert_eq!(back.current_task, None);
    }

    #[test]
    fn a_gated_dir_answers_from_memory_and_follows_reported_changes() {
        let _lock = crate::session::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());
        let dir = progress_dir().unwrap();
        fs::create_dir_all(&dir).unwrap();
        crate::json_dir_cache::gate_dir(&dir);

        assert_eq!(read("a"), None);
        // This process's own write, rewrite and clear show at once.
        set_current("a", "/ws", "p1", None).unwrap();
        assert_eq!(read("a").unwrap().plan_id, "p1");
        set_current("a", "/ws", "p2", None).unwrap();
        assert_eq!(read("a").unwrap().plan_id, "p2");
        assert_eq!(latest_focus_by_plan().len(), 1);
        clear("a");
        assert_eq!(read("a"), None);

        // Another process rewriting a file in place, as older builds do, is
        // unseen until the watcher reports it: lookups do not touch the disk.
        // The mtime is put back and only the length differs, as when both
        // writes land in one tick of a coarse filesystem clock (Linux CI).
        set_current("b", "/ws", "p1", None).unwrap();
        assert_eq!(read("b").unwrap().plan_id, "p1");
        let path = dir.join("b.json");
        let edited = fs::read_to_string(&path).unwrap().replace("p1", "p10");
        let was = fs::metadata(&path).unwrap().modified().unwrap();
        fs::write(&path, edited).unwrap();
        fs::File::options().write(true).open(&path).unwrap().set_modified(was).unwrap();
        assert_eq!(read("b").unwrap().plan_id, "p1");
        crate::json_dir_cache::note_changed(&path);
        assert_eq!(read("b").unwrap().plan_id, "p10");
        assert_eq!(all_records().len(), 1);

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
    }
}
