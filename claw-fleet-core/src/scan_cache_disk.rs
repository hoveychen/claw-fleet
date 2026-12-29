//! Persistent on-disk mirror of `ScanCache.session_cache`.
//!
//! `session_cache` is `HashMap<jsonl_path, (mtime_ms, SessionInfo)>` and lives
//! only in process memory. Cold-starting the desktop app on a machine with
//! thousands of `.claude/projects/*/*.jsonl` files therefore re-runs
//! `parse_session_info` for every file before the UI's session list appears.
//!
//! This module mirrors the same map to `~/.fleet/session-cache.json` so the
//! next process can seed `session_cache` and walk straight into the fast
//! mtime-equality path inside `scan_one_source`. Entries whose mtime no longer
//! matches the file on disk are re-parsed as before — correctness still rides
//! on the same invariant, just with a warm cache instead of a cold one.

use crate::session::{get_fleet_dir, SessionInfo};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::io;
use std::path::PathBuf;

const CACHE_FILE_NAME: &str = "session-cache.json";
// v2: SessionInfo gained `fleet_spawned`. Discarding v1 entries forces a fresh
// parse so grandfathered sessions get the marker-or-cutoff value instead of the
// serde default (`false`) a v1 entry would deserialize to.
//
// v3: `workspace_name` learned to see through a symlinked `~/.fleet` (the chat
// workspace was being labelled `chat` instead of `Chat` wherever the fleet dir
// is a link — Fleet Cloud). Bump for the same reason as v2, and note the
// general rule: **a change to how a SessionInfo field is derived needs a bump
// too, not just a change to its shape.** Entries are keyed by jsonl mtime, so
// an idle session's stale value is served verbatim forever — the new logic
// never runs for it. Verified on the live cloud container: after the fixed
// binary shipped, `fleet agents` still printed `chat`, and deleting
// `~/.fleet/session-cache.json` by hand was what made it print `Chat`.
//
// v4: `fleet_spawned` no longer grandfathers sessions older than the spawn
// marker's cutoff — only a launch note counts.
// v5: `ide_name` dropped from `SessionInfo`; the IDE lock scan is gone.
// v6: `awaiting_model` added; a v5 entry would serve `false` for a live
// session whose transcript stopped mid-turn until it next wrote a line.
// v7: `last_turn_end` added; a v6 entry would serve `None` and a sub-task that
// died mid-turn would keep reading as reported back.
const CACHE_VERSION: u32 = 7;

#[derive(Serialize, Deserialize)]
struct DiskCache {
    version: u32,
    entries: HashMap<String, DiskEntry>,
}

#[derive(Serialize, Deserialize)]
struct DiskEntry {
    #[serde(rename = "mtimeMs")]
    mtime_ms: u64,
    info: SessionInfo,
}

fn cache_path() -> Option<PathBuf> {
    get_fleet_dir().map(|d| d.join(CACHE_FILE_NAME))
}

/// Read the persisted cache. Returns an empty map for any non-fatal condition
/// (file missing, parse error, version mismatch). Never panics; a corrupt
/// cache must not block startup.
pub fn load() -> HashMap<String, (u64, SessionInfo)> {
    let Some(p) = cache_path() else {
        return HashMap::new();
    };
    let Ok(text) = fs::read_to_string(&p) else {
        return HashMap::new();
    };
    let Ok(disk) = serde_json::from_str::<DiskCache>(&text) else {
        return HashMap::new();
    };
    if disk.version != CACHE_VERSION {
        return HashMap::new();
    }
    disk.entries
        .into_iter()
        .map(|(k, v)| (k, (v.mtime_ms, v.info)))
        .collect()
}

/// Atomically persist the cache. Writes to `<path>.tmp` then renames so a
/// crashed process can't leave a half-written file behind.
///
/// Incognito sessions (and their subagents) stay in memory only: an entry
/// carries the transcript's ai-title and last-message preview, and the disk
/// copy would outlive the session. Their few transcripts are simply re-parsed
/// on a cold start.
pub fn save(cache: &HashMap<String, (u64, SessionInfo)>) -> io::Result<()> {
    let p = cache_path().ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "no fleet dir"))?;
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let entries: HashMap<String, DiskEntry> = cache
        .iter()
        .filter(|(k, (_, info))| {
            !info.incognito && !crate::incognito::is_incognito_path(std::path::Path::new(k.as_str()))
        })
        .map(|(k, (mtime, info))| {
            (
                k.clone(),
                DiskEntry {
                    mtime_ms: *mtime,
                    info: info.clone(),
                },
            )
        })
        .collect();
    let disk = DiskCache {
        version: CACHE_VERSION,
        entries,
    };
    let json = serde_json::to_string(&disk).map_err(|e| io::Error::new(io::ErrorKind::Other, e))?;

    // A flush on exit can overlap the scan's background save; both use one
    // temp file.
    static WRITING: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _writing = WRITING.lock().unwrap_or_else(|e| e.into_inner());
    let tmp = p.with_extension("json.tmp");
    fs::write(&tmp, json.as_bytes())?;
    fs::rename(&tmp, &p)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{fleet_home_lock, SessionStatus};

    fn sample_info(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.into(),
            workspace_path: "/tmp/test".into(),
            workspace_name: "test".into(),
            entrypoint: None,
            is_subagent: false,
            fleet_spawned: false,
            incognito: false,
            parent_session_id: None,
            agent_type: None,
            agent_description: None,
            slug: None,
            ai_title: None,
            status: SessionStatus::Idle,
            token_speed: 0.0,
            agent_token_speed: 0.0,
            total_output_tokens: 0,
            reasoning_output_tokens: 0,
            total_input_tokens: 0,
            total_cost_usd: 0.0,
            agent_total_cost_usd: 0.0,
            cost_speed_usd_per_min: 0.0,
            last_message_preview: None,
            last_activity_ms: 0,
            agent_last_activity_ms: 0,
            running_subagent_count: 0,
            created_at_ms: 0,
            jsonl_path: format!("/tmp/{id}.jsonl"),
            model: None,
            thinking_level: None,
            effort: None,
            pid: None,
            pid_precise: false,
            proc_alive: false,
            pending_tool_batch: false,
            awaiting_model: false,
            last_turn_end: None,
            stuck_tool: None,
            current_tool: None,
            last_skill: None,
            context_percent: None,
            agent_source: "claude-code".into(),
            last_outcome: None,
            rate_limit: None,
            todos: None,
            background_tasks: Vec::new(),
            task_plan: None,
            handoff: None,
            user_mark: None,
            task_outcome: None,
            title_override: None,
            compact_count: 0,
            compact_pre_tokens: 0,
            compact_post_tokens: 0,
            compact_cost_usd: 0.0,
            pending_messages: Vec::new(),
            watches: Vec::new(),
            waited_by: Vec::new(),
            remote_disconnect: None,
            mirror_write: None,
            out_of_credits: None,
            task_id: None,
            parent_task_id: None,
            task_summary: None,
        }
    }

    struct EnvGuard;
    impl Drop for EnvGuard {
        fn drop(&mut self) {
            std::env::remove_var("FLEET_HOME");
        }
    }
    // Return order matters: callers destructure as
    // `let (_lock, _env, _tmp) = with_temp_home();` and Rust drops locals in
    // reverse declaration order, so `_tmp` is dropped first, then `_env`
    // clears `FLEET_HOME`, then `_lock` releases the mutex. The previous
    // `(tmp, env, lock)` shape released the lock first, leaving a race
    // window where the next test could acquire the lock and `set_var` its
    // own tempdir before this test's `EnvGuard` cleared `FLEET_HOME`.
    fn with_temp_home() -> (
        std::sync::MutexGuard<'static, ()>,
        EnvGuard,
        tempfile::TempDir,
    ) {
        let lock = fleet_home_lock();
        let tmp = tempfile::tempdir().expect("tempdir");
        std::env::set_var("FLEET_HOME", tmp.path());
        (lock, EnvGuard, tmp)
    }

    #[test]
    fn roundtrip_save_load_yields_equal_map() {
        let (_lock, _env, _tmp) = with_temp_home();
        let mut cache: HashMap<String, (u64, SessionInfo)> = HashMap::new();
        cache.insert("/a/s1.jsonl".into(), (12_345, sample_info("s1")));
        cache.insert("/b/s2.jsonl".into(), (67_890, sample_info("s2")));

        save(&cache).expect("save ok");
        let loaded = load();

        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get("/a/s1.jsonl").map(|(m, _)| *m), Some(12_345));
        assert_eq!(
            loaded.get("/a/s1.jsonl").map(|(_, i)| i.id.clone()),
            Some("s1".into())
        );
        assert_eq!(loaded.get("/b/s2.jsonl").map(|(m, _)| *m), Some(67_890));
    }

    #[test]
    fn missing_file_returns_empty() {
        let (_lock, _env, _tmp) = with_temp_home();
        let loaded = load();
        assert!(loaded.is_empty());
    }

    #[test]
    fn corrupt_file_returns_empty() {
        let (_lock, _env, tmp) = with_temp_home();
        let p = tmp.path().join(CACHE_FILE_NAME);
        fs::write(&p, b"not json").unwrap();
        let loaded = load();
        assert!(loaded.is_empty());
    }

    #[test]
    fn version_mismatch_returns_empty() {
        let (_lock, _env, tmp) = with_temp_home();
        let p = tmp.path().join(CACHE_FILE_NAME);
        fs::write(&p, br#"{"version":999,"entries":{}}"#).unwrap();
        let loaded = load();
        assert!(loaded.is_empty());
    }

    #[test]
    fn should_persist_now_returns_true_when_never_persisted() {
        use crate::session::should_persist_now;
        use std::time::{Duration, Instant};
        assert!(should_persist_now(
            None,
            Instant::now(),
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn should_persist_now_returns_false_inside_throttle_window() {
        use crate::session::should_persist_now;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let recent = now - Duration::from_secs(5);
        assert!(!should_persist_now(
            Some(recent),
            now,
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn should_persist_now_returns_true_past_throttle_window() {
        use crate::session::should_persist_now;
        use std::time::{Duration, Instant};
        let now = Instant::now();
        let long_ago = now - Duration::from_secs(60);
        assert!(should_persist_now(
            Some(long_ago),
            now,
            Duration::from_secs(30)
        ));
    }

    #[test]
    fn incognito_entries_are_never_written_to_disk() {
        let (_lock, _env, _tmp) = with_temp_home();
        let inc_dir = crate::incognito::configs_root().unwrap().join("inc/projects/-w");
        let mut flagged = sample_info("flagged");
        flagged.incognito = true;
        flagged.ai_title = Some("zqcanary".into());
        let mut by_path = sample_info("inc");
        by_path.last_message_preview = Some("zqcanary".into());
        let mut cache: HashMap<String, (u64, SessionInfo)> = HashMap::new();
        cache.insert("/a/plain.jsonl".into(), (1, sample_info("plain")));
        cache.insert("/a/flagged.jsonl".into(), (2, flagged));
        cache.insert(inc_dir.join("inc.jsonl").to_string_lossy().into_owned(), (3, by_path));
        save(&cache).expect("save ok");
        let text = fs::read_to_string(cache_path().unwrap()).unwrap();
        assert!(!text.contains("zqcanary"), "{text}");
        let loaded = load();
        assert_eq!(loaded.len(), 1);
        assert!(loaded.contains_key("/a/plain.jsonl"));
    }

    #[test]
    fn scan_cache_new_seeds_session_cache_from_disk() {
        let (_lock, _env, _tmp) = with_temp_home();
        let mut cache: HashMap<String, (u64, SessionInfo)> = HashMap::new();
        cache.insert("/seed/path.jsonl".into(), (42, sample_info("seed")));
        save(&cache).expect("save ok");

        let sc = crate::session::ScanCache::new();
        let guard = sc.session_cache.lock().unwrap();
        assert_eq!(guard.len(), 1);
        assert_eq!(guard.get("/seed/path.jsonl").map(|(m, _)| *m), Some(42));
        assert_eq!(
            guard.get("/seed/path.jsonl").map(|(_, i)| i.id.clone()),
            Some("seed".into())
        );
    }
}

#[cfg(test)]
mod persist_tests {
    use crate::session::{fleet_home_lock, ScanCache, SessionInfo};

    #[test]
    fn persist_writes_rows_the_throttle_would_hold_back() {
        let _g = fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        unsafe { std::env::set_var("FLEET_HOME", tmp.path()) };

        let cache = ScanCache::new();
        // Just saved: a scan would now wait out the whole interval.
        *cache.last_persisted_at.lock().unwrap() = Some(std::time::Instant::now());
        cache
            .session_cache
            .lock()
            .unwrap()
            .insert("/x/s.jsonl".into(), (7, SessionInfo::default()));
        cache.persist().unwrap();
        let loaded = super::load();

        match prev {
            Some(v) => unsafe { std::env::set_var("FLEET_HOME", v) },
            None => unsafe { std::env::remove_var("FLEET_HOME") },
        }
        assert_eq!(loaded.get("/x/s.jsonl").map(|(m, _)| *m), Some(7));
    }
}
