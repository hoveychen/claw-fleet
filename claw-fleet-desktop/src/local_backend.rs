//! LocalBackend — file-based implementation that aggregates multiple agent sources.
//!
//! Owns a `Vec<Box<dyn AgentSource>>` and delegates session scanning, message
//! reading, and process management to the appropriate source.  Runs a `notify`
//! file-watcher thread for filesystem-based sources and periodic polling for
//! sources that require it.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::future::Future;
use std::io::{Read, Seek, SeekFrom};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use notify::{Config, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde_json::Value;
use tauri::{AppHandle, Emitter};

use crate::agent_source::{AgentSource, WatchStrategy};
use crate::ui_types::WaitingAlert;

/// A boxed, Send future returning `Result<T, String>`.
pub type AccountInfoFuture =
    Pin<Box<dyn Future<Output = Result<crate::account::AccountInfo, String>> + Send>>;
/// Generic future for per-source account/usage data (returns untyped JSON).
pub type SourceDataFuture = Pin<Box<dyn Future<Output = Result<Value, String>> + Send>>;
use crate::log_debug;
use claw_fleet_core::resource_queue as rq;
use crate::search_index::SearchIndex;
use crate::session::{SessionInfo, SessionStatus};

// ── Struct ────────────────────────────────────────────────────────────────────

/// Message sent to the dedicated indexer thread.
/// Work for the search indexer: `(jsonl_path, session_id)` pairs to index.
/// A `full` request lists every session, so the indexer also drops entries
/// for transcripts no longer listed; a partial one lists just the rows a
/// rescan round touched.
struct IndexRequest {
    rows: Vec<(String, String)>,
    full: bool,
}

/// Mutex on "a session scan is in flight". The initial scan thread and the
/// polling thread share one of these so they never run concurrently — on
/// machines with massive session history a single scan can pull large JSON
/// blobs into memory; two concurrent scans push the process into pagefile
/// thrashing and freeze the webview that lives in the same process.
///
/// It also records whether the initial whole-list scan has been committed.
/// Until then the shared list is empty, and a rescan round only refills the
/// sources it scans: the watcher's first round (always a full one, see
/// `take_calibration`) rescans the Claude source alone, so committing it
/// before the initial scan published a Claude-only list. On a slow startup
/// (202s on 2026-12-08) that list stood for minutes — sub-tasks of agy tasks
/// were listed as tasks of their own, and the agent-source glyph vanished
/// because every row came from one agent. Rounds therefore wait for
/// [`ScanGate::is_seeded`].
pub(crate) struct ScanGate {
    busy: AtomicBool,
    seeded: AtomicBool,
}

impl ScanGate {
    pub(crate) fn new() -> Self {
        Self {
            busy: AtomicBool::new(false),
            seeded: AtomicBool::new(false),
        }
    }

    /// Returns `Some(guard)` if this caller now owns the scan slot.
    /// Returns `None` when another scan is in flight — the caller should
    /// skip this round. The slot is released when the returned guard drops
    /// (including on panic).
    pub(crate) fn try_enter(&self) -> Option<ScanGuard<'_>> {
        if self
            .busy
            .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            Some(ScanGuard(&self.busy))
        } else {
            None
        }
    }

    /// Like [`ScanGate::try_enter`], but waits for the slot instead of
    /// giving up. For the initial scan: every later round waits for it to
    /// seed the list, so it must not be the one that skips.
    pub(crate) fn enter(&self) -> ScanGuard<'_> {
        loop {
            if let Some(g) = self.try_enter() {
                return g;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    /// Record that the shared list now holds a scan of every source.
    pub(crate) fn mark_seeded(&self) {
        self.seeded.store(true, Ordering::SeqCst);
    }

    /// Whether the shared list holds a scan of every source yet.
    pub(crate) fn is_seeded(&self) -> bool {
        self.seeded.load(Ordering::SeqCst)
    }

    /// The slot for a rescan round, or `None` when the round must wait: the
    /// initial scan has not seeded the list yet, or another scan is in flight.
    pub(crate) fn try_enter_round(&self) -> Option<ScanGuard<'_>> {
        if !self.is_seeded() {
            return None;
        }
        self.try_enter()
    }
}

pub(crate) struct ScanGuard<'a>(&'a AtomicBool);

impl<'a> Drop for ScanGuard<'a> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

pub struct LocalBackend {
    app: AppHandle,
    /// Registered agent sources (Claude Code, Codex, …).
    sources: Arc<Vec<Box<dyn AgentSource>>>,
    sessions: Arc<Mutex<Vec<SessionInfo>>>,
    watch: Arc<crate::WatchState>,
    /// Active waiting-input alerts, keyed by session ID.
    waiting_alerts: Arc<Mutex<HashMap<String, WaitingAlert>>>,
    /// Semantic outcome tags per session, set by background analysis.
    /// Cleared when a session transitions away from WaitingInput/Idle.
    session_outcomes: Arc<Mutex<HashMap<String, Vec<String>>>>,
    /// Audit cache: maps session ID → (last-scanned byte offset, cached events).
    /// Cleared when a session disappears from the active list.
    audit_cache: Arc<Mutex<HashMap<String, (u64, Vec<crate::audit::AuditEvent>)>>>,
    /// Persistent audit history — events from sessions that went idle are saved
    /// here so they survive process restarts.
    audit_history: Arc<Mutex<crate::audit::AuditHistory>>,
    /// Full-text search index — used for read-only queries from the main thread.
    search_index: Arc<Mutex<SearchIndex>>,
    /// Channel to send indexing requests to the dedicated indexer thread.
    /// Kept alive so the indexer thread doesn't exit (dropping closes the channel).
    #[allow(dead_code)]
    index_tx: std::sync::mpsc::Sender<IndexRequest>,
    /// Daily report store — SQLite-backed, shared with the scheduler thread.
    report_store: Arc<Mutex<crate::daily_report::ReportStore>>,
    /// User's UI locale (e.g. "en", "zh").
    locale: Arc<Mutex<String>>,
    /// LLM provider configuration (which CLI + models to use for analysis).
    llm_config: Arc<Mutex<crate::llm_provider::LlmConfig>>,
    /// Tracks the last wall-clock time we spawned an auto-resume for a given
    /// session, keyed by session id. Prevents the scheduler from firing twice
    /// within a short debounce window if two rescans land back-to-back.
    /// Kept alive so the watcher thread keeps running.
    /// Dropping this field closes the event channel and the thread exits.
    _watcher: RecommendedWatcher,
    /// Shared cancellation flag. Long-running threads (poll, heartbeat, guard /
    /// elicitation / plan-approval directory watchers) check this at the top of
    /// each loop iteration. `Drop` flips it to false so threads exit when this
    /// backend is replaced (e.g. during `connect_remote` / `disconnect_remote`).
    /// Without this, successive remote↔local swaps leave old watcher threads
    /// running, and every one of them emits the same `elicitation-request` /
    /// `guard-request` event, producing duplicate decision tabs.
    running: Arc<AtomicBool>,
}

impl Drop for LocalBackend {
    fn drop(&mut self) {
        self.running.store(false, Ordering::SeqCst);
    }
}

impl LocalBackend {
    /// Write out the caches whose disk copy lags the in-memory one by up to ten
    /// minutes. Called on a clean exit.
    pub fn flush_caches(&self) {
        for source in self.sources.iter() {
            source.flush_caches();
        }
        claw_fleet_core::today_usage::flush_usage_cache();
    }

    /// Workspace paths the file explorer may browse. Prefers the session
    /// cache; falls back to a direct source scan when the first background
    /// scan hasn't populated it yet.
    ///
    /// Sessions are only half the set: a repo cloned from the repository page (or a
    /// directory added by hand) has no sessions at all, so `browsable_workspaces`
    /// unions in the paths the user explicitly registered.
    fn known_workspaces(&self) -> Vec<String> {
        let mut paths: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.workspace_path.clone())
            .collect();
        if paths.is_empty() {
            paths = self
                .sources
                .iter()
                .flat_map(|s| s.scan_sessions())
                .map(|s| s.workspace_path)
                .collect();
        }
        claw_fleet_core::file_explorer::browsable_workspaces(&paths)
    }

    /// Re-stamp the cached sessions from the on-disk mark / read state and push
    /// them to the frontend. The mark and read toggles only write a file, so
    /// without this the launchpad's segment counts and unread badge wouldn't
    /// move until the next natural rescan. Re-runs the enrichers rather than
    /// patching the one row by hand so this can't drift from the scan path.
    /// Holds the lock across the enrich so a concurrent rescan can't be
    /// clobbered by a stale snapshot.
    fn restamp_marks_and_emit(&self) {
        let snapshot = {
            let mut list = self.sessions.lock().unwrap();
            claw_fleet_core::session_mark::enrich_sessions(&mut list);
            claw_fleet_core::task_outcome::enrich_sessions(&mut list);
            claw_fleet_core::session_title::enrich_sessions(&mut list);
            claw_fleet_core::pending_message::enrich_sessions(&mut list);
            list.clone()
        };
        emit_sessions(&self.app, &snapshot);
        crate::update_tray(&self.app, &snapshot);
        publish_mobile_from_tracker();
    }

    pub fn new(
        app: AppHandle,
        locale: Arc<Mutex<String>>,
        llm_config: Arc<Mutex<crate::llm_provider::LlmConfig>>,
        sources: Vec<Box<dyn AgentSource>>,
    ) -> Self {
        let _t0 = std::time::Instant::now();
        macro_rules! step {
            ($label:expr) => {
                let elapsed = _t0.elapsed().as_millis();
                crate::log_debug(&format!("[BACKEND-INIT] {} at +{}ms", $label, elapsed));
            };
        }
        step!("start");

        let sources = Arc::new(sources);
        let sessions: Arc<Mutex<Vec<SessionInfo>>> = Arc::new(Mutex::new(Vec::new()));

        // Let the mobile relay pull the current snapshot the instant a phone
        // connects, instead of leaving it to sit on a blank task list until the
        // next scan-driven change (which never comes while every session is
        // idle — the fs watcher only rescans on a jsonl write). `fleet serve`
        // force-pushes on new-client presence in its own loop, so this provider
        // is the equivalent hook for the desktop LocalBackend path.
        {
            let sess_for_relay = sessions.clone();
            claw_fleet_core::mobile_relay::set_sessions_provider(move || {
                let list = sess_for_relay.lock().ok()?;
                Some(list.clone())
            });
            // The trailing edge of the relay's 2s throttle re-reads the framed
            // rows instead of replaying a held copy of the list.
            claw_fleet_core::mobile_relay::set_session_rows_puller(publish_mobile_from_tracker);
        }

        install_relay_event_bridge(&app, sessions.clone());

        let watch = Arc::new(crate::WatchState::new());
        let waiting_alerts: Arc<Mutex<HashMap<String, WaitingAlert>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let session_outcomes: Arc<Mutex<HashMap<String, Vec<String>>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let audit_cache: Arc<Mutex<HashMap<String, (u64, Vec<crate::audit::AuditEvent>)>>> =
            Arc::new(Mutex::new(HashMap::new()));
        let audit_history: Arc<Mutex<crate::audit::AuditHistory>> =
            Arc::new(Mutex::new(crate::audit::AuditHistory::load()));

        step!("allocs done");

        // Open (or create) the full-text search index.
        let search_index = Arc::new(Mutex::new(SearchIndex::open().unwrap_or_else(|e| {
            log_debug(&format!("search index open failed, retrying fresh: {e}"));
            // If the DB is corrupt, delete and retry.
            if let Some(home) = crate::session::real_home_dir() {
                let _ = fs::remove_file(home.join(".fleet").join("fleet-search.db"));
            }
            SearchIndex::open().expect("search index open failed twice")
        })));

        // Open (or create) the daily report store.
        let report_store = Arc::new(Mutex::new(
            crate::daily_report::ReportStore::open().unwrap_or_else(|e| {
                log_debug(&format!("report store open failed, retrying fresh: {e}"));
                if let Some(home) = crate::session::real_home_dir() {
                    let _ = fs::remove_file(home.join(".fleet").join("fleet-reports.db"));
                }
                crate::daily_report::ReportStore::open().expect("report store open failed twice")
            }),
        ));

        step!("DBs opened");

        // ── Startup zombie recovery ───────────────────────────────────────
        // Start the outbound mobile relay channel (outbound WS to fleet-relay);
        // no-op unless enabled with a secret in ~/.fleet/mobile-relay.json.
        // The desktop outranks a headless `fleet serve` / `fleet webui` for the
        // machine's single agent role, so declare our kind before joining.
        claw_fleet_core::mobile_relay::set_desktop_agent();
        claw_fleet_core::mobile_relay::ensure_ws_client();
        step!("zombie recovery done");

        // Dedicated indexer thread — receives session lists via channel,
        // coalesces rapid requests, and runs indexing off the scan threads.
        let (index_tx, index_rx) = std::sync::mpsc::channel::<IndexRequest>();
        {
            let idx = search_index.clone();
            std::thread::Builder::new()
                .name("fleet-search-indexer".into())
                .spawn(move || {
                    indexer_thread(idx, index_rx);
                })
                .expect("failed to spawn indexer thread");
        }

        step!("indexer spawned");

        // Auto-resume scheduler dedup map — cloned into watcher/poll threads.
        let auto_resume_last_fire: Arc<Mutex<HashMap<String, Instant>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Count of auto-resume `claude --resume` processes currently alive.
        // Bounds how many we fire per tick (cap - in_flight) so a tick that
        // finds hundreds of eligible sessions can't spawn hundreds of ~150MB
        // processes at once — that was the 40GB startup runaway. Decremented by
        // each spawned process's reaper via the on_exit callback.
        let auto_resume_in_flight: Arc<AtomicUsize> = Arc::new(AtomicUsize::new(0));

        // Consecutive resume-failure count per session. A session whose resume
        // keeps failing is backed off (skipped) so it stops being re-fired
        // forever — the field log showed 24k+ such doomed spawns. A success
        // resets the count. Cloned into watcher/poll/ticker threads.
        let auto_resume_failures: Arc<Mutex<HashMap<String, u32>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Per-session server-error retry count, incremented each time a retry is
        // FIRED (not on exit) and reset once the session leaves ServerErrored.
        // Caps retries per error episode at `max_server_error_retries` so a
        // turn that keeps erroring — or a server that stays down — stops
        // re-firing forever, independent of the resume process's exit code.
        let auto_resume_server_errors: Arc<Mutex<HashMap<String, u32>>> =
            Arc::new(Mutex::new(HashMap::new()));

        // Cancellation flag for long-running threads. Flipped to false by `Drop`
        // so old threads exit when the backend is replaced.
        let running = Arc::new(AtomicBool::new(true));

        // Shared gate so the initial scan thread and the polling thread never
        // run concurrent scans (see ScanGate doc above).
        let scan_gate: Arc<ScanGate> = Arc::new(ScanGate::new());

        // Republish the current list the moment anything in this process spawns
        // a session (the composer, a phone, a handoff…), so its provisional row
        // reaches the UI now rather than with the next rescan.
        {
            let app_fs = app.clone();
            let sess_fs = sessions.clone();
            claw_fleet_core::fresh_spawns::set_listener(move || {
                let snapshot = sess_fs.lock().unwrap().clone();
                emit_sessions(&app_fs, &snapshot);
                publish_mobile_from_tracker();
            });
        }

        // Initial scan — run in a background thread so the UI appears immediately.
        {
            let app_bg = app.clone();
            let sess_bg = sessions.clone();
            let sources_bg = sources.clone();
            let idx_tx = index_tx.clone();
            let gate_bg = scan_gate.clone();
            std::thread::spawn(move || {
                // Wait rather than skip: rescan rounds hold off until this
                // scan seeds the list (see `ScanGate`).
                let _slot = gate_bg.enter();
                let started = Instant::now();
                let initial = crate::session::scan_all_sources(&sources_bg);
                let elapsed = started.elapsed();
                if elapsed > Duration::from_secs(30) {
                    log_debug(&format!(
                        "[BACKEND-INIT] initial scan slow: took {}s",
                        elapsed.as_secs()
                    ));
                }
                *sess_bg.lock().unwrap() = initial.clone();
                gate_bg.mark_seeded();
                emit_sessions(&app_bg, &initial);
                let _ = app_bg.emit("scan-ready", true);
                crate::update_tray(&app_bg, &initial);
                publish_mobile_from_tracker();

                // Send to indexer thread (non-blocking).
                let _ = idx_tx.send(sessions_to_index_request(&initial));
            });
        }

        step!("scan thread spawned");

        // Set up filesystem watcher for all sources that use Filesystem strategy.
        let (tx, rx) = std::sync::mpsc::channel();
        let mut watcher =
            RecommendedWatcher::new(tx, Config::default()).expect("failed to create file watcher");

        // Collect all trigger extensions across sources.
        let mut all_trigger_exts: HashSet<&'static str> = HashSet::new();
        // Track all dirs being watched so we don't add duplicates for memory paths.
        let mut watched_dirs: HashSet<std::path::PathBuf> = HashSet::new();
        for source in sources.iter() {
            if matches!(source.watch_strategy(), WatchStrategy::Filesystem) {
                for dir in source.watch_paths() {
                    if dir.is_dir() {
                        if let Err(e) = watcher.watch(&dir, RecursiveMode::Recursive) {
                            eprintln!("[LocalBackend] failed to watch {:?}: {}", dir, e);
                        } else {
                            watched_dirs.insert(dir);
                        }
                    }
                }
                for ext in source.trigger_extensions() {
                    all_trigger_exts.insert(ext);
                }
            }
        }

        // From here on this watcher reports what moves, so these sources may
        // stop re-checking quiet files. Not one whose dirs are not all watched.
        let mut noted_sources: Vec<usize> = Vec::new();
        for (idx, source) in sources.iter().enumerate() {
            let paths = source.watch_paths();
            if matches!(source.watch_strategy(), WatchStrategy::Filesystem)
                && !paths.is_empty()
                && paths.iter().all(|p| watched_dirs.contains(p))
            {
                source.note_changed(Some(&[]));
                noted_sources.push(idx);
            }
        }

        step!("watch paths registered");

        // Also watch memory_watch_paths() for every source (filesystem or polling)
        // that stores memory outside of its session watch dirs.
        for source in sources.iter() {
            for dir in source.memory_watch_paths() {
                if dir.is_dir() && !watched_dirs.contains(&dir) {
                    if let Err(e) = watcher.watch(&dir, RecursiveMode::Recursive) {
                        eprintln!("[LocalBackend] failed to watch memory {:?}: {}", dir, e);
                    } else {
                        watched_dirs.insert(dir);
                    }
                }
            }
        }

        step!("memory watch paths registered");

        // Watch the installed runtime skill roots so Fleet can auto-reconcile
        // cross-runtime skills (opt-in; see `skill_sync::auto_reconcile`). Only
        // the process that *owns* the skill files — the desktop LocalBackend —
        // runs this; remote auto-reconcile is deliberately out of scope for the
        // MVP (manual adopt/sync/unlink already work through LocalBackend).
        let mut skills_watch_dirs: Vec<std::path::PathBuf> = Vec::new();
        if let Some(claude) = crate::session::get_claude_dir() {
            skills_watch_dirs.push(claude.join("skills"));
        }
        // Codex discovers skills from `$CODEX_HOME/skills` (default
        // `~/.codex/skills`), not the legacy `~/.agents/skills`.
        if let Some(codex) = crate::session::get_codex_dir() {
            skills_watch_dirs.push(codex.join("skills"));
        }
        // agy reads global user skills from `~/.gemini/skills` when installed
        // (`~/.gemini/antigravity-cli` exists).
        if claw_fleet_core::agy_source::agy_home().is_some_and(|d| d.is_dir()) {
            if let Some(home) = crate::session::real_home_dir() {
                skills_watch_dirs.push(home.join(".gemini").join("skills"));
            }
        }
        for dir in &skills_watch_dirs {
            if dir.is_dir() && !watched_dirs.contains(dir) {
                if let Err(e) = watcher.watch(dir, RecursiveMode::Recursive) {
                    eprintln!("[LocalBackend] failed to watch skills {:?}: {}", dir, e);
                } else {
                    watched_dirs.insert(dir.clone());
                }
            }
        }

        step!("skills watch paths registered");

        // Enabling auto-sync (or restarting with it on) is not a filesystem
        // event, so the watcher won't retroactively adopt skills that already
        // existed. Reconcile once at startup so an opted-in user's current
        // skills are collected without needing a fresh drop. Gated + best-effort.
        if crate::skill_sync::auto_sync_enabled() && crate::skill_sync::both_runtimes_present() {
            match crate::skill_sync::auto_reconcile() {
                Ok(report) if !report.actions.is_empty() || !report.conflicts.is_empty() => {
                    log_debug(&format!(
                        "[SKILL-AUTOSYNC] startup reconcile: {} actions, {} conflicts",
                        report.actions.len(),
                        report.conflicts.len()
                    ));
                }
                Ok(_) => {}
                Err(e) => log_debug(&format!("[SKILL-AUTOSYNC] startup reconcile failed: {e}")),
            }
        }

        step!("skills startup reconcile done");

        crate::fleet_dir_gate::start();
        step!("fleet dir gate started");

        crate::library_watch::start(app.clone());
        step!("library watch started");

        // Shared analyzing set — prevents duplicate analysis when both the
        // filesystem watcher and the polling thread detect the same transition.
        let analyzing: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::new()));

        // Clone Arcs for the watcher thread.
        let app2 = app.clone();
        let sess2 = sessions.clone();
        let gate_fs = scan_gate.clone();
        let sources2 = sources.clone();
        let wa2 = waiting_alerts.clone();
        let so2 = session_outcomes.clone();
        let locale2 = locale.clone();
        let llm_config2 = llm_config.clone();
        let watch2 = watch.clone();
        let analyzing2 = analyzing.clone();
        let idx_tx2 = index_tx.clone();
        let ar2 = auto_resume_last_fire.clone();
        let arif2 = auto_resume_in_flight.clone();
        let arfail2 = auto_resume_failures.clone();
        let arse2 = auto_resume_server_errors.clone();

        // Pre-compute each filesystem source's watch dirs for fast path matching.
        let source_watch_dirs: Vec<(usize, Vec<std::path::PathBuf>)> = sources
            .iter()
            .enumerate()
            .filter(|(_, s)| matches!(s.watch_strategy(), WatchStrategy::Filesystem))
            .map(|(i, s)| (i, s.watch_paths()))
            .collect();

        // Index of the codex source, for the [CODEX-WATCH] probe below.
        let codex_source_idx = sources.iter().position(|s| s.name() == "codex");
        // The Claude source rescans by transcript path, so its events are
        // collected as paths rather than marking the whole source dirty.
        let claude_source_idx = sources.iter().position(|s| s.name() == CLAUDE_SOURCE);

        // Filesystem watcher thread — batches events so we rescan at most once
        // every 2 seconds, while still tailing the viewed session immediately.
        // Only rescans sources whose watch directories contain changed paths.
        std::thread::spawn(move || {
            let mut prev_statuses: HashMap<String, SessionStatus> = HashMap::new();
            let analyzing = analyzing2;
            let mut last_rescan = Instant::now();
            let mut last_memory_rescan = Instant::now();
            let rescan_interval = Duration::from_secs(2);
            let memory_rescan_interval = Duration::from_secs(1);
            // Track which source indices have pending changes (replaces boolean flag).
            let mut dirty_sources: HashSet<usize> = HashSet::new();
            // Claude transcripts that moved since the last flush.
            let mut dirty_paths: HashSet<std::path::PathBuf> = HashSet::new();
            let mut pending_memory_rescan = false;
            let mut last_skills_reconcile = Instant::now();
            let skills_reconcile_interval = Duration::from_secs(2);
            let mut pending_skills_reconcile = false;

            // Rate-limited probe for the intermittent codex sidebar staleness:
            // separates "fs events for ~/.codex never arrived" (this log stays
            // silent while a rollout is being appended) from "events arrived
            // but the codex rescan/tail never ran" (evts>0 with flushes=0 or
            // tail_miss>0). One summary line at most every 15s.
            let mut codex_probe_last_log = Instant::now();
            let mut codex_probe_events: u64 = 0;
            let mut codex_probe_latest = String::new();
            let mut codex_probe_tail_match: u64 = 0;
            let mut codex_probe_tail_miss: u64 = 0;
            let mut codex_probe_flushes: u64 = 0;

            // FSEvents starvation fallback: macOS delivers no modify events for
            // a file appended through a long-held fd — only create and close
            // fire — and Codex holds its rollout fd open for the whole turn, so
            // during a long turn the event path above stays silent and the
            // codex snapshot freezes at the last event. Every 10s, stat the
            // snapshot's rollout paths and mark the codex source dirty when the
            // disk is fresher (codex_source::codex_stale_rollout_paths).
            let codex_mtime_probe_interval = Duration::from_secs(10);
            let mut last_codex_mtime_probe = Instant::now();

            loop {
                // Wait for events; use a short timeout when a rescan is pending
                // so we flush it promptly after the coalescing window.
                let has_pending = !dirty_sources.is_empty() || !dirty_paths.is_empty();
                let timeout = if has_pending || pending_memory_rescan || pending_skills_reconcile {
                    let remaining_session = if has_pending {
                        rescan_interval.saturating_sub(last_rescan.elapsed())
                    } else {
                        Duration::from_secs(60)
                    };
                    let remaining_memory = if pending_memory_rescan {
                        memory_rescan_interval.saturating_sub(last_memory_rescan.elapsed())
                    } else {
                        Duration::from_secs(60)
                    };
                    let remaining_skills = if pending_skills_reconcile {
                        skills_reconcile_interval.saturating_sub(last_skills_reconcile.elapsed())
                    } else {
                        Duration::from_secs(60)
                    };
                    remaining_session
                        .min(remaining_memory)
                        .min(remaining_skills)
                } else {
                    Duration::from_secs(60)
                };
                // Never sleep past the next codex mtime probe — with zero fs
                // events (the starved case) the 60s idle timeout would
                // otherwise delay the fallback by up to a minute.
                let timeout = if codex_source_idx.is_some() {
                    timeout.min(
                        codex_mtime_probe_interval.saturating_sub(last_codex_mtime_probe.elapsed()),
                    )
                } else {
                    timeout
                };

                match rx.recv_timeout(timeout) {
                    Ok(Ok(event)) => {
                        // Before any filter below: sources drop what they
                        // remember about these paths right away, so whichever
                        // thread scans next reads the disk. The kernel sets
                        // the rescan flag when it dropped events.
                        let missed = event.need_rescan();
                        for idx in noted_sources.iter() {
                            sources2[*idx]
                                .note_changed((!missed).then_some(event.paths.as_slice()));
                        }
                        if !matches!(
                            event.kind,
                            EventKind::Create(_) | EventKind::Modify(_) | EventKind::Remove(_)
                        ) {
                            continue;
                        }

                        // A skill dir appearing or disappearing under a watched
                        // skills root should trigger a debounced reconcile pass.
                        let is_create_or_remove =
                            matches!(event.kind, EventKind::Create(_) | EventKind::Remove(_));

                        for path in &event.paths {
                            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

                            if is_create_or_remove
                                && skills_watch_dirs.iter().any(|d| path.starts_with(d))
                            {
                                pending_skills_reconcile = true;
                            }

                            // Claude writes Markdown under `memory/`; Codex
                            // writes under `memories/` and updates a SQLite WAL.
                            if (ext == "md" && path_is_in_memory_dir(path))
                                || path_is_codex_memory_db(path)
                            {
                                pending_memory_rescan = true;
                            }

                            if !all_trigger_exts.contains(ext) {
                                continue;
                            }
                            // Only Fleet's own sessions are listed, so a
                            // transcript no launch note claims is not worth a
                            // rescan (a `claude` the user runs by hand).
                            if matches!(ext, "jsonl" | "zst")
                                && !claw_fleet_core::launch_spec::transcript_path_is_registered(path)
                            {
                                continue;
                            }

                            // Mark only the source(s) whose watch dirs contain this
                            // path. A Claude transcript goes in by path; anything
                            // else under the Claude dirs is left to the periodic
                            // full round.
                            for (idx, dirs) in &source_watch_dirs {
                                if dirs.iter().any(|d| path.starts_with(d)) {
                                    if Some(*idx) == claude_source_idx {
                                        if ext == "jsonl" {
                                            dirty_paths.insert(path.clone());
                                        }
                                    } else {
                                        dirty_sources.insert(*idx);
                                    }
                                }
                            }

                            // Tail the currently-viewed session immediately (keeps
                            // the detail view responsive even while rescans are batched).
                            if ext == "jsonl" {
                                let path_str = path.to_string_lossy();
                                let is_codex_path = path_str.contains("/.codex/");
                                if is_codex_path {
                                    codex_probe_events += 1;
                                    codex_probe_latest = path
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_default();
                                }
                                if let Some(ref vpath) = watch2.current_path() {
                                    if vpath == path_str.as_ref() {
                                        emit_tail_lines(sources2.as_slice(), path, &app2, &watch2);
                                        if is_codex_path {
                                            codex_probe_tail_match += 1;
                                        }
                                    } else if is_codex_path && vpath.contains("/.codex/") {
                                        // Viewing a codex session while a codex
                                        // rollout changed under a different path —
                                        // candidate for the frozen-detail symptom.
                                        codex_probe_tail_miss += 1;
                                    }
                                }
                            }
                        }
                    }
                    Ok(Err(_)) => {
                        // Events may have been lost with it.
                        for idx in noted_sources.iter() {
                            sources2[*idx].note_changed(None);
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
                }

                // Run the codex mtime probe (see declaration above). Placed
                // before the flush so a stale hit rescans in this iteration.
                if codex_source_idx.is_some()
                    && last_codex_mtime_probe.elapsed() >= codex_mtime_probe_interval
                {
                    let stale = {
                        let snapshot = sess2.lock().unwrap();
                        claw_fleet_core::codex_source::codex_stale_rollout_paths(&snapshot)
                    };
                    if !stale.is_empty() {
                        if let Some(idx) = codex_source_idx {
                            dirty_sources.insert(idx);
                        }
                        log_debug(&format!(
                            "[CODEX-WATCH] mtime-probe stale={} first={}",
                            stale.len(),
                            stale.first().map(String::as_str).unwrap_or(""),
                        ));
                    }
                    last_codex_mtime_probe = Instant::now();
                }

                // Flush the batched session rescan once the coalescing window
                // has elapsed and the scan slot is ours. Without the slot (the
                // initial scan has not seeded the list, or a poll round is in
                // flight) the dirty sets are kept for a later iteration.
                let flush_slot = if (!dirty_sources.is_empty() || !dirty_paths.is_empty())
                    && last_rescan.elapsed() >= rescan_interval
                {
                    gate_fs.try_enter_round()
                } else {
                    None
                };
                if let Some(_slot) = flush_slot {
                    if codex_source_idx.is_some_and(|i| dirty_sources.contains(&i)) {
                        codex_probe_flushes += 1;
                    }
                    incremental_rescan_and_emit(
                        &sources2,
                        &app2,
                        &sess2,
                        &so2,
                        &dirty_sources,
                        &dirty_paths,
                        None,
                        &idx_tx2,
                    );
                    detect_waiting_transitions(
                        &sess2,
                        &mut prev_statuses,
                        &analyzing,
                        &wa2,
                        &so2,
                        &app2,
                        &locale2,
                        &llm_config2,
                    );
                    claw_fleet_core::headless_runtime::maybe_fire_auto_resume(
                        &sess2, &ar2, &arif2, &arfail2, &arse2,
                    );
                    claw_fleet_core::headless_runtime::maybe_drain_pending_messages(&sess2);
                    last_rescan = Instant::now();
                    dirty_sources.clear();
                    dirty_paths.clear();
                }

                // Flush the batched memory rescan — just emit the event; the
                // frontend calls `list_memories` itself.
                if pending_memory_rescan && last_memory_rescan.elapsed() >= memory_rescan_interval {
                    let _ = app2.emit("memories-updated", ());
                    last_memory_rescan = Instant::now();
                    pending_memory_rescan = false;
                }

                // Flush the batched cross-runtime skill reconcile. Opt-in
                // (`auto_sync_enabled`) and gated on at least two runtimes being
                // present, so single-runtime users and users who never opted in
                // are untouched. `auto_reconcile` is idempotent, so the watch
                // events its own writes produce are no-ops on the next pass.
                if pending_skills_reconcile
                    && last_skills_reconcile.elapsed() >= skills_reconcile_interval
                {
                    if crate::skill_sync::auto_sync_enabled()
                        && crate::skill_sync::both_runtimes_present()
                    {
                        match crate::skill_sync::auto_reconcile() {
                            Ok(report)
                                if !report.actions.is_empty() || !report.conflicts.is_empty() =>
                            {
                                log_debug(&format!(
                                    "[SKILL-AUTOSYNC] reconciled: {} actions, {} conflicts",
                                    report.actions.len(),
                                    report.conflicts.len()
                                ));
                            }
                            Ok(_) => {}
                            Err(e) => log_debug(&format!("[SKILL-AUTOSYNC] reconcile failed: {e}")),
                        }
                    }
                    last_skills_reconcile = Instant::now();
                    pending_skills_reconcile = false;
                }

                // Flush the [CODEX-WATCH] probe summary (see declaration above).
                if (codex_probe_events > 0 || codex_probe_flushes > 0)
                    && codex_probe_last_log.elapsed() >= Duration::from_secs(15)
                {
                    log_debug(&format!(
                        "[CODEX-WATCH] evts={} latest={} tail_match={} tail_miss={} flushes={} window={}s",
                        codex_probe_events,
                        codex_probe_latest,
                        codex_probe_tail_match,
                        codex_probe_tail_miss,
                        codex_probe_flushes,
                        codex_probe_last_log.elapsed().as_secs(),
                    ));
                    codex_probe_last_log = Instant::now();
                    codex_probe_events = 0;
                    codex_probe_latest.clear();
                    codex_probe_tail_match = 0;
                    codex_probe_tail_miss = 0;
                    codex_probe_flushes = 0;
                }
            }
        });

        // Polling thread for sources with WatchStrategy::Poll.
        let has_poll_sources = sources
            .iter()
            .any(|s| matches!(s.watch_strategy(), WatchStrategy::Poll(_)));
        if has_poll_sources {
            // Fast 1s live-tail follower for polling sources (e.g. `agy://`, `dsh://`).
            // The filesystem watcher above only sees `.jsonl` files, so without this
            // loop the main detail view never received `session-tail` for poll sources.
            // Idle cost is near zero: it only calls `tail_incremental` when the
            // currently-viewed session belongs to a `WatchStrategy::Poll` source.
            {
                let app_tail = app.clone();
                let sources_tail = sources.clone();
                let watch_tail = watch.clone();
                let running_tail = running.clone();
                std::thread::spawn(move || {
                    loop {
                        std::thread::sleep(Duration::from_secs(1));
                        if !running_tail.load(Ordering::SeqCst) {
                            break;
                        }
                        if let Some(vpath) = watch_tail.current_path() {
                            emit_poll_tail_lines(
                                sources_tail.as_slice(),
                                &vpath,
                                &app_tail,
                                &watch_tail,
                            );
                        }
                    }
                });
            }

            let app3 = app.clone();
            let sess3 = sessions.clone();
            let sources3 = sources.clone();
            let wa3 = waiting_alerts.clone();
            let so3 = session_outcomes.clone();
            let locale3 = locale.clone();
            let llm_config3 = llm_config.clone();
            let analyzing3 = analyzing.clone();
            let idx_tx3 = index_tx.clone();
            let ar3 = auto_resume_last_fire.clone();
            let arif3 = auto_resume_in_flight.clone();
            let arfail3 = auto_resume_failures.clone();
            let arse3 = auto_resume_server_errors.clone();

            // Indices of polling sources — only these need rescanning on each tick.
            let poll_source_indices: HashSet<usize> = sources
                .iter()
                .enumerate()
                .filter(|(_, s)| matches!(s.watch_strategy(), WatchStrategy::Poll(_)))
                .map(|(i, _)| i)
                .collect();

            let running_poll = running.clone();
            let gate_poll = scan_gate.clone();
            std::thread::spawn(move || {
                let mut prev_statuses: HashMap<String, SessionStatus> = HashMap::new();
                let analyzing = analyzing3;

                // Use the shortest poll interval among all polling sources.
                let interval = sources3
                    .iter()
                    .filter_map(|s| match s.watch_strategy() {
                        WatchStrategy::Poll(d) => Some(d),
                        _ => None,
                    })
                    .min()
                    .unwrap_or(Duration::from_secs(5));

                // The initial-scan thread emits `scan-ready` once its first scan
                // finishes (see above). But it early-returns *without* emitting
                // when another scan already holds the gate, and this poll thread
                // never emitted readiness at all — so on that race the frontend
                // could stay stuck on "scanning…" forever. Emit `scan-ready` once
                // after this thread's first completed scan too. The event is
                // idempotent (frontend just sets `scanReady = true`), so the
                // common case where the initial scan already emitted is harmless.
                let mut emitted_scan_ready = false;
                let mut poll_skip = PollSkip::default();

                loop {
                    std::thread::sleep(interval);
                    if !running_poll.load(Ordering::SeqCst) {
                        break;
                    }
                    // Skip this round if the initial scan (or a previous poll
                    // tick) is still running — on machines with massive session
                    // history a single scan can take tens of seconds and a
                    // second concurrent scan pushes the process into pagefile
                    // thrashing.
                    let _slot = match gate_poll.try_enter_round() {
                        Some(g) => g,
                        None => {
                            log_debug("[POLL] skip tick: previous scan still in flight");
                            continue;
                        }
                    };
                    let started = Instant::now();
                    incremental_rescan_and_emit(
                        &sources3,
                        &app3,
                        &sess3,
                        &so3,
                        &poll_source_indices,
                        &HashSet::new(),
                        Some(&mut poll_skip),
                        &idx_tx3,
                    );
                    if !emitted_scan_ready {
                        let _ = app3.emit("scan-ready", true);
                        emitted_scan_ready = true;
                    }
                    let elapsed = started.elapsed();
                    if elapsed > Duration::from_secs(30) {
                        log_debug(&format!("[POLL] scan slow: took {}s", elapsed.as_secs()));
                    }
                    detect_waiting_transitions(
                        &sess3,
                        &mut prev_statuses,
                        &analyzing,
                        &wa3,
                        &so3,
                        &app3,
                        &locale3,
                        &llm_config3,
                    );
                    claw_fleet_core::headless_runtime::maybe_fire_auto_resume(
                        &sess3, &ar3, &arif3, &arfail3, &arse3,
                    );
                    claw_fleet_core::headless_runtime::maybe_drain_pending_messages(&sess3);
                }
            });
        }

        // Dedicated auto-resume ticker. The watch thread only fires when JSONL
        // files change, and rate-limited sessions produce no writes — without
        // this ticker, `resets_at` could pass with nobody checking until some
        // other session happens to wake the watcher.
        {
            let sess_ar = sessions.clone();
            let ar_ar = auto_resume_last_fire.clone();
            let arif_ar = auto_resume_in_flight.clone();
            let arfail_ar = auto_resume_failures.clone();
            let arse_ar = auto_resume_server_errors.clone();
            let running_ar = running.clone();
            let app_ar = app.clone();
            std::thread::spawn(move || {
                // Stall-watchdog bookkeeping, per app run: interrupts already
                // fired per session (hard cap) and the last fire time (cooldown),
                // so a turn that re-stalls after every resume can't be
                // interrupt-looped forever.
                let mut stall_fired: HashMap<String, u32> = HashMap::new();
                let mut stall_last_fire: HashMap<String, Instant> = HashMap::new();
                // When the previous tick's *body* finished, so a late tick can be
                // told apart from a slow one. This ticker is the only thing that
                // unsticks a `proc_alive` nobody rescanned (and therefore the only
                // thing that drains a queued follow-up on a session that stopped
                // writing), so how punctual it actually is has to be observable —
                // the 2026-09-09 ~108s stall was invisible because neither this
                // loop nor the watch-path rescan logged a single line.
                let mut last_tick_end: Option<Instant> = None;
                // At startup, not one interval in: see `headless_runtime::run`.
                claw_fleet_core::headless_runtime::reconcile_timers();
                loop {
                    std::thread::sleep(Duration::from_secs(30));
                    if !running_ar.load(Ordering::SeqCst) {
                        break;
                    }
                    let tick_started = Instant::now();
                    if let Some(prev) = last_tick_end {
                        let gap = prev.elapsed();
                        if gap >= Duration::from_secs(40) {
                            log_debug(&format!(
                                "[LIVENESS-TICK] late: {:.1}s since previous tick finished (sleep is 30s)",
                                gap.as_secs_f64()
                            ));
                        }
                    }
                    // Heal Codex AND Claude sessions frozen at `proc_alive = true`
                    // by a turn that ended without a final transcript write — a
                    // Codex turn cut off with no `task_complete`, or a headless
                    // `claude -p` that exits on hitting the usage limit. No write
                    // means the fs-watcher never rescans them. Runs before the
                    // drain and auto-resume below so both see the corrected
                    // `proc_alive == false`.
                    refresh_dead_codex_liveness_and_emit(&sess_ar, &app_ar);
                    // Interrupt Codex turns that are alive but hung (process up,
                    // rollout silent past the threshold, not waiting on a decision
                    // card). The SIGINT makes codex record `turn_aborted` and exit;
                    // the liveness refresh above then clamps it on the next tick and
                    // the drain below delivers the queued continuation note.
                    claw_fleet_core::headless_runtime::maybe_interrupt_stalled_codex(
                        &sess_ar,
                        &mut stall_fired,
                        &mut stall_last_fire,
                    );
                    claw_fleet_core::headless_runtime::maybe_fire_auto_resume(
                        &sess_ar, &ar_ar, &arif_ar, &arfail_ar, &arse_ar,
                    );
                    claw_fleet_core::headless_runtime::maybe_drain_pending_messages(&sess_ar);
                    claw_fleet_core::headless_runtime::reconcile_timers();
                    // The scope migration's last phase waits for older Fleet
                    // sessions to exit; see `scope_migration::run`.
                    claw_fleet_core::scope_migration::run_and_log("desktop");
                    // Wake a fresh session for plans nobody is responsible for
                    // any more. Self-throttled and off-thread; see `plan_revive`.
                    claw_fleet_core::plan_revive::maybe_tick_in_background();

                    // Reclaim the dev servers / persistent browsers finished
                    // sessions left running. Deliberately after the liveness
                    // refresh above, so `proc_alive` is the corrected value and
                    // a session that just ended is already visible as dead.
                    // Only sessions Fleet actually knows about are eligible —
                    // see `orphan_reaper::select_reapable`.
                    let dead: std::collections::HashSet<String> = sess_ar
                        .lock()
                        .map(|s| {
                            s.iter()
                                .filter(|x| !x.proc_alive)
                                .map(|x| x.id.clone())
                                .collect()
                        })
                        .unwrap_or_default();
                    if !dead.is_empty() {
                        claw_fleet_core::orphan_reaper::reap_orphaned_session_processes(&dead);
                    }
                    let body = tick_started.elapsed();
                    if body >= Duration::from_secs(5) {
                        log_debug(&format!(
                            "[LIVENESS-TICK] slow body: {:.1}s",
                            body.as_secs_f64()
                        ));
                    }
                    last_tick_end = Some(Instant::now());
                }
            });
        }

        // Consumer heartbeat — tells `fleet guard`/`fleet elicitation` that a
        // head is alive and will consume requests.  Without this they fall
        // through (allow / native UI) instead of blocking Claude for 120s.
        //
        // Interval kept tight (500ms) so brief macOS process throttling — e.g.
        // during window resize drag — can't push the file's timestamp past the
        // hook's liveness_window (30s) and trigger a spurious panel-vanish.
        //
        // Self-check: the loop reports why an iteration was late, and the two
        // causes are measured separately because they call for opposite fixes.
        //
        // The iteration-to-iteration gap spans the *previous* iteration's
        // `write_heartbeat()` as well as the sleep, so a slow filesystem used to
        // be indistinguishable here from the thread being descheduled — and the
        // old single log line asserted the latter ("process likely
        // suspended/throttled") for both. 2532 of those lines sent a diagnosis
        // after App Nap and memory pressure for weeks. An A/B isolation run on
        // 2026-09-06 settled it: writes to `~/.fleet/` took 3.2s while a
        // bare-sleep thread in the same process saw zero drift, so every
        // multi-second value came from the write (wiki
        // `desktop/heartbeat-stall-is-io`).
        //
        // So: time the write on its own, subtract it from the gap, and let each
        // half speak for itself. Both can fire in one iteration.
        {
            let running_hb = running.clone();
            std::thread::spawn(move || {
                use claw_fleet_core::consumer_heartbeat::{
                    scheduling_gap, SLOW_WRITE_WARN, STALL_WARN,
                };
                let mut last_tick: Option<Instant> = None;
                // The write that happened inside the gap we are about to
                // measure — i.e. the previous iteration's.
                let mut write_in_gap = Duration::ZERO;
                loop {
                    if !running_hb.load(Ordering::SeqCst) {
                        break;
                    }
                    let now = Instant::now();
                    if let Some(prev) = last_tick {
                        let gap = now.saturating_duration_since(prev);
                        let sched = scheduling_gap(gap, write_in_gap);
                        if sched >= STALL_WARN {
                            claw_fleet_core::log_debug(&format!(
                                "[heartbeat] self-check: scheduling gap {:.2}s (expected ~0.5s; \
                                 gap {:.2}s minus {:.0}ms of heartbeat write — process starved, \
                                 not blocked on IO)",
                                sched.as_secs_f64(),
                                gap.as_secs_f64(),
                                write_in_gap.as_secs_f64() * 1000.0,
                            ));
                        }
                    }
                    last_tick = Some(now);
                    let write_started = Instant::now();
                    claw_fleet_core::consumer_heartbeat::write_heartbeat();
                    write_in_gap = write_started.elapsed();
                    if write_in_gap >= SLOW_WRITE_WARN {
                        claw_fleet_core::log_debug(&format!(
                            "[heartbeat] slow write: {:.2}s to write ~/.fleet/consumer.heartbeat \
                             (filesystem latency, not scheduling)",
                            write_in_gap.as_secs_f64(),
                        ));
                    }
                    std::thread::sleep(Duration::from_millis(500));
                }
            });
        }

        // Guard directory watcher — polls for new guard requests from `fleet guard`.
        {
            let app_guard = app.clone();
            let sess_guard = sessions.clone();
            let running_guard = running.clone();
            std::thread::spawn(move || {
                let mut known: HashSet<String> = HashSet::new();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if !running_guard.load(Ordering::SeqCst) {
                        break;
                    }
                    // Use the strict variant so a transient `read_dir` error
                    // doesn't get conflated with "all requests vanished" and
                    // dismiss every active panel (closing the user's decision
                    // panel for no reason). On Err we just skip this tick.
                    let pending = match crate::guard::list_pending_requests_checked() {
                        Ok(v) => v,
                        Err(e) => {
                            crate::log_debug(&format!(
                                "[guard watcher] read_dir failed (skipping dismissal step): {e}"
                            ));
                            continue;
                        }
                    };
                    for id in &pending {
                        if known.insert(id.clone()) {
                            // New request — read it and emit a Tauri event.
                            if let Some(mut req) = crate::guard::read_request(id) {
                                claw_fleet_core::pending_decisions::decorate(&mut req, &sess_guard.lock().unwrap());
                                if claw_fleet_core::incognito::is_incognito(&req.session_id) {
                                    crate::log_debug(&format!(
                                        "[guard] new request: {id} (incognito session)"
                                    ));
                                } else {
                                    crate::log_debug(&format!(
                                        "[guard] new request: {} cmd={}",
                                        id, req.command_summary
                                    ));
                                }
                                let _ = app_guard.emit("guard-request", &req);
                                publish_mobile_decision(
                                    "guard",
                                    &req,
                                    format!(
                                        "{} · 命令待审批",
                                        notify_workspace(&req.workspace_name)
                                    ),
                                    notify_preview(&req.command_summary),
                                );
                            }
                        }
                    }
                    // Emit a dismiss event for any known id that no longer has
                    // a pending request file (answered by another client, or
                    // timed out / cleaned up by `fleet guard`).
                    for id in known.iter().filter(|id| !pending.contains(*id)) {
                        let _ = app_guard.emit("guard-dismissed", id.clone());
                        claw_fleet_core::mobile_relay::publish_decision_resolved("guard", id);
                    }
                    known.retain(|id| pending.contains(id));
                }
            });
        }

        // Elicitation directory watcher — polls for new elicitation requests from `fleet elicitation`.
        {
            let app_elicit = app.clone();
            let sess_elicit = sessions.clone();
            let running_elicit = running.clone();
            std::thread::spawn(move || {
                let mut known: HashSet<String> = HashSet::new();
                // Ids we've already told the UI are parked, so the flip is
                // announced once rather than on every 500ms tick.
                let mut newly_parked: HashSet<String> = HashSet::new();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if !running_elicit.load(Ordering::SeqCst) {
                        break;
                    }
                    let pending = match crate::elicitation::list_pending_requests_checked() {
                        Ok(v) => v,
                        Err(e) => {
                            crate::log_debug(&format!(
                                "[elicitation watcher] read_dir failed (skipping dismissal step): {e}"
                            ));
                            continue;
                        }
                    };
                    // Parking deletes the request file, so without this union the
                    // dismissal step below would read the card as resolved and yank it
                    // off screen — precisely what parking exists to avoid. The card is
                    // still pending; it just lives in the parked store now.
                    let parked_ids = claw_fleet_core::parked::ids_of(
                        claw_fleet_core::parked::ParkedKind::Elicitation,
                    );
                    let mut pending = pending;
                    pending.extend(parked_ids.iter().cloned());
                    for id in &parked_ids {
                        // Announce the moment a card the UI already shows becomes
                        // parked, so it can badge itself — `known` alone can't carry
                        // that, it only tracks existence.
                        if known.contains(id) && newly_parked.insert(id.clone()) {
                            let _ = app_elicit.emit("decision-parked", id.clone());
                        }
                    }
                    for id in &pending {
                        if known.insert(id.clone()) {
                            if let Some(mut req) =
                                crate::elicitation::read_request(id).or_else(|| {
                                    claw_fleet_core::parked::request_of::<
                                        crate::elicitation::ElicitationRequest,
                                    >(id)
                                })
                            {
                                claw_fleet_core::pending_decisions::decorate(&mut req, &sess_elicit.lock().unwrap());
                                crate::log_debug(&format!(
                                    "[elicitation] new request: {} questions={}",
                                    id,
                                    req.questions.len()
                                ));
                                let _ = app_elicit.emit("elicitation-request", &req);
                                publish_mobile_decision(
                                    "elicitation",
                                    &req,
                                    format!(
                                        "{} · 有问题请示",
                                        notify_workspace(&req.workspace_name)
                                    ),
                                    notify_preview(
                                        req.questions
                                            .first()
                                            .map(|q| q.question.as_str())
                                            .unwrap_or(""),
                                    ),
                                );
                            }
                        }
                    }
                    for id in known.iter().filter(|id| !pending.contains(*id)) {
                        let _ = app_elicit.emit("elicitation-dismissed", id.clone());
                        claw_fleet_core::mobile_relay::publish_decision_resolved("elicitation", id);
                    }
                    known.retain(|id| pending.contains(id));
                }
            });
        }

        // fleet__ask directory watcher — polls for new fleet_ask requests from
        // the `fleet mcp` server. Mirror of the elicitation watcher: same
        // 500ms cadence, same orphan-filter via `list_pending_requests_checked`,
        // same `(workspace, ai_title)` resolution from the SessionInfo cache.
        // Emits `fleet-ask-request` / `fleet-ask-dismissed` Tauri events that
        // P3 wires up in the frontend.
        {
            let app_ask = app.clone();
            let sess_ask = sessions.clone();
            let running_ask = running.clone();
            std::thread::spawn(move || {
                let mut known: HashSet<String> = HashSet::new();
                // Ids we've already told the UI are parked, so the flip is
                // announced once rather than on every 500ms tick.
                let mut newly_parked: HashSet<String> = HashSet::new();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if !running_ask.load(Ordering::SeqCst) {
                        break;
                    }
                    let pending = match claw_fleet_core::mcp_ipc::list_pending_requests_checked() {
                        Ok(v) => v,
                        Err(e) => {
                            crate::log_debug(&format!(
                                "[fleet-ask watcher] read_dir failed (skipping dismissal step): {e}"
                            ));
                            continue;
                        }
                    };
                    // Parking deletes the request file, so without this union the
                    // dismissal step below would read the card as resolved and yank it
                    // off screen — precisely what parking exists to avoid. The card is
                    // still pending; it just lives in the parked store now.
                    let parked_ids = claw_fleet_core::parked::ids_of(
                        claw_fleet_core::parked::ParkedKind::FleetAsk,
                    );
                    let mut pending = pending;
                    pending.extend(parked_ids.iter().cloned());
                    for id in &parked_ids {
                        // Announce the moment a card the UI already shows becomes
                        // parked, so it can badge itself — `known` alone can't carry
                        // that, it only tracks existence.
                        if known.contains(id) && newly_parked.insert(id.clone()) {
                            let _ = app_ask.emit("decision-parked", id.clone());
                        }
                    }
                    for id in &pending {
                        if known.insert(id.clone()) {
                            if let Some(mut req) = claw_fleet_core::mcp_ipc::read_request(id)
                                .or_else(|| {
                                    claw_fleet_core::parked::request_of::<
                                        claw_fleet_core::mcp_ipc::FleetAskRequest,
                                    >(id)
                                })
                            {
                                claw_fleet_core::pending_decisions::decorate(&mut req, &sess_ask.lock().unwrap());
                                crate::log_debug(&format!(
                                    "[fleet-ask] new request: {} questions={}",
                                    id,
                                    req.questions.len()
                                ));
                                let _ = app_ask.emit("fleet-ask-request", &req);
                                publish_mobile_decision(
                                    "fleet-ask",
                                    &req,
                                    format!(
                                        "{} · 决策卡待处理",
                                        notify_workspace(&req.workspace_name)
                                    ),
                                    notify_preview(req.ai_title.as_deref().unwrap_or_else(|| {
                                        req.questions
                                            .first()
                                            .map(|q| q.question.as_str())
                                            .unwrap_or("")
                                    })),
                                );
                            }
                        }
                    }
                    for id in known.iter().filter(|id| !pending.contains(*id)) {
                        let _ = app_ask.emit("fleet-ask-dismissed", id.clone());
                        claw_fleet_core::mobile_relay::publish_decision_resolved("fleet-ask", id);
                    }
                    known.retain(|id| pending.contains(id));
                }
            });
        }

        // fleet__render_a2ui watcher — parallel channel to fleet__ask. Polls
        // `~/.fleet/fleet-render-a2ui/` for new MCP-side A2UI render requests
        // and emits `a2ui-render-request` / `a2ui-render-dismissed` Tauri
        // events that the frontend's DecisionPanel consumes.
        {
            let app_a2ui = app.clone();
            let sess_a2ui = sessions.clone();
            let running_a2ui = running.clone();
            std::thread::spawn(move || {
                let mut known: HashSet<String> = HashSet::new();
                // Ids we've already told the UI are parked, so the flip is
                // announced once rather than on every 500ms tick.
                let mut newly_parked: HashSet<String> = HashSet::new();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if !running_a2ui.load(Ordering::SeqCst) {
                        break;
                    }
                    let pending = match claw_fleet_core::mcp_a2ui_ipc::list_pending_requests_checked(
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            crate::log_debug(&format!(
                                "[a2ui-render watcher] read_dir failed (skipping dismissal step): {e}"
                            ));
                            continue;
                        }
                    };
                    // Parking deletes the request file, so without this union the
                    // dismissal step below would read the card as resolved and yank it
                    // off screen — precisely what parking exists to avoid. The card is
                    // still pending; it just lives in the parked store now.
                    let parked_ids = claw_fleet_core::parked::ids_of(
                        claw_fleet_core::parked::ParkedKind::A2uiRender,
                    );
                    let mut pending = pending;
                    pending.extend(parked_ids.iter().cloned());
                    for id in &parked_ids {
                        // Announce the moment a card the UI already shows becomes
                        // parked, so it can badge itself — `known` alone can't carry
                        // that, it only tracks existence.
                        if known.contains(id) && newly_parked.insert(id.clone()) {
                            let _ = app_a2ui.emit("decision-parked", id.clone());
                        }
                    }
                    for id in &pending {
                        if known.insert(id.clone()) {
                            if let Some(mut req) = claw_fleet_core::mcp_a2ui_ipc::read_request(id)
                                .or_else(|| {
                                    claw_fleet_core::parked::request_of::<
                                        claw_fleet_core::mcp_a2ui_ipc::A2uiRenderRequest,
                                    >(id)
                                })
                            {
                                claw_fleet_core::pending_decisions::decorate(&mut req, &sess_a2ui.lock().unwrap());
                                crate::log_debug(&format!("[a2ui-render] new request: {}", id));
                                let _ = app_a2ui.emit("a2ui-render-request", &req);
                                publish_mobile_decision(
                                    "a2ui-render",
                                    &req,
                                    format!(
                                        "{} · Agent 界面",
                                        notify_workspace(&req.workspace_name)
                                    ),
                                    notify_preview(
                                        req.ai_title.as_deref().unwrap_or("A2UI 自定义界面"),
                                    ),
                                );
                            }
                        }
                    }
                    for id in known.iter().filter(|id| !pending.contains(*id)) {
                        let _ = app_a2ui.emit("a2ui-render-dismissed", id.clone());
                        claw_fleet_core::mobile_relay::publish_decision_resolved("a2ui-render", id);
                    }
                    known.retain(|id| pending.contains(id));
                }
            });
        }

        // fleet__permission_prompt watcher — parallel channel to fleet__ask.
        // Polls `~/.fleet/permission-prompt/` for native permission prompts
        // routed from headless sessions via `--permission-prompt-tool` and
        // emits `permission-prompt-request` / `permission-prompt-dismissed`
        // Tauri events for the frontend's DecisionPanel.
        {
            let app_pp = app.clone();
            let sess_pp = sessions.clone();
            let running_pp = running.clone();
            std::thread::spawn(move || {
                let mut known: HashSet<String> = HashSet::new();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if !running_pp.load(Ordering::SeqCst) {
                        break;
                    }
                    let pending =
                        match claw_fleet_core::permission_prompt_ipc::list_pending_requests_checked(
                        ) {
                            Ok(v) => v,
                            Err(e) => {
                                crate::log_debug(&format!(
                                "[permission-prompt watcher] read_dir failed (skipping dismissal step): {e}"
                            ));
                                continue;
                            }
                        };
                    for id in &pending {
                        if known.insert(id.clone()) {
                            if let Some(mut req) =
                                claw_fleet_core::permission_prompt_ipc::read_request(id)
                            {
                                claw_fleet_core::pending_decisions::decorate(&mut req, &sess_pp.lock().unwrap());
                                crate::log_debug(&format!(
                                    "[permission-prompt] new request: {} tool={}",
                                    id, req.tool_name
                                ));
                                let _ = app_pp.emit("permission-prompt-request", &req);
                                publish_mobile_decision(
                                    "permission-prompt",
                                    &req,
                                    format!("{} · 权限请求", notify_workspace(&req.workspace_name)),
                                    notify_preview(&req.tool_name),
                                );
                            }
                        }
                    }
                    for id in known.iter().filter(|id| !pending.contains(*id)) {
                        let _ = app_pp.emit("permission-prompt-dismissed", id.clone());
                        claw_fleet_core::mobile_relay::publish_decision_resolved(
                            "permission-prompt",
                            id,
                        );
                    }
                    known.retain(|id| pending.contains(id));
                }
            });
        }

        // Plan-approval directory watcher — polls for new ExitPlanMode requests from `fleet plan-approval`.
        {
            let app_plan = app.clone();
            let sess_plan = sessions.clone();
            let running_plan = running.clone();
            std::thread::spawn(move || {
                let mut known: HashSet<String> = HashSet::new();
                // Ids we've already told the UI are parked, so the flip is
                // announced once rather than on every 500ms tick.
                let mut newly_parked: HashSet<String> = HashSet::new();
                loop {
                    std::thread::sleep(Duration::from_millis(500));
                    if !running_plan.load(Ordering::SeqCst) {
                        break;
                    }
                    let pending = match crate::plan_approval::list_pending_requests_checked() {
                        Ok(v) => v,
                        Err(e) => {
                            crate::log_debug(&format!(
                                "[plan-approval watcher] read_dir failed (skipping dismissal step): {e}"
                            ));
                            continue;
                        }
                    };
                    // Parking deletes the request file, so without this union the
                    // dismissal step below would read the card as resolved and yank it
                    // off screen — precisely what parking exists to avoid. The card is
                    // still pending; it just lives in the parked store now.
                    let parked_ids = claw_fleet_core::parked::ids_of(
                        claw_fleet_core::parked::ParkedKind::PlanApproval,
                    );
                    let mut pending = pending;
                    pending.extend(parked_ids.iter().cloned());
                    for id in &parked_ids {
                        // Announce the moment a card the UI already shows becomes
                        // parked, so it can badge itself — `known` alone can't carry
                        // that, it only tracks existence.
                        if known.contains(id) && newly_parked.insert(id.clone()) {
                            let _ = app_plan.emit("decision-parked", id.clone());
                        }
                    }
                    for id in &pending {
                        if known.insert(id.clone()) {
                            if let Some(mut req) =
                                crate::plan_approval::read_request(id).or_else(|| {
                                    claw_fleet_core::parked::request_of::<
                                        crate::plan_approval::PlanApprovalRequest,
                                    >(id)
                                })
                            {
                                claw_fleet_core::pending_decisions::decorate(&mut req, &sess_plan.lock().unwrap());
                                crate::log_debug(&format!(
                                    "[plan-approval] new request: {} plan_len={}",
                                    id,
                                    req.plan_content.len()
                                ));
                                let _ = app_plan.emit("plan-approval-request", &req);
                                publish_mobile_decision(
                                    "plan-approval",
                                    &req,
                                    format!(
                                        "{} · 计划待审批",
                                        notify_workspace(&req.workspace_name)
                                    ),
                                    notify_preview(
                                        req.ai_title.as_deref().unwrap_or("ExitPlanMode 计划审批"),
                                    ),
                                );
                            }
                        }
                    }
                    for id in known.iter().filter(|id| !pending.contains(*id)) {
                        let _ = app_plan.emit("plan-approval-dismissed", id.clone());
                        claw_fleet_core::mobile_relay::publish_decision_resolved(
                            "plan-approval",
                            id,
                        );
                    }
                    known.retain(|id| pending.contains(id));
                }
            });
        }

        // Start the daily report scheduler (backfills missing reports in background).
        // The hook fires once per date, when that day's AI summary lands — the
        // frontend turns it into the auto-popup overlay. Raise the main window
        // first, same as the tray's daily report item: an overlay painted inside a
        // hidden window is a popup nobody sees.
        let app_report = app.clone();
        crate::daily_report::start_report_scheduler(
            report_store.clone(),
            locale.clone(),
            llm_config.clone(),
            sessions.clone(),
            running.clone(),
            Some(std::sync::Arc::new(move |date: &str| {
                use tauri::Manager;
                if let Some(w) = app_report.get_webview_window("main") {
                    let _ = w.show();
                    let _ = w.set_focus();
                }
                let _ = app_report.emit("daily-report-ready", date.to_string());
            })),
        );

        step!("threads spawned, constructing result");

        let result = LocalBackend {
            app,
            sources,
            sessions,
            watch,
            waiting_alerts,
            session_outcomes,
            audit_cache,
            audit_history,
            search_index,
            index_tx,
            report_store,
            locale,
            llm_config,
            _watcher: watcher,
            running,
        };
        step!("LocalBackend::new() complete");
        result
    }
}

// ── Private helpers ───────────────────────────────────────────────────────────

/// Convert a session list into an index request (list of (path, id) pairs).
fn sessions_to_index_request(sessions: &[SessionInfo]) -> IndexRequest {
    IndexRequest {
        rows: sessions
            .iter()
            .map(|s| (s.jsonl_path.clone(), s.id.clone()))
            .collect(),
        full: true,
    }
}

/// Fold `newer` into `acc` for the indexer's coalescing: a full request
/// supersedes everything before it; a partial one adds its rows.
fn coalesce_index_requests(acc: &mut IndexRequest, newer: IndexRequest) {
    if newer.full {
        *acc = newer;
    } else {
        acc.rows.extend(newer.rows);
    }
}

/// The Tauri event the session list is pushed on, as
/// [`claw_fleet_core::session_delta::SessionsFrame`]s: a full list the first
/// time, then only the rows that changed. Replaced `sessions-updated`, which
/// re-sent all ~1,150 rows (~1.7MB) on every rescan.
const SESSIONS_FRAME_EVENT: &str = "sessions-frame";

/// One tracker for the whole process, so every emit site — the rescan threads,
/// the liveness ticker, mark re-stamps — numbers its frames in one sequence.
/// Held across the emit so frames leave in seq order.
static SESSIONS_TRACKER: Mutex<claw_fleet_core::session_delta::DeltaTracker> =
    Mutex::new(claw_fleet_core::session_delta::DeltaTracker::new());

fn session_rows(sessions: &[SessionInfo]) -> Vec<Value> {
    sessions
        .iter()
        .filter_map(|s| serde_json::to_value(s).ok())
        .collect()
}

/// Push `sessions` to the frontend as the next frame. Emits nothing when the
/// list is unchanged since the last frame. The phone mirror reads the framed
/// rows back out of the tracker ([`publish_mobile_from_tracker`]).
fn emit_sessions(app: &AppHandle, sessions: &[SessionInfo]) {
    // A just-spawned session goes out as a provisional row until a scan finds
    // its transcript (see `fresh_spawns`), so the composer can switch to it now.
    claw_fleet_core::fresh_spawns::observe(sessions);
    let overlaid = claw_fleet_core::fresh_spawns::overlay(sessions);
    let sessions = overlaid.as_deref().unwrap_or(sessions);
    let rows = session_rows(sessions);
    let mut tracker = SESSIONS_TRACKER.lock().unwrap();
    if let Some(frame) = tracker.frame(&rows) {
        let _ = app.emit(SESSIONS_FRAME_EVENT, &frame);
    }
}

/// Feed a desktop tab on the relay (see `claw_fleet_core::relay_events`) from
/// this webview's own events, so it renders from exactly what the desktop UI
/// renders from. Every emit site — rescans, the liveness ticker, the decision
/// pollers — is covered by listening rather than by touching each one.
///
/// `/sessions_snapshot` over the relay is answered from [`SESSIONS_TRACKER`]
/// too (the same thing [`LocalBackend::sessions_snapshot`] does), not from the
/// embedded request server: that server numbers its own frames, and a resync
/// from it would never line up with the deltas forwarded here.
fn install_relay_event_bridge(app: &AppHandle, sessions: Arc<Mutex<Vec<SessionInfo>>>) {
    use tauri::Listener;
    for &name in claw_fleet_core::relay_events::FORWARDED_EVENTS {
        app.listen_any(name, move |event| {
            claw_fleet_core::relay_events::publish(name, event.payload());
        });
    }
    let app = app.clone();
    claw_fleet_core::relay_events::set_sessions_snapshot_provider(move || {
        let rows = session_rows(&sessions.lock().unwrap());
        let mut tracker = SESSIONS_TRACKER.lock().unwrap();
        if let Some(frame) = tracker.frame(&rows) {
            let _ = app.emit(SESSIONS_FRAME_EVENT, &frame);
        }
        tracker.snapshot()
    });
}

/// Mirror the last framed list onto the mobile relay channel, straight from
/// [`SESSIONS_TRACKER`]'s rows and their content hashes, so only rows that
/// changed get re-slimmed for the phone. Costs nothing while no phone is
/// online; the relay side additionally throttles (≥2s between pushes, with a
/// trailing edge that calls back in here — see `LocalBackend::new`).
fn publish_mobile_from_tracker() {
    if !claw_fleet_core::mobile_relay::sessions_push_wanted() {
        return;
    }
    let tracker = SESSIONS_TRACKER.lock().unwrap();
    claw_fleet_core::mobile_relay::publish_session_rows(tracker.iter_rows());
}

/// Mirror a new pending decision onto the mobile relay channel, alongside the
/// Tauri emit. Serialization is skipped entirely while the relay is
/// disconnected.
fn publish_mobile_decision<T: serde::Serialize>(kind: &str, req: &T, title: String, body: String) {
    if !claw_fleet_core::mobile_relay::is_connected() {
        return;
    }
    if let Ok(v) = serde_json::to_value(req) {
        claw_fleet_core::mobile_relay::publish_decision_created(kind, v, &title, &body);
    }
}

use claw_fleet_core::mobile_relay::{notify_preview, notify_workspace};

/// How long the indexer gathers changes before it commits them. Small commits
/// are what made the search index write so much (see `search_index::defer`);
/// a search indexes what is still parked first, so nobody waits for this.
const INDEX_EVERY: Duration = Duration::from_secs(120);

/// Dedicated indexer thread. Parks every changed transcript as it is reported
/// and indexes them together every [`INDEX_EVERY`], off the scan threads.
fn indexer_thread(
    search_index: Arc<Mutex<SearchIndex>>,
    rx: std::sync::mpsc::Receiver<IndexRequest>,
) {
    let mut last_commit: Option<Instant> = None;
    // Block until a request arrives; a closed channel ends the thread.
    while let Ok(mut latest) = rx.recv() {
        claw_fleet_core::search_index::defer(&latest.rows);

        // Gather until the next commit is due — at once the first time, to
        // catch up with whatever was written while Fleet was not running. The
        // latest full list wins, partial rounds after it add their rows.
        let due = last_commit.map_or_else(Instant::now, |at| at + INDEX_EVERY);
        while let Ok(newer) = rx.recv_timeout(due.saturating_duration_since(Instant::now())) {
            claw_fleet_core::search_index::defer(&newer.rows);
            coalesce_index_requests(&mut latest, newer);
        }

        if let Ok(idx) = search_index.lock() {
            idx.index_deferred();

            // Only a full list can tell which indexed transcripts are gone.
            if latest.full {
                let live: HashSet<String> =
                    latest.rows.iter().map(|(path, _)| path.clone()).collect();
                if let Err(e) = idx.cleanup_stale(&live) {
                    log_debug(&format!("search index cleanup error: {e}"));
                }
            }
        }
        last_commit = Some(Instant::now());
    }
}

/// Rescan all sources and emit updated sessions (with outcome tags injected).
fn rescan_and_emit(
    sources: &[Box<dyn AgentSource>],
    app: &AppHandle,
    sessions: &Arc<Mutex<Vec<SessionInfo>>>,
    outcomes: &Arc<Mutex<HashMap<String, Vec<String>>>>,
) {
    let mut s = crate::session::scan_all_sources(sources);

    // Inject cached outcome tags into each session.
    {
        let oc = outcomes.lock().unwrap();
        for sess in &mut s {
            if let Some(tags) = oc.get(&sess.id) {
                sess.last_outcome = Some(tags.clone());
            }
        }
    }

    *sessions.lock().unwrap() = s.clone();
    emit_sessions(app, &s);
    crate::update_tray(app, &s);
    publish_mobile_from_tracker();
    // Pre-fold changed sessions so the cost-breakdown modal opens warm.
    claw_fleet_core::today_usage::warm_usage_cache(&s);
}

/// Build the session list an incremental rescan should produce: keep the
/// sessions of clean sources (aged out, unless the source polls — see below),
/// re-scan only the dirty ones, then re-apply the scan-time enrichers over the
/// merged list.
///
/// Test-only: production runs the two halves separately, because they have very
/// different costs. [`scan_dirty_sources`] is the multi-second part that must
/// run with no lock held; [`merge_incremental_sessions`] is the cheap part that
/// must run *under* the session lock, against the list as it stands then — see
/// [`commit_rescan`] for why that ordering is the whole point. This wrapper
/// keeps the tests that only care about the merged *content* (enrichers,
/// age-out) readable.
#[cfg(test)]
fn build_incremental_sessions(
    sources: &[Box<dyn AgentSource>],
    existing: &[SessionInfo],
    dirty: &HashSet<usize>,
    now_ms: u64,
) -> Vec<SessionInfo> {
    let scanned = scan_dirty_sources(sources, dirty);
    merge_incremental_sessions(sources, existing, scanned, dirty, now_ms)
}

/// Rescan just the dirty sources. The expensive half — a dsh tick spends 5–9s
/// in here on a busy box — so it deliberately touches no shared state.
/// (Production inlines this per source in [`incremental_rescan_and_emit`].)
#[cfg(test)]
fn scan_dirty_sources(
    sources: &[Box<dyn AgentSource>],
    dirty: &HashSet<usize>,
) -> Vec<SessionInfo> {
    let mut scanned = Vec::new();
    for &idx in dirty {
        if let Some(source) = sources.get(idx) {
            if source.is_available() {
                scanned.extend(source.scan_sessions());
            }
        }
    }
    scanned
}

/// Splice freshly-scanned dirty-source rows into `existing`, keeping every clean
/// source's rows. In-memory apart from the enrichers' few small state files, so
/// it is cheap enough to run while holding the session lock.
fn merge_incremental_sessions(
    sources: &[Box<dyn AgentSource>],
    existing: &[SessionInfo],
    scanned: Vec<SessionInfo>,
    dirty: &HashSet<usize>,
    now_ms: u64,
) -> Vec<SessionInfo> {
    // Collect the source names of dirty sources so we can partition existing sessions.
    // Must use `name()` (e.g. "claude-code") not `api_name()` (e.g. "claude")
    // because `SessionInfo::agent_source` stores the full source name.
    let dirty_names: HashSet<&str> = dirty
        .iter()
        .filter_map(|&i| sources.get(i).map(|s| s.name()))
        .collect();

    // Sources whose status is a roster answer rather than a file mtime, and so
    // must not be aged out here. `age_out_status` exists for filesystem sources:
    // their status is *derived* from how long ago the transcript was last
    // written, so a retained row whose file stopped moving really has gone idle.
    // A polling source has no such file — dsh's status comes off `session/list`'s
    // `running` bit while its `last_activity_ms` is dsh's `updatedAt`, which sits
    // still for minutes across one long turn. Since a filesystem-watcher tick
    // always leaves dsh clean, aging it out here turned every such tick into
    // `Active ⇒ Idle`, and the 3s dsh poll tick then rescanned it back to
    // `Active` — two writers alternating on one list, which is exactly the
    // launchpad run dot blinking green / gone / green every couple of seconds.
    // The poll interval *is* the freshness guarantee: a stale row can only
    // survive until the next tick, which also drops it outright if the server
    // has gone away (`is_available` false ⇒ the dirty source contributes
    // nothing).
    let poll_source_names: HashSet<&str> = sources
        .iter()
        .filter(|s| matches!(s.watch_strategy(), WatchStrategy::Poll(_)))
        .map(|s| s.name())
        .collect();

    // Keep sessions from clean sources, rescan only dirty ones.
    // Re-apply age_out_status to retained filesystem-source sessions so their
    // status still transitions to Idle when the underlying file hasn't been
    // touched.
    let mut s: Vec<SessionInfo> = existing
        .iter()
        .filter(|sess| !dirty_names.contains(sess.agent_source.as_str()))
        .cloned()
        .collect();
    for sess in &mut s {
        if poll_source_names.contains(sess.agent_source.as_str()) {
            continue;
        }
        let age_secs = now_ms.saturating_sub(sess.last_activity_ms) as f64 / 1000.0;
        let before = sess.status.clone();
        crate::session::age_out_status(sess, age_secs);
        // The cache-hit path follows its age-out with `apply_pid_liveness`, which
        // holds a Fleet-spawned session whose process is alive at Executing
        // through a long tool call (a `fleet__job wait` blocks for up to 9 min
        // writing nothing). Skipping it here demoted that session to Idle on every
        // dsh/codex tick and the next claude-code rescan promoted it back, so the
        // detail pane's "Running tools…" band and its stop button blinked. The
        // retain branch has no hooks.jsonl read; the status the last scan derived
        // stands in for the hook signal it was derived from. `proc_alive` is that
        // scan's liveness bit.
        let hook = match before {
            SessionStatus::Executing => Some(claw_fleet_core::hooks::HookState::ToolExecuting),
            SessionStatus::Thinking => Some(claw_fleet_core::hooks::HookState::ModelProcessing),
            _ => None,
        };
        let proc_alive = sess.proc_alive;
        crate::session::apply_pid_liveness(sess, proc_alive, hook.as_ref(), age_secs);
        // Same pairing as the claude-code scan's cache-hit path: a subagent in a
        // long tool call writes nothing, so the age-out alone demotes it to Idle
        // on every other source's tick and its rail card blinks out. A subagent
        // row's `pid` is its parent's live pid as of the last claude-code scan.
        let parent_alive = sess.pid.is_some();
        crate::session::apply_subagent_tool_liveness(sess, parent_alive, age_secs);
    }

    s.extend(scanned);

    // Roll subagents up onto their parents across the merged list — mirrors
    // `scan_all_sources` so incremental rescans keep `agent_token_speed`,
    // `agent_total_cost_usd`, `agent_last_activity_ms` and
    // `running_subagent_count` accurate for every source (including agy,
    // codex and dsh, which do not run their own per-source rollup).
    crate::session::promote_delegating_parents(&mut s);
    crate::session::aggregate_subagent_rollup(&mut s);

    // Re-stamp the out-of-jsonl state for retained AND freshly-scanned sessions.
    // Freshly-scanned ones arrive with `user_mark` / `title_override` / `handoff`
    // unset, and a handoff link can appear while a predecessor's source stays
    // clean — so this runs over the whole merged list, not just the new rows.
    crate::session::enrich_all(&mut s);
    crate::session::sort_sessions(&mut s);
    s
}

/// Publish a finished rescan: merge `scanned` into the shared list and store the
/// result, all under one lock acquisition.
///
/// The merge reads the list AS IT STANDS NOW, never a copy taken before the
/// scan. Both rescan threads write the whole Vec — one list holds every source's
/// sessions, partitioned by `agent_source` — so a thread that carried clean-
/// source rows forward from a pre-scan copy silently reverted whatever another
/// thread had committed while it was scanning. That lost update was
/// user-visible: dsh is the only `WatchStrategy::Poll` source, it ticks every 3s
/// (`dsh_source::POLL_INTERVAL`), and one tick costs 5–9s on a busy box — so
/// every ~8s the claude-code rows were rolled back by ~5s. A session created
/// inside that window disappeared from the launchpad, and its open detail pane
/// fell back to "session not found", until the next fs-watch rescan put it back.
/// That is the 5–10s blink Boss hit on 2026-09-10.
///
/// The merge is in-memory apart from the enrichers' small state files, so
/// holding the lock across it costs nothing like holding it across a scan would
/// — which is why `scanned` is passed in already scanned.
fn commit_rescan(
    sources: &[Box<dyn AgentSource>],
    sessions: &Arc<Mutex<Vec<SessionInfo>>>,
    scanned: Vec<SessionInfo>,
    dirty: &HashSet<usize>,
    outcome_tags: &HashMap<String, Vec<String>>,
) -> Vec<SessionInfo> {
    let mut guard = sessions.lock().unwrap();
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let mut merged = merge_incremental_sessions(sources, guard.as_slice(), scanned, dirty, now_ms);
    for sess in &mut merged {
        if let Some(tags) = outcome_tags.get(&sess.id) {
            sess.last_outcome = Some(tags.clone());
        }
    }
    *guard = merged.clone();
    merged
}

/// Lets the polling thread skip publishing a tick whose scan came back identical.
///
/// dsh is polled every 3s whether or not anything changed, and each tick used
/// to re-merge, re-enrich and re-serialize all ~1.5k sessions for the frontend
/// and the phone — about 10% of a core on a debug build (measured 2026-10-15)
/// for frames that were byte-identical to the previous one. A full commit is
/// still forced every [`POLL_FORCE_COMMIT_EVERY`], because the enrichers also
/// fold in state the scan does not see (marks, titles, outcome tags written by
/// the CLI), and the fs-watch thread only refreshes it when a transcript moves.
#[derive(Default)]
struct PollSkip {
    last_fingerprint: Option<u64>,
    last_commit: Option<Instant>,
}

const POLL_FORCE_COMMIT_EVERY: Duration = Duration::from_secs(30);

impl PollSkip {
    /// True when `scanned` matches the last committed scan and the forced
    /// refresh is not due yet. Otherwise records `scanned` as committed.
    #[cfg(test)]
    fn should_skip(&mut self, scanned: &[SessionInfo], now: Instant) -> bool {
        self.should_skip_parts(&[scanned], now)
    }

    /// [`should_skip`](Self::should_skip) over a scan that arrives in parts
    /// (one per source), without concatenating them.
    fn should_skip_parts(&mut self, parts: &[&[SessionInfo]], now: Instant) -> bool {
        use std::hash::{Hash, Hasher};
        let fingerprint = (|| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            for part in parts {
                serde_json::to_vec(part).ok()?.hash(&mut h);
            }
            Some(h.finish())
        })();
        let fresh = self
            .last_commit
            .is_some_and(|t| now.duration_since(t) < POLL_FORCE_COMMIT_EVERY);
        if fresh && fingerprint.is_some() && fingerprint == self.last_fingerprint {
            return true;
        }
        self.last_fingerprint = fingerprint;
        self.last_commit = Some(now);
        false
    }
}

/// When the last full (calibrating) round ran, shared by the fs-watch and
/// polling threads so the two together calibrate once per
/// [`claw_fleet_core::session_pipeline::CALIBRATE_EVERY`], not once each.
static LAST_CALIBRATION: Mutex<Option<Instant>> = Mutex::new(None);

/// Whether this round should be a full one: true the first time and then once
/// every `CALIBRATE_EVERY`, recording `now` as the calibration when it is.
fn take_calibration(now: Instant) -> bool {
    let mut last = LAST_CALIBRATION.lock().unwrap();
    let due = last.is_none_or(|t| {
        now.duration_since(t) >= claw_fleet_core::session_pipeline::CALIBRATE_EVERY
    });
    if due {
        *last = Some(now);
    }
    due
}

/// The `name()` of the Claude Code source, the one source that rescans by
/// transcript path.
const CLAUDE_SOURCE: &str = "claude-code";

/// One rescan round: rescan what changed, splice it into the shared list, and
/// hand the change to every consumer — frontend frame, tray, phone, usage
/// cache, search index.
///
/// `dirty` are sources to rescan whole; `dirty_paths` are Claude transcripts
/// the file watcher saw move. A round is normally *touched-rows*: the Claude
/// source rescans only `dirty_paths` plus its time-sensitive rows
/// (`session_pipeline::claude_round_paths`), and everything downstream
/// handles only the rows that changed, so a round costs what changed rather
/// than what exists. Every `CALIBRATE_EVERY` (shared by both callers), or
/// when a caller marks the Claude source dirty as a whole, the round is
/// *full* instead: every source in `dirty` plus the whole Claude source is
/// rescanned and every row re-merged, re-enriched and re-framed — that is what
/// picks up what a touched-rows round cannot see: time passing for rows
/// nobody mentioned and state the CLI wrote outside any transcript (marks,
/// titles, outcomes).
///
/// With `skip`, a touched-rows round whose `dirty` sources scanned identical
/// to the last committed scan is dropped before the merge. Returns whether
/// the round was committed.
#[allow(clippy::too_many_arguments)]
fn incremental_rescan_and_emit(
    sources: &[Box<dyn AgentSource>],
    app: &AppHandle,
    sessions: &Arc<Mutex<Vec<SessionInfo>>>,
    outcomes: &Arc<Mutex<HashMap<String, Vec<String>>>>,
    dirty: &HashSet<usize>,
    dirty_paths: &HashSet<std::path::PathBuf>,
    skip: Option<&mut PollSkip>,
    index_tx: &std::sync::mpsc::Sender<IndexRequest>,
) -> bool {
    use claw_fleet_core::session_pipeline::{self as pipeline, RoundChange, RoundInput};

    // Scan WITHOUT holding `sessions`. The scan takes tens of seconds on a
    // busy box (`[POLL] scan slow: took 55s` is a routine log line here), and
    // holding the mutex across it blocks every other consumer for the whole
    // duration — including the 30s liveness ticker, whose first act is
    // `sessions.lock()` inside `refresh_dead_codex_liveness_and_emit`. On
    // 2026-09-09 that is what left session a878d652 stamped `proc_alive = true`
    // for ~108s after its turn had ended: the composer kept saying "session running",
    // so a typed follow-up went into the pending-message queue instead of being
    // sent, and the queue could only drain once the ticker finally got the lock.
    let started = Instant::now();
    let claude_idx = sources.iter().position(|s| s.name() == CLAUDE_SOURCE);
    let full = claude_idx.is_some_and(|i| dirty.contains(&i)) | take_calibration(started);
    let mut whole: HashSet<usize> = dirty.clone();
    if full {
        whole.extend(claude_idx);
    } else if let Some(i) = claude_idx {
        whole.remove(&i);
    }

    // Whole-source scans, one entry per source so an unavailable source
    // still replaces (drops) its rows.
    let mut scanned: Vec<(usize, Vec<SessionInfo>)> = Vec::new();
    for &idx in &whole {
        if let Some(source) = sources.get(idx) {
            let rows = if source.is_available() {
                source.scan_sessions()
            } else {
                Vec::new()
            };
            scanned.push((idx, rows));
        }
    }
    if let Some(s) = skip {
        // Fingerprint only what the caller asked about: the Claude rows a full
        // round adds would otherwise make every calibration look like news.
        let parts: Vec<&[SessionInfo]> = scanned
            .iter()
            .filter(|(i, _)| dirty.contains(i) && Some(*i) != claude_idx)
            .map(|(_, rows)| rows.as_slice())
            .collect();
        if s.should_skip_parts(&parts, Instant::now()) && !full {
            return false;
        }
    }

    // Claude transcripts by path, for a touched-rows round.
    let path_scan = match (full, claude_idx) {
        (false, Some(i)) => {
            let paths = {
                let list = sessions.lock().unwrap();
                pipeline::claude_round_paths(&list, dirty_paths)
            };
            if paths.is_empty() {
                None
            } else {
                sources[i].scan_paths(&paths)
            }
        }
        _ => None,
    };
    let scan_took = started.elapsed();

    // Read the outcome tags before taking `sessions`, so the two mutexes are
    // never held nested and the lock order can't matter.
    let outcome_tags = { outcomes.lock().unwrap().clone() };
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;

    let lock_started = Instant::now();
    let list_len;
    if full {
        let scanned: Vec<SessionInfo> = scanned.into_iter().flat_map(|(_, rows)| rows).collect();
        let snapshot = commit_rescan(sources, sessions, scanned, &whole, &outcome_tags);
        let lock_took = lock_started.elapsed();
        list_len = snapshot.len();
        {
            let mut tracker = SESSIONS_TRACKER.lock().unwrap();
            if let Some(frame) = pipeline::frame_round(&mut tracker, &snapshot, &RoundChange::full()) {
                let _ = app.emit(SESSIONS_FRAME_EVENT, &frame);
            }
        }
        crate::update_tray(app, &snapshot);
        publish_mobile_from_tracker();
        // Pre-fold changed sessions so the cost-breakdown modal opens warm.
        claw_fleet_core::today_usage::warm_usage_cache(&snapshot);
        let _ = index_tx.send(sessions_to_index_request(&snapshot));
        log_slow_round(started, lock_took, scan_took, dirty.len(), list_len, true);
        return true;
    }

    let poll_sources: HashSet<String> = sources
        .iter()
        .filter(|s| matches!(s.watch_strategy(), WatchStrategy::Poll(_)))
        .map(|s| s.name().to_string())
        .collect();
    let input = RoundInput {
        paths: path_scan,
        sources: scanned
            .into_iter()
            .filter_map(|(i, rows)| sources.get(i).map(|s| (s.name().to_string(), rows)))
            .collect(),
        poll_sources,
    };

    // Splice and frame under the session lock: only the touched rows are
    // serialized, and framing here keeps the frame in step with the list.
    // Lock order: `sessions`, then the tracker (nothing takes them reversed).
    let (frame, active, touched, tracker) = {
        let mut list = sessions.lock().unwrap();
        let change = pipeline::commit_round(&mut list, input, &outcome_tags, now_ms);
        list_len = list.len();
        if change.is_empty() {
            return true;
        }
        let mut tracker = SESSIONS_TRACKER.lock().unwrap();
        let frame = pipeline::frame_round(&mut tracker, &list, &change);
        let active: Vec<SessionInfo> = list
            .iter()
            .filter(|s| crate::gui::is_session_active(s))
            .cloned()
            .collect();
        let touched: Vec<SessionInfo> = change.touched_rows(&list).cloned().collect();
        (frame, active, touched, tracker)
    };
    let lock_took = lock_started.elapsed();
    // Still under the tracker lock, so frames leave in seq order.
    if let Some(frame) = frame {
        let _ = app.emit(SESSIONS_FRAME_EVENT, &frame);
    }
    drop(tracker);

    crate::update_tray(app, &active);
    publish_mobile_from_tracker();
    if !touched.is_empty() {
        let _ = index_tx.send(IndexRequest {
            rows: touched
                .iter()
                .map(|s| (s.jsonl_path.clone(), s.id.clone()))
                .collect(),
            full: false,
        });
        claw_fleet_core::today_usage::warm_usage_rows(touched);
    }
    log_slow_round(started, lock_took, scan_took, dirty.len(), list_len, false);
    true
}

/// This path runs on BOTH the fs-watch thread and the polling thread, and
/// until the `[RESCAN]` line only the polling one was timed (`[POLL] scan
/// slow`, >30s). A watch-path rescan that takes half a minute left no trace at
/// all, which is exactly why the 2026-09-09 `proc_alive` stall could not be
/// attributed to it either way. The threshold is deliberately low (5s): the
/// point is to see the distribution of rescan cost, not only the tail.
fn log_slow_round(
    started: Instant,
    lock_took: Duration,
    scan_took: Duration,
    dirty: usize,
    sessions: usize,
    full: bool,
) {
    let total = started.elapsed();
    if total >= Duration::from_secs(5) {
        log_debug(&format!(
            "[RESCAN] {:.1}s total (merge {:.1}s, scan {:.1}s, dirty={}, sessions={}, full={})",
            total.as_secs_f64(),
            lock_took.as_secs_f64(),
            scan_took.as_secs_f64(),
            dirty,
            sessions,
            full,
        ));
    }
}

/// Returns true when `path` resides inside a known memory directory.
fn path_is_in_memory_dir(path: &std::path::Path) -> bool {
    path.components().any(|c| {
        let component = c.as_os_str();
        component == "memory" || component == "memories"
    })
}

fn path_is_codex_memory_db(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .map(|name| name.starts_with("memories_1.sqlite"))
        .unwrap_or(false)
}

/// Read the JSONL tail of `path` from byte offset `cur`, returning the complete
/// lines parsed and the offset to save for the next read. `None` when there is
/// nothing new (or the file can't be read).
///
/// Only advances past newline-terminated lines: a record still being flushed
/// (no trailing `\n`) stays unconsumed so the next read re-reads it. Advancing
/// to EOF instead would skip its bytes, and when the rest lands the read starts
/// mid-record — the block (often the first thinking/tool_use of a resumed
/// turn's write burst) is then malformed forever and lost.
/// The source that owns a resolved real filesystem `path`, matched by watch
/// directory. The fs watcher works in real-path space (the URI has already been
/// resolved), so `find_source_for_path` — which routes by `codex://`-style URI
/// prefix — would misroute a real Codex rollout path to the bare-path (Claude)
/// source. Matching on `watch_paths()` keeps `emit_tail_lines` routing Codex
/// rollouts to the Codex source (whose `tail_incremental` re-normalizes) and
/// Claude jsonl to the Claude source (raw byte-offset tail).
fn source_for_real_path<'a>(
    sources: &'a [Box<dyn AgentSource>],
    path: &std::path::Path,
) -> Option<&'a dyn AgentSource> {
    sources
        .iter()
        .find(|s| s.watch_paths().iter().any(|d| path.starts_with(d)))
        .map(|s| s.as_ref())
}

fn emit_tail_lines(
    sources: &[Box<dyn AgentSource>],
    path: &std::path::Path,
    app: &AppHandle,
    watch: &crate::WatchState,
) {
    let Some(source) = source_for_real_path(sources, path) else {
        return;
    };
    let path_str = path.to_string_lossy();
    let mut guard = watch.offset.lock().unwrap();
    // Source-aware incremental follow: Claude uses the default byte-offset raw
    // tail (each line is a self-contained message); Codex re-normalizes its
    // folded rollout so the emitted `session-tail` rows are renderable messages
    // (the desktop store dedups them by their stable `uuid`).
    let Ok((mut lines, new_offset)) = source.tail_incremental(&path_str, *guard) else {
        return;
    };
    *guard = new_offset;
    // Collapse oversized tool output (e.g. a Claude `Read` of an image → huge
    // base64) to a marked preview before it reaches the webview, matching the
    // remote `/tail` and `/messages?tail=N` surfaces; the full payload is
    // recovered via `get_tool_result_full` only when the row is expanded.
    claw_fleet_core::message_trim::trim_messages_for_transport(&mut lines);
    if !lines.is_empty() {
        let _ = app.emit("session-tail", &lines);
    }
}

/// Incremental `session-tail` push for non-filesystem (`WatchStrategy::Poll`)
/// sources such as `agy://` and `dsh://`. No-op when `path` belongs to a
/// filesystem-watched source (handled by `emit_tail_lines`).
fn emit_poll_tail_lines(
    sources: &[Box<dyn AgentSource>],
    path: &str,
    app: &AppHandle,
    watch: &crate::WatchState,
) {
    let Some(source) = find_source_for_path(sources, path) else {
        return;
    };
    if !matches!(source.watch_strategy(), WatchStrategy::Poll(_)) {
        return;
    }
    let mut guard = watch.offset.lock().unwrap();
    let Ok((mut lines, new_offset)) = source.tail_incremental(path, *guard) else {
        return;
    };
    *guard = new_offset;
    claw_fleet_core::message_trim::trim_messages_for_transport(&mut lines);
    if !lines.is_empty() {
        let _ = app.emit("session-tail", &lines);
    }
}

/// Compute what a filesystem watch should track for `path`, returning the
/// on-disk path string to store in [`WatchState`] plus the current file size
/// (the tail offset to start from).
///
/// Returns `Ok(None)` for non-filesystem (polling) sources — the caller stores
/// the raw path with offset 0. Returns `Ok(Some((real_path, size)))` for
/// filesystem sources.
fn watch_start_target(
    sources: &[Box<dyn AgentSource>],
    path: &str,
) -> Result<Option<(String, u64)>, String> {
    let source = find_source_for_path(sources, path);
    let is_file_based = source
        .map(|s| matches!(s.watch_strategy(), WatchStrategy::Filesystem))
        .unwrap_or(false);

    if !is_file_based {
        return Ok(None);
    }

    // `path` may be a source-specific URI (e.g. Codex's `codex://…`); resolve
    // it to the real rollout file before `stat`ing it. Without this, filesystem
    // sources whose sessions are addressed by URI would error here — and the
    // stored watch path must also be the real path so `emit_tail_lines`'
    // fs-event match (real absolute path vs stored path) succeeds.
    let real_path = source
        .and_then(|s| s.resolve_file_path(path))
        .unwrap_or_else(|| std::path::PathBuf::from(path));

    let size = std::fs::metadata(&real_path)
        .map(|m| m.len())
        .map_err(|e| e.to_string())?;
    Ok(Some((real_path.to_string_lossy().into_owned(), size)))
}

use crate::agent_source::find_source_for_path;

/// Headlessly resume a rate-limited session by spawning
/// `claude --resume <session_id> -p "continue"` detached in the given workspace.
///
/// Returns as soon as the child is spawned; the process's stdout/stderr are
/// discarded (the session's own JSONL will capture the new turn for the
/// scanner to pick up).
pub fn resume_session_impl(
    session_id: &str,
    workspace_path: &str,
    prompt: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
    agent_source: &str,
    rewind_from_refusal: Option<&str>,
) -> Result<(), String> {
    // Route by source so a Codex session resumes via `codex exec resume` rather
    // than `claude --resume`. Blank/"claude-code" → claude (normalised inside).
    // Manual resume is untracked → no-op on_exit box.
    claw_fleet_core::agent_source::resume_session(
        agent_source,
        &claw_fleet_core::agent_source::ResumeSpec {
            session_id: session_id.to_string(),
            workspace_path: workspace_path.to_string(),
            prompt: prompt.unwrap_or("continue").to_string(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            permission_mode: permission_mode.map(str::to_string),
            images: Vec::new(),
            rewind_from_refusal: rewind_from_refusal.map(str::to_string),
        },
        claw_fleet_core::session_driver::Driver::manual("desktop_resume"),
        Box::new(|_| {}),
    )
}

/// Reconcile stale `proc_alive` on Codex **and** Claude sessions against the live
/// process table and re-emit the snapshot when anything changed. The fs-watcher
/// only rescans a session when its transcript is written, so a turn that dies
/// without a final write — a Codex turn cut off mid-flight (no `task_complete`),
/// or a headless `claude -p` that exits on hitting the usage limit — leaves
/// `proc_alive` frozen `true`, jamming the drain gate, auto-resume, and the
/// "session running" UI. This runs off the periodic ticker — which fires
/// regardless of file writes — to unstick all three. The Claude arm is what
/// fixes the Windows-only "session stuck enqueuing after hitting the limit"
/// report: on macOS noisy FSEvents wake the watcher often enough to heal
/// `proc_alive` promptly, but a quiet Windows machine delivers no events, so
/// without this the freeze persisted for tens of minutes. See
/// [`claw_fleet_core::codex_source::refresh_dead_codex_liveness`] and
/// [`claw_fleet_core::claude_source::refresh_dead_claude_liveness`].
fn refresh_dead_codex_liveness_and_emit(sessions: &Arc<Mutex<Vec<SessionInfo>>>, app: &AppHandle) {
    // Lock wait is the load-bearing number here: this reconcile is what clears a
    // stale `proc_alive`, and it can only run once whoever is scanning lets go of
    // `sessions`. A long wait logged here is the proof that a rescan starved the
    // liveness ticker (2026-09-09, session a878d652, ~108s).
    let lock_started = Instant::now();
    let updated: Option<Vec<SessionInfo>> = {
        let mut s = sessions.lock().unwrap();
        let lock_wait = lock_started.elapsed();
        if lock_wait >= Duration::from_secs(2) {
            log_debug(&format!(
                "[LIVENESS] waited {:.1}s for the sessions lock",
                lock_wait.as_secs_f64()
            ));
        }
        // Run both reconcilers (not short-circuit `||`) so a Codex change never
        // masks a Claude one in the same pass.
        let codex_changed = claw_fleet_core::codex_source::refresh_dead_codex_liveness(&mut s);
        let claude_changed = claw_fleet_core::claude_source::refresh_dead_claude_liveness(&mut s);
        if codex_changed || claude_changed {
            Some(s.clone())
        } else {
            None
        }
    };
    if let Some(s) = updated {
        emit_sessions(app, &s);
        crate::update_tray(app, &s);
        publish_mobile_from_tracker();
    }
}

// ── Public API — what the Tauri commands call ─────────────────────────────────

impl LocalBackend {
    pub fn list_sessions(&self) -> Vec<SessionInfo> {
        self.sessions.lock().unwrap().clone()
    }

    /// The current list as a full frame, for a frontend that is out of step
    /// with `sessions-frame` (just mounted, or saw a delta it can't apply).
    /// A list that changed since the last emit is emitted first, so every
    /// other listener's next delta still follows on.
    pub fn sessions_snapshot(&self) -> claw_fleet_core::session_delta::SessionsFrame {
        let rows = session_rows(&self.sessions.lock().unwrap());
        let mut tracker = SESSIONS_TRACKER.lock().unwrap();
        if let Some(frame) = tracker.frame(&rows) {
            let _ = self.app.emit(SESSIONS_FRAME_EVENT, &frame);
        }
        tracker.snapshot()
    }

    pub fn get_messages(&self, path: &str) -> Result<Vec<Value>, String> {
        match find_source_for_path(&self.sources, path) {
            Some(source) => source.get_messages(path),
            None => Err(format!("No agent source can handle path: {path}")),
        }
    }

    /// Full, untrimmed tool output for one `tool_use_id` in `path`. The tail
    /// payload from `get_messages_tail` truncates oversized tool output for
    /// transport (see [`crate::message_trim`]); the frontend calls this when the
    /// reader expands a card flagged `_fleetTruncated`.
    pub fn get_tool_result_full(&self, path: &str, tool_use_id: &str) -> Result<Value, String> {
        crate::message_trim::extract_full_tool_result_at(path, tool_use_id)
    }

    /// Registered agent loops (`fleet loop`) — recurring future tasks.
    pub fn list_loops(&self) -> Vec<crate::agent_loop::LoopRecord> {
        crate::agent_loop::list()
    }

    /// Registered one-shot schedules (`fleet schedule`), pending + fired history.
    pub fn list_schedules(&self) -> Vec<crate::schedule::ScheduleRecord> {
        crate::schedule::list()
    }

    /// Cancel a loop by id.
    pub fn cancel_loop(&self, id: String) -> Result<(), String> {
        if crate::agent_loop::stop(&id) {
            Ok(())
        } else {
            Err(format!("no loop with id {id}"))
        }
    }

    /// Cancel (or forget-history-of) a schedule by id.
    pub fn cancel_schedule(&self, id: String) -> Result<(), String> {
        if crate::schedule::cancel(&id) {
            Ok(())
        } else {
            Err(format!("no schedule with id {id}"))
        }
    }

    /// Edit a still-`Pending` schedule (prompt / fire time / model / effort /
    /// agent source) and re-arm its timer so the new time+generation takes
    /// effect. It must both persist *and* re-arm, because the detached timer
    /// lives in this process.
    pub fn update_schedule(
        &self,
        update: crate::schedule::ScheduleUpdate,
    ) -> Result<crate::schedule::ScheduleRecord, String> {
        let rec = crate::schedule::update(&update)?;
        let _ = crate::schedule::arm_timer(&rec);
        Ok(rec)
    }

    /// Edit a loop (interval / prompt / title / model / effort / agent source)
    /// and re-arm its timer, for the same reason as [`Self::update_schedule`].
    pub fn update_loop(
        &self,
        update: crate::agent_loop::LoopUpdate,
    ) -> Result<crate::agent_loop::LoopRecord, String> {
        let rec = crate::agent_loop::apply_update(&update)?;
        let _ = crate::agent_loop::arm_timer(&rec);
        Ok(rec)
    }

    /// Create a routine — a one-shot schedule or a recurring loop — and arm
    /// its timer. See [`claw_fleet_core::routines`].
    pub fn create_routine(
        &self,
        spec: &claw_fleet_core::routines::RoutineSpec,
    ) -> Result<claw_fleet_core::routines::CreatedRoutine, String> {
        claw_fleet_core::routines::create(spec)
    }

    /// The project registry (`~/.fleet/projects.json`), after registering
    /// every directory the current session list saw an agent in.
    pub fn list_projects(&self) -> Vec<claw_fleet_core::project_registry::Project> {
        let workspaces: Vec<String> = self
            .sessions
            .lock()
            .unwrap()
            .iter()
            .map(|s| s.workspace_path.clone())
            .collect();
        if let Err(e) =
            claw_fleet_core::project_registry::discover(workspaces.iter().map(String::as_str))
        {
            claw_fleet_core::log_debug(&format!("[projects] discover failed: {e}"));
        }
        claw_fleet_core::project_registry::list()
    }

    /// Archive or un-archive a project; returns the updated registry.
    pub fn set_project_archived(
        &self,
        path: &str,
        archived: bool,
    ) -> Result<Vec<claw_fleet_core::project_registry::Project>, String> {
        claw_fleet_core::project_registry::set_archived(path, archived)
    }

    /// fleet__ask depth-2 test: write a fake `FleetAskRequest` so the
    /// MCP-side watcher emits `fleet-ask-request` and the frontend renders
    /// a composite (html + form + options) test card. Cleanup auto-runs.
    pub fn test_fleet_ask_end_to_end(
        &self,
    ) -> Result<crate::interaction_mode_test::TestRunResult, String> {
        crate::interaction_mode_test::run_fleet_ask_end_to_end_test(std::time::Duration::from_secs(
            10,
        ))
    }

    /// fleet__ask depth-3 test: spawn `claude -p "<prompt>"` with
    /// `--allowed-tools "mcp__fleet__fleet__ask"` so the Agent actually invokes
    /// the MCP tool. Mirrors `test_decision_via_claude_cli`.
    pub fn test_fleet_ask_via_claude_cli(
        &self,
    ) -> Result<crate::interaction_mode_test::TestRunResult, String> {
        crate::interaction_mode_test::run_fleet_ask_claude_cli_test(std::time::Duration::from_secs(
            60,
        ))
    }

    pub fn get_messages_tail(&self, path: &str, n: usize) -> Result<Vec<Value>, String> {
        match find_source_for_path(&self.sources, path) {
            Some(source) => {
                let mut msgs = source.get_messages_tail(path, n)?;
                // Truncate oversized tool output before it crosses the Tauri IPC
                // boundary — it renders inside collapsed cards and is fetched in
                // full on expand via `get_tool_result_full`.
                claw_fleet_core::message_trim::trim_messages_for_transport(&mut msgs);
                Ok(msgs)
            }
            None => Err(format!("No agent source can handle path: {path}")),
        }
    }

    /// Follow a live session without re-reading what has already been read.
    ///
    /// `offset: None` asks only where the transcript currently ends — it
    /// returns no messages, just the cursor a follower starts from. `Some(n)`
    /// returns everything appended since byte `n`, plus the new cursor.
    ///
    /// This exists because the standalone detail pane cannot use the pushed
    /// `session-tail`: that watcher is single-slot, and the tasks page keeps
    /// several panes open at once. Re-requesting a whole window every 1.5s
    /// instead is what let one 4513-record session spend 1–3s per poll against
    /// a 1.5s interval (see `liveTailWindow.ts`). A cursor makes the
    /// steady-state read proportional to what the agent wrote, not to how much
    /// it has ever written.
    pub fn get_messages_since(
        &self,
        path: &str,
        offset: Option<u64>,
    ) -> Result<(Vec<Value>, u64), String> {
        let source = find_source_for_path(&self.sources, path)
            .ok_or_else(|| format!("No agent source can handle path: {path}"))?;
        let Some(offset) = offset else {
            // Cursor-only: where does the transcript end right now? Sources
            // like `agy` return their change fingerprint; filesystem sources
            // return the current byte size; sources without a cursor return 0.
            let cursor = source.tail_cursor(path).unwrap_or(0);
            return Ok((Vec::new(), cursor));
        };
        let (mut lines, new_offset) = source.tail_incremental(path, offset)?;
        // Same trim as `get_messages_tail` and the watcher's `emit_tail_lines`:
        // oversized tool output is recovered on expand via
        // `get_tool_result_full`, never shipped whole through the IPC boundary.
        claw_fleet_core::message_trim::trim_messages_for_transport(&mut lines);
        Ok((lines, new_offset))
    }

    pub fn interrupt_agent_session(&self, path: String) -> Result<(), String> {
        // No rescan kick here, unlike the pid paths: the source that owns the
        // session pushes its own status (dsh's `turn/end` arrives on the mux
        // within the same second), so a forced re-poll would only race it.
        claw_fleet_core::agent_source::interrupt_session_at(&path)
    }

    pub fn interrupt_pid(&self, pid: u32) -> Result<(), String> {
        claw_fleet_core::session::interrupt_pid_impl(pid)?;
        // The CLI needs a moment to write its interrupt marker and exit, so the
        // rescan lags further behind than the kill path's.
        let app = self.app.clone();
        let sessions = self.sessions.clone();
        let sources = self.sources.clone();
        let outcomes = self.session_outcomes.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            rescan_and_emit(&sources, &app, &sessions, &outcomes);
        });
        Ok(())
    }

    pub fn kill_pid(&self, pid: u32) -> Result<(), String> {
        claw_fleet_core::session::kill_pid_impl(pid)?;
        // Trigger a rescan after a delay.
        let app = self.app.clone();
        let sessions = self.sessions.clone();
        let sources = self.sources.clone();
        let outcomes = self.session_outcomes.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            rescan_and_emit(&sources, &app, &sessions, &outcomes);
        });
        Ok(())
    }

    pub fn resume_session(
        &self,
        session_id: String,
        workspace_path: String,
        prompt: Option<String>,
        model: Option<String>,
        effort: Option<String>,
        permission_mode: Option<String>,
        agent_source: String,
        rewind_from_refusal: Option<String>,
    ) -> Result<(), String> {
        // Resuming a task the human marked "done" means it's active again — drop
        // the done mark so it re-surfaces as needs-review, then re-emit so the
        // task page updates instantly rather than waiting for the rescan below.
        claw_fleet_core::session_mark::clear_done_on_resume(&session_id, &workspace_path);
        claw_fleet_core::task_outcome::clear_on_resume(&session_id);
        // A resume is the user's answer to a dead remote transport: forget the
        // old verdict so the card stops being pinned to `remoteDisconnected`.
        // If the link is still down the new run's stderr monitor files a fresh
        // record within a second.
        claw_fleet_core::remote_disconnect::clear(&session_id);
        claw_fleet_core::mirror_guard::clear(&session_id);
        self.restamp_marks_and_emit();
        let prompt = prompt.map(|t| claw_fleet_core::session_refs::prepare(&session_id, &t));
        resume_session_impl(
            &session_id,
            &workspace_path,
            prompt.as_deref(),
            model.as_deref(),
            effort.as_deref(),
            permission_mode.as_deref(),
            &agent_source,
            rewind_from_refusal.as_deref(),
        )?;
        // Trigger a rescan after a delay so the UI picks up the new turn
        // (which will also clear the RateLimited badge via detect_rate_limit).
        let app = self.app.clone();
        let sessions = self.sessions.clone();
        let sources = self.sources.clone();
        let outcomes = self.session_outcomes.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            rescan_and_emit(&sources, &app, &sessions, &outcomes);
        });
        Ok(())
    }

    pub fn enqueue_message(
        &self,
        session_id: String,
        workspace_path: String,
        text: String,
    ) -> Result<claw_fleet_core::pending_message::Delivery, String> {
        // The composer behind this is a person typing, so the injected copy is
        // signed as such — the CLI would otherwise tell the receiver it came
        // from another agent.
        let text = claw_fleet_core::session_refs::prepare(&session_id, &text);
        let delivery = claw_fleet_core::pending_message::enqueue(
            &session_id,
            &workspace_path,
            &text,
            claw_fleet_core::pending_message::Sender::User,
        )?;
        // Re-enrich + emit so the queued chip shows immediately, without waiting
        // for the next scan tick.
        self.restamp_marks_and_emit();
        Ok(delivery)
    }

    pub fn cancel_pending_message(&self, session_id: String, index: usize) -> Result<(), String> {
        claw_fleet_core::pending_message::remove_at(&session_id, index)?;
        // Re-enrich + emit so the cancelled chip disappears immediately, matching
        // the enqueue path's instant feedback.
        self.restamp_marks_and_emit();
        Ok(())
    }

    pub fn chat_workspace(&self) -> Result<String, String> {
        claw_fleet_core::chat_workspace::chat_workspace_for_ui()
    }

    pub fn browse_dir(
        &self,
        path: Option<String>,
    ) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
        claw_fleet_core::workspace_browse::browse_dir(path.as_deref(), &self.known_workspaces())
    }

    pub fn remote_browse_dir(
        &self,
        ssh_target: String,
        path: Option<String>,
    ) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
        claw_fleet_core::remote_host::browse_remote_dir(&ssh_target, path.as_deref())
    }

    pub fn remote_host_health(
        &self,
        ssh_target: String,
    ) -> claw_fleet_core::remote_host::HostHealth {
        claw_fleet_core::remote_host::host_health(&ssh_target)
    }

    pub fn remote_create_dir(
        &self,
        ssh_target: String,
        path: Option<String>,
        name: String,
    ) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
        claw_fleet_core::remote_host::create_remote_dir(&ssh_target, path.as_deref(), &name)
    }

    pub fn list_ssh_hosts(&self) -> Vec<claw_fleet_core::remote_host::SshHost> {
        claw_fleet_core::remote_host::load_hosts()
    }

    pub fn upsert_ssh_host(
        &self,
        host: claw_fleet_core::remote_host::SshHost,
    ) -> Result<Vec<claw_fleet_core::remote_host::SshHost>, String> {
        claw_fleet_core::remote_host::upsert_host(host)
    }

    pub fn remove_ssh_host(
        &self,
        id: String,
    ) -> Result<Vec<claw_fleet_core::remote_host::SshHost>, String> {
        claw_fleet_core::remote_host::remove_host(&id)
    }

    pub fn create_dir(
        &self,
        path: Option<String>,
        name: String,
    ) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
        claw_fleet_core::workspace_browse::create_dir(
            path.as_deref(),
            &name,
            &self.known_workspaces(),
        )
    }

    pub fn list_remote_workspaces(
        &self,
    ) -> claw_fleet_core::remote_workspace::RemoteWorkspacesConfig {
        claw_fleet_core::remote_workspace::load()
    }

    pub fn upsert_remote_workspace(
        &self,
        entry: claw_fleet_core::remote_workspace::RemoteWorkspace,
    ) -> Result<claw_fleet_core::remote_workspace::RemoteWorkspacesConfig, String> {
        claw_fleet_core::remote_workspace::upsert(entry)
    }

    pub fn remove_remote_workspace(
        &self,
        path: String,
    ) -> Result<claw_fleet_core::remote_workspace::RemoteWorkspacesConfig, String> {
        claw_fleet_core::remote_workspace::remove(&path)
    }

    pub fn spawn_new_session(
        &self,
        workspace_path: String,
        prompt: String,
        model: Option<String>,
        effort: Option<String>,
        permission_mode: Option<String>,
        tool: Option<String>,
        incognito: bool,
    ) -> Result<claw_fleet_core::session_launch::SpawnSessionResponse, String> {
        let tool = tool.unwrap_or_default();
        // The "new session" button preassigns no id and uses the default entrypoint;
        // the dispatcher routes to claude or codex by `tool`.
        let spec = claw_fleet_core::agent_source::SpawnSpec {
            workspace_path,
            prompt,
            model,
            effort,
            permission_mode,
            session_id: None,
            entrypoint: String::new(),
            images: Vec::new(),
            spawned_by: None,
        };
        let resp =
            claw_fleet_core::session_refs::spawn_session_maybe_incognito(&tool, &spec, incognito)?;
        // Trigger a rescan after a delay so the freshly created JSONL shows up
        // in the session list without waiting for the next scheduled scan.
        let app = self.app.clone();
        let sessions = self.sessions.clone();
        let sources = self.sources.clone();
        let outcomes = self.session_outcomes.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1500));
            rescan_and_emit(&sources, &app, &sessions, &outcomes);
        });
        Ok(resp)
    }

    pub fn get_auto_resume_config(&self) -> claw_fleet_core::auto_resume::AutoResumeConfig {
        claw_fleet_core::auto_resume::AutoResumeConfig::load()
    }

    pub fn set_auto_resume_config(
        &self,
        config: claw_fleet_core::auto_resume::AutoResumeConfig,
    ) -> Result<(), String> {
        config.save()
    }

    pub fn get_plan_revive_config(&self) -> claw_fleet_core::plan_revive::PlanReviveConfig {
        claw_fleet_core::plan_revive::PlanReviveConfig::load()
    }

    pub fn set_plan_revive_config(
        &self,
        config: claw_fleet_core::plan_revive::PlanReviveConfig,
    ) -> Result<(), String> {
        config.save()
    }

    pub fn get_resume_triggers_config(&self) -> claw_fleet_core::resume_triggers::ResumeTriggersConfig {
        claw_fleet_core::resume_triggers::ResumeTriggersConfig::load()
    }

    pub fn set_resume_triggers_config(
        &self,
        config: claw_fleet_core::resume_triggers::ResumeTriggersConfig,
    ) -> Result<(), String> {
        config.save()
    }

    pub fn set_session_mark(
        &self,
        session_id: String,
        workspace_path: String,
        mark: Option<claw_fleet_core::session_mark::SessionMark>,
    ) -> Result<(), String> {
        claw_fleet_core::session_mark::set_mark(&session_id, &workspace_path, mark)?;
        self.restamp_marks_and_emit();
        Ok(())
    }

    pub fn accept_tasks(&self, session_ids: &[String]) -> usize {
        let n = claw_fleet_core::task_model::accept_tasks(session_ids);
        self.restamp_marks_and_emit();
        n
    }

    /// The profile (type + goal) of the task `session_id` belongs to.
    pub fn get_task_profile(&self, session_id: &str) -> claw_fleet_core::task_profile::TaskProfile {
        claw_fleet_core::task_profile::view_for_session(session_id)
    }

    /// The boss rewriting a task's type / goal; re-emits the session list so
    /// the task rows pick it up at once.
    pub fn set_task_profile(
        &self,
        req: &claw_fleet_core::task_profile::SetTaskProfileRequest,
    ) -> Result<claw_fleet_core::task_profile::TaskProfile, String> {
        let p = claw_fleet_core::task_profile::set_by_boss(req)?;
        {
            let mut list = self.sessions.lock().unwrap();
            claw_fleet_core::task_model::restamp_profiles(&mut list);
        }
        self.restamp_marks_and_emit();
        Ok(p)
    }

    pub fn reopen_tasks(&self, session_ids: &[String]) -> usize {
        let n = claw_fleet_core::task_model::reopen_tasks(session_ids);
        self.restamp_marks_and_emit();
        n
    }

    /// A task coordinator's sub-tasks, each probed and classified for the
    /// task page's "recover interrupted sub-tasks" action.
    pub fn list_subtask_recovery(
        &self,
        session_id: &str,
    ) -> Vec<claw_fleet_core::subtask_recovery::SubtaskStatus> {
        claw_fleet_core::subtask_recovery::descendants_of(session_id)
    }

    /// Resume the chosen sub-tasks; each id is re-probed and refused unless it
    /// is still recoverable.
    pub fn resume_subtasks(
        &self,
        session_ids: &[String],
        prompt: Option<&str>,
    ) -> Vec<claw_fleet_core::subtask_recovery::ResumeOutcome> {
        claw_fleet_core::subtask_recovery::resume_children(session_ids, prompt)
    }

    pub fn set_session_title(
        &self,
        session_id: String,
        workspace_path: String,
        title: Option<String>,
    ) -> Result<(), String> {
        claw_fleet_core::session_title::set_title(&session_id, &workspace_path, title)?;
        self.restamp_marks_and_emit();
        Ok(())
    }

    // ── Resource queue (machine-global; see claw_fleet_core::resource_queue) ──

    pub fn resource_snapshot(&self) -> Result<rq::ResourceSnapshot, String> {
        rq::snapshot()
    }

    pub fn resource_move(&self, id: String, target: rq::MoveTarget) -> Result<rq::ResourceSnapshot, String> {
        rq::move_request(&id, &target)
    }

    pub fn resource_cancel(&self, id: String) -> Result<rq::ResourceSnapshot, String> {
        rq::cancel_request(&id)
    }

    pub fn resource_set_capacity(&self, name: String, capacity: u32) -> Result<rq::ResourceSnapshot, String> {
        rq::set_capacity(&name, capacity)
    }

    /// Blocks up to twice `rq::KICK_GRACE` while the holder lets go.
    pub fn resource_kick(&self, id: String) -> Result<rq::ResourceSnapshot, String> {
        rq::kick(&id)
    }

    pub fn resource_remove(&self, name: String) -> Result<rq::ResourceSnapshot, String> {
        rq::remove_resource(&name)
    }

    pub fn resource_history(&self, query: rq::HistoryQuery) -> Result<rq::ResourceHistory, String> {
        rq::read_history(&query)
    }

    /// The proc list, or no procs when nothing changed since `since`.
    pub fn list_procs_since(&self, since: Option<u64>) -> claw_fleet_core::proc_runner::ProcListing {
        claw_fleet_core::proc_runner::list_procs_since(since)
    }

    pub fn spawn_proc(
        &self,
        workspace_path: String,
        command: String,
        cols: u16,
        rows: u16,
    ) -> Result<claw_fleet_core::proc_runner::ProcRecord, String> {
        // The desktop binary itself is the host re-exec target — its main()
        // intercepts the fleet-proc-host marker before Tauri boots.
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate own binary: {e}"))?;
        claw_fleet_core::proc_runner::spawn_proc(&exe, &workspace_path, &command, cols, rows)
    }

    pub fn kill_proc(&self, id: String, force: bool) -> Result<(), String> {
        claw_fleet_core::proc_runner::kill_proc(&id, force)
    }

    pub fn proc_output(
        &self,
        id: String,
        offset: Option<u64>,
    ) -> Result<claw_fleet_core::proc_runner::ProcOutputChunk, String> {
        claw_fleet_core::proc_runner::proc_output(&id, offset)
    }

    pub fn proc_get(&self, id: String) -> Result<claw_fleet_core::proc_runner::ProcRecord, String> {
        claw_fleet_core::proc_runner::get_proc(&id)
    }

    pub fn proc_input(&self, id: String, data_b64: String) -> Result<(), String> {
        claw_fleet_core::proc_runner::proc_input(&id, &data_b64)
    }

    pub fn proc_resize(&self, id: String, cols: u16, rows: u16) -> Result<(), String> {
        claw_fleet_core::proc_runner::proc_resize(&id, cols, rows)
    }

    pub fn clear_procs(
        &self,
        id: Option<String>,
        workspace_path: Option<String>,
    ) -> Result<u32, String> {
        match id {
            Some(id) => claw_fleet_core::proc_runner::clear_proc(&id).map(|()| 1),
            None => claw_fleet_core::proc_runner::clear_finished_procs(workspace_path.as_deref()),
        }
    }

    pub fn account_info(&self) -> AccountInfoFuture {
        Box::pin(crate::account::fetch_account_info())
    }

    pub fn source_account(&self, source: &str) -> SourceDataFuture {
        let config = crate::agent_source::SourcesConfig::load();
        if !config.is_source_enabled(source) {
            let msg = format!("Source '{}' is disabled", source);
            return Box::pin(async move { Err(msg) });
        }
        // Clone Arc and move the blocking work into the future so the backend
        // mutex is released before the (potentially slow) HTTP / subprocess
        // call runs.  This lets multiple source fetches run in parallel.
        let sources = self.sources.clone();
        let source = source.to_string();
        Box::pin(async move {
            match crate::agent_source::find_source_by_api_name(&sources, &source) {
                Some(s) => s.fetch_account(),
                None => Err(format!("Unknown source: {source}")),
            }
        })
    }

    pub fn source_usage(&self, source: &str) -> SourceDataFuture {
        let config = crate::agent_source::SourcesConfig::load();
        if !config.is_source_enabled(source) {
            let msg = format!("Source '{}' is disabled", source);
            return Box::pin(async move { Err(msg) });
        }
        // Clone Arc and move the blocking work into the future so the backend
        // mutex is released before the (potentially slow) HTTP / subprocess
        // call runs.  This lets multiple source fetches run in parallel.
        let sources = self.sources.clone();
        let source = source.to_string();
        Box::pin(async move {
            match crate::agent_source::find_source_by_api_name(&sources, &source) {
                Some(s) => s.fetch_usage(),
                None => Err(format!("Unknown source: {source}")),
            }
        })
    }

    pub fn usage_summaries(&self) -> Vec<crate::ui_types::SourceUsageSummary> {
        self.sources
            .iter()
            .filter(|s| s.is_available())
            .filter_map(|s| s.usage_summary())
            .collect()
    }

    pub fn today_usage(&self) -> crate::today_usage::TodayUsage {
        let sessions = self.sessions.lock().unwrap().clone();
        crate::today_usage::today_usage(&sessions)
    }

    pub fn usage_range_breakdown(
        &self,
        from_ms: i64,
        to_ms: i64,
        workspace: Option<&str>,
    ) -> crate::today_usage::UsageRangeBreakdown {
        let sessions = self.sessions.lock().unwrap().clone();
        crate::today_usage::usage_range_breakdown(&sessions, from_ms, to_ms, workspace)
    }

    pub fn check_setup(&self) -> crate::ui_types::SetupStatus {
        let (cli_installed, cli_path) = crate::check_cli_installed();
        let claude_dir_exists = crate::session::get_claude_dir()
            .map(|d| d.is_dir())
            .unwrap_or(false);
        let sessions = self.sessions.lock().unwrap().clone();
        let detected_tools = crate::detect_installed_tools();
        let logged_in = crate::account::read_keychain_credentials().is_ok();
        let has_sessions = !sessions.is_empty();

        crate::ui_types::SetupStatus {
            cli_installed,
            cli_path,
            claude_dir_exists,
            detected_tools,
            logged_in,
            has_sessions,
            credentials_valid: None,
        }
    }

    pub fn harness_statuses(&self) -> Vec<crate::harness_status::HarnessStatus> {
        crate::harness_status::probe_all()
    }

    pub fn start_watch(&self, path: String) -> Result<u64, String> {
        match watch_start_target(&self.sources, &path)? {
            // Non-filesystem (polling) source — seed with the source's current
            // tail cursor so the 1s poll-tail loop only emits genuinely new
            // messages instead of re-sending the tail window on its first tick.
            None => {
                let cursor = find_source_for_path(&self.sources, &path)
                    .and_then(|s| s.tail_cursor(&path).ok())
                    .unwrap_or(0);
                self.watch.set(path, cursor);
                Ok(cursor)
            }
            Some((real_path, size)) => {
                self.watch.set(real_path, size);
                Ok(size)
            }
        }
    }

    pub fn stop_watch(&self) {
        self.watch.clear();
    }

    pub fn list_memories(&self) -> Vec<crate::memory::WorkspaceMemory> {
        let mut all = Vec::new();
        for source in self.sources.iter() {
            all.extend(source.list_memories());
        }
        all
    }

    pub fn read_live_thinking(
        &self,
        session_id: &str,
    ) -> Option<claw_fleet_core::live_thinking::LiveThinking> {
        claw_fleet_core::live_thinking::read_live_thinking(session_id)
    }

    pub fn get_memory_content(&self, path: &str) -> Result<String, String> {
        for source in self.sources.iter() {
            if let Ok(content) = source.get_memory_content(path) {
                return Ok(content);
            }
        }
        Err("Memory file not found in any source".to_string())
    }

    pub fn get_memory_history(&self, path: &str) -> Vec<crate::memory::MemoryHistoryEntry> {
        for source in self.sources.iter() {
            let history = source.get_memory_history(path);
            if !history.is_empty() {
                return history;
            }
        }
        vec![]
    }

    pub fn list_wiki_docs(&self) -> Vec<crate::wiki::WikiDoc> {
        crate::wiki::list_docs()
    }

    pub fn get_handoff_chain(
        &self,
        session_id: &str,
    ) -> Result<Option<crate::handoff::HandoffChain>, String> {
        Ok(crate::handoff::chain_containing(session_id))
    }

    /// Write the debug bundle for the chain containing `session_id` to `dest`.
    pub fn export_chain_bundle(
        &self,
        session_id: &str,
        dest: &str,
    ) -> Result<crate::chain_export::ChainExportSummary, String> {
        crate::chain_export::export_chain(session_id, std::path::Path::new(dest))
    }

    /// Save-dialog default name for that bundle.
    pub fn chain_bundle_file_name(&self, session_id: &str) -> String {
        crate::chain_export::default_file_name(session_id)
    }

    pub fn get_wiki_doc(&self, slug: &str) -> Result<crate::wiki::WikiDoc, String> {
        crate::wiki::get_doc(slug)
    }

    pub fn get_wiki_file(
        &self,
        slug: &str,
        version: &str,
        relpath: &str,
    ) -> Result<crate::wiki::WikiFileBytes, String> {
        crate::wiki::get_file(slug, version, relpath)
    }

    pub fn get_decision_asset(
        &self,
        id: &str,
        qidx: &str,
        relpath: &str,
    ) -> Result<crate::mcp_ipc::DecisionAssetBytes, String> {
        crate::mcp_ipc::read_decision_asset(id, qidx, relpath)
    }

    pub fn list_session_images(&self, session_id: &str) -> Vec<crate::codex_image::GeneratedImage> {
        crate::codex_image::list_thread_images(session_id)
    }

    pub fn get_session_image(
        &self,
        session_id: &str,
        name: &str,
    ) -> Result<crate::codex_image::GeneratedImageBytes, String> {
        crate::codex_image::read_thread_image(session_id, name)
    }

    pub fn list_artifacts(&self) -> Vec<crate::artifacts::Artifact> {
        crate::artifacts::list()
    }

    pub fn get_artifact(&self, id: &str) -> Result<crate::artifacts::Artifact, String> {
        crate::artifacts::get(id)
    }

    pub fn add_artifact(
        &self,
        source_path: &str,
        title: &str,
        note: &str,
        workspace_path: &str,
        session_id: Option<&str>,
    ) -> Result<crate::artifacts::Artifact, String> {
        fn opt(s: &str) -> Option<&str> {
            if s.trim().is_empty() {
                None
            } else {
                Some(s)
            }
        }
        crate::artifacts::add(
            std::path::Path::new(source_path),
            opt(title),
            opt(note),
            std::path::Path::new(workspace_path),
            session_id,
        )
    }

    pub fn update_artifact(
        &self,
        id: &str,
        title: Option<&str>,
        note: Option<&str>,
        starred: Option<bool>,
        path: Option<&str>,
    ) -> Result<crate::artifacts::Artifact, String> {
        crate::artifacts::update(id, title, note, starred, path)
    }

    pub fn delete_artifact(&self, id: &str) -> Result<(), String> {
        crate::artifacts::delete(id)
    }

    /// Stream a folder's artifacts into a zip at `dest` on this machine.
    pub fn export_artifact_folder(
        &self,
        workspace_path: &str,
        directory: &str,
        dest: &str,
    ) -> Result<crate::artifacts::FolderZip, String> {
        let root = crate::artifacts::artifacts_dir()
            .ok_or_else(|| "cannot determine home dir".to_string())?;
        crate::artifacts::export_folder_zip(
            &root,
            workspace_path,
            directory,
            std::path::Path::new(dest),
        )
    }

    /// What such an export would contain, for the save dialog's default name
    /// and for telling the user an empty folder is empty *before* they pick a
    /// destination.
    pub fn artifact_folder_zip_plan(
        &self,
        workspace_path: &str,
        directory: &str,
    ) -> crate::artifacts::FolderZip {
        match crate::artifacts::artifacts_dir() {
            Some(root) => crate::artifacts::folder_zip_plan(&root, workspace_path, directory),
            None => crate::artifacts::FolderZip::default(),
        }
    }

    pub fn list_artifact_folders(&self) -> Vec<crate::artifacts::Folder> {
        crate::artifacts::list_folders()
    }

    pub fn create_artifact_folder(
        &self,
        workspace_path: &str,
        path: &str,
    ) -> Result<crate::artifacts::Folder, String> {
        crate::artifacts::create_folder(std::path::Path::new(workspace_path), path)
    }

    pub fn delete_artifact_folder(&self, workspace_path: &str, path: &str) -> Result<(), String> {
        crate::artifacts::delete_folder(std::path::Path::new(workspace_path), path)
    }

    pub fn rename_artifact_folder(
        &self,
        workspace_path: &str,
        from: &str,
        to: &str,
    ) -> Result<usize, String> {
        crate::artifacts::rename_folder(std::path::Path::new(workspace_path), from, to)
    }

    pub fn library_tree(
        &self,
        workspace: Option<&str>,
    ) -> Result<Vec<crate::library::LibraryProject>, String> {
        crate::library::tree(workspace)
    }

    pub fn library_outline(
        &self,
        workspace: Option<&str>,
        recent: usize,
    ) -> Result<Vec<crate::library::LibraryProject>, String> {
        crate::library::outline(workspace, recent)
    }

    pub fn library_folder_items(
        &self,
        workspace_path: &str,
        folder: &str,
    ) -> Result<Vec<crate::library::LibraryItem>, String> {
        crate::library::folder_items(workspace_path, folder)
    }

    /// Pack a folder, a selection or a whole project into a zip at `dest`.
    pub fn library_export(
        &self,
        spec: &crate::library_export::ExportSpec,
        dest: &str,
    ) -> Result<crate::library_export::LibraryZip, String> {
        crate::library_export::export_to_file(spec, std::path::Path::new(dest))
    }

    pub fn library_search(
        &self,
        query: &str,
        workspace: Option<String>,
        kind: Option<String>,
        limit: usize,
    ) -> Result<Vec<crate::library_index::LibraryHit>, String> {
        let opts = crate::library_index::SearchOpts { workspace, kind, limit };
        crate::library_index::search(query, &opts)
    }

    pub fn library_create_folder(
        &self,
        workspace_path: &str,
        path: &str,
        description: Option<&str>,
    ) -> Result<crate::library::LibraryFolder, String> {
        crate::library::create_folder(workspace_path, path, description)
    }

    pub fn library_describe_folder(
        &self,
        workspace_path: &str,
        path: &str,
        description: &str,
    ) -> Result<crate::library::LibraryFolder, String> {
        crate::library::describe_folder(workspace_path, path, description)
    }

    pub fn library_accept_folder(
        &self,
        workspace_path: &str,
        path: &str,
    ) -> Result<crate::library::LibraryFolder, String> {
        crate::library::accept_folder(workspace_path, path)
    }

    pub fn library_delete_folder(&self, workspace_path: &str, path: &str) -> Result<(), String> {
        crate::library::delete_folder(workspace_path, path)
    }

    pub fn library_rename_folder(
        &self,
        workspace_path: &str,
        from: &str,
        to: &str,
    ) -> Result<crate::library::FolderRename, String> {
        crate::library::rename_folder(workspace_path, from, to)
    }

    pub fn library_move_item(
        &self,
        kind: &str,
        id: &str,
        folder: &str,
    ) -> Result<crate::library::LibraryItem, String> {
        crate::library::move_item(kind, id, folder)
    }

    pub fn library_ingest_start_paths(
        &self,
        workspace_path: &str,
        paths: &[String],
    ) -> Result<crate::library_ingest::IngestBatch, String> {
        crate::library_ingest::start_paths(workspace_path, paths)
    }

    pub fn library_ingest_batches(
        &self,
        workspace: Option<&str>,
    ) -> Result<Vec<crate::library_ingest::BatchSummary>, String> {
        crate::library_ingest::list_batches(workspace)
    }

    pub fn library_ingest_batch(&self, id: &str) -> Result<crate::library_ingest::IngestBatch, String> {
        crate::library_ingest::get_batch(id)
    }

    /// One item when `item_id` is given, else the whole batch.
    pub fn library_ingest_undo(
        &self,
        batch_id: &str,
        item_id: Option<&str>,
    ) -> Result<crate::library_ingest::IngestBatch, String> {
        match item_id.filter(|i| !i.is_empty()) {
            Some(item) => crate::library_ingest::undo_item(batch_id, item),
            None => crate::library_ingest::undo_batch(batch_id),
        }
    }

    pub fn library_ingest_move(
        &self,
        batch_id: &str,
        item_id: &str,
        folder: &str,
    ) -> Result<crate::library_ingest::IngestBatch, String> {
        crate::library_ingest::move_item(batch_id, item_id, folder)
    }

    pub fn library_ingest_dismiss(&self, batch_id: &str) -> Result<(), String> {
        crate::library_ingest::dismiss_batch(batch_id)
    }

    pub fn library_backfill_status(&self) -> Result<crate::library_summary::BackfillStatus, String> {
        crate::library_summary::backfill_status()
    }

    pub fn library_backfill_start(&self) -> Result<crate::library_summary::BackfillStatus, String> {
        crate::library_summary::start_backfill()
    }

    pub fn library_backfill_stop(&self) -> Result<crate::library_summary::BackfillStatus, String> {
        crate::library_summary::stop_backfill()
    }

    pub fn library_refile_plan(
        &self,
        workspace: &str,
    ) -> Result<crate::library_ingest::refile::RefilePlan, String> {
        crate::library_ingest::refile::refile_plan(workspace)
    }

    pub fn library_refile_start(
        &self,
        workspace_path: &str,
        force: bool,
    ) -> Result<crate::library_ingest::IngestBatch, String> {
        crate::library_ingest::refile::start_refile(workspace_path, force)
    }

    pub fn read_artifact_bytes(
        &self,
        id: &str,
        range: Option<(u64, u64)>,
    ) -> Result<crate::artifacts::ArtifactBytes, String> {
        crate::artifacts::read_bytes(id, range)
    }

    /// Bytes of one specific version; `None` is the current one.
    pub fn read_artifact_version_bytes(
        &self,
        id: &str,
        version: Option<&str>,
        range: Option<(u64, u64)>,
    ) -> Result<crate::artifacts::ArtifactBytes, String> {
        crate::artifacts::read_version_bytes(id, version, range)
    }

    /// A video artifact's host-extracted poster frame as JPEG.
    pub fn read_artifact_poster(
        &self,
        id: &str,
    ) -> Result<crate::artifacts::ArtifactBytes, String> {
        crate::video_poster::read_poster(id)
    }

    pub fn rollback_artifact(
        &self,
        id: &str,
        version: &str,
    ) -> Result<crate::artifacts::Artifact, String> {
        crate::artifacts::rollback(id, version)
    }

    pub fn artifact_usage(&self) -> crate::artifacts::StoreUsage {
        crate::artifacts::usage()
    }

    pub fn delete_wiki_doc(&self, slug: &str) -> Result<(), String> {
        crate::wiki::delete_doc(slug)
    }

    pub fn delete_wiki_version(&self, slug: &str, version: &str) -> Result<(), String> {
        crate::wiki::delete_version(slug, version)
    }

    pub fn move_wiki_doc(&self, from: &str, to: &str) -> Result<crate::wiki::WikiDoc, String> {
        crate::wiki::move_doc(from, to)
    }

    pub fn move_wiki_folder(
        &self,
        from: &str,
        to: &str,
    ) -> Result<Vec<crate::wiki::WikiDoc>, String> {
        crate::wiki::move_folder(from, to)
    }

    pub fn delete_wiki_folder(&self, prefix: &str) -> Result<usize, String> {
        crate::wiki::delete_folder(prefix)
    }

    pub fn search_wiki_docs(&self, query: &str) -> Vec<crate::wiki::WikiSearchHit> {
        crate::wiki::search_docs(query)
    }

    pub fn export_wiki_doc(
        &self,
        slug: &str,
        version: &str,
    ) -> Result<crate::wiki::WikiExport, String> {
        crate::wiki::export_doc(slug, version)
    }

    pub fn publish_wiki_text(
        &self,
        slug: &str,
        title: &str,
        text: &str,
        workspace_path: &str,
        mode: crate::wiki::TextPublishMode,
    ) -> Result<crate::wiki::WikiDoc, String> {
        let title = (!title.trim().is_empty()).then_some(title);
        crate::wiki::publish_text(
            slug,
            title,
            text,
            std::path::Path::new(workspace_path),
            mode,
        )
    }

    pub fn get_task_plans(
        &self,
        workspace_path: &str,
        session_id: Option<&str>,
    ) -> Vec<crate::prd_tasks::TaskPlanDetail> {
        crate::prd_tasks::list_workspace_task_plans(
            std::path::Path::new(workspace_path),
            session_id,
        )
    }

    pub fn list_browse_paths(&self) -> Vec<String> {
        claw_fleet_core::browse_paths::list()
    }

    pub fn add_browse_path(&self, path: &str) -> Result<Vec<String>, String> {
        claw_fleet_core::browse_paths::add(path)
    }

    pub fn remove_browse_path(&self, path: &str) -> Result<Vec<String>, String> {
        claw_fleet_core::browse_paths::remove(path)
    }

    pub fn list_explorer_roots(
        &self,
        workspace: &str,
    ) -> Result<Vec<crate::file_explorer::ExplorerRoot>, String> {
        crate::file_explorer::list_roots(workspace, &self.known_workspaces())
    }

    pub fn list_explorer_dir(
        &self,
        workspace: &str,
        root: &str,
        rel_path: &str,
        show_ignored: bool,
    ) -> Result<Vec<crate::file_explorer::ExplorerEntry>, String> {
        crate::file_explorer::list_dir(
            workspace,
            root,
            rel_path,
            show_ignored,
            &self.known_workspaces(),
        )
    }

    pub fn read_explorer_file(
        &self,
        workspace: &str,
        root: &str,
        rel_path: &str,
    ) -> Result<crate::file_explorer::ExplorerFileContent, String> {
        crate::file_explorer::read_file(workspace, root, rel_path, &self.known_workspaces())
    }

    pub fn find_explorer_path(
        &self,
        workspace: &str,
        root: &str,
        rel_suffix: &str,
    ) -> Result<Vec<String>, String> {
        crate::file_explorer::find_by_suffix(workspace, root, rel_suffix, &self.known_workspaces())
    }

    pub fn read_explorer_bytes(
        &self,
        workspace: &str,
        root: &str,
        rel_path: &str,
    ) -> Result<crate::file_explorer::ExplorerBytes, String> {
        crate::file_explorer::read_bytes(workspace, root, rel_path, &self.known_workspaces())
    }

    /// Canonical path of an explorer file, through the same gate as
    /// `read_explorer_file`. For shell actions that act on the file.
    pub fn resolve_explorer_file(
        &self,
        workspace: &str,
        root: &str,
        rel_path: &str,
    ) -> Result<std::path::PathBuf, String> {
        crate::file_explorer::resolve_file(workspace, root, rel_path, &self.known_workspaces())
    }

    pub fn search_explorer_files(
        &self,
        workspace: &str,
        root: &str,
        query: &str,
        show_ignored: bool,
    ) -> Result<Vec<crate::file_explorer::ExplorerEntry>, String> {
        crate::file_explorer::search_by_name(
            workspace,
            root,
            query,
            show_ignored,
            &self.known_workspaces(),
        )
    }

    pub fn read_external_file(
        &self,
        path: &str,
    ) -> Result<crate::file_explorer::ExplorerFileContent, String> {
        crate::file_explorer::read_external_file(path)
    }

    pub fn list_external_dir(
        &self,
        path: &str,
    ) -> Result<crate::file_explorer::ExternalDirListing, String> {
        crate::file_explorer::list_external_dir(path)
    }

    pub fn resolve_prose_path(
        &self,
        workspace: &str,
        path: &str,
    ) -> crate::file_explorer::PathResolution {
        crate::file_explorer::resolve_prose_path(workspace, path)
    }

    pub fn list_scratchpad_dir(
        &self,
        workspace: &str,
        session_id: &str,
        rel_path: &str,
    ) -> Result<Vec<crate::file_explorer::ExplorerEntry>, String> {
        crate::file_explorer::list_scratchpad_dir(
            workspace,
            session_id,
            rel_path,
            &self.known_workspaces(),
        )
    }

    pub fn read_scratchpad_file(
        &self,
        workspace: &str,
        session_id: &str,
        rel_path: &str,
    ) -> Result<crate::file_explorer::ExplorerFileContent, String> {
        crate::file_explorer::read_scratchpad_file(
            workspace,
            session_id,
            rel_path,
            &self.known_workspaces(),
        )
    }

    /// Note files a session can see: its own, then its handoff predecessors'.
    pub fn list_session_notes(
        &self,
        session_id: &str,
    ) -> Result<Vec<claw_fleet_core::session_notes::NoteFile>, String> {
        claw_fleet_core::session_notes::list(session_id, None)
    }

    /// One note's full text. `session_id` is the file's *owner* (the `sessionId`
    /// on the listed entry), so an inherited note reads back as the predecessor
    /// wrote it rather than being re-resolved to the viewer's own copy.
    pub fn read_session_note(&self, session_id: &str, path: &str) -> Result<String, String> {
        claw_fleet_core::session_notes::read_owned(session_id, path)
    }

    /// Literal substring search across the notes this session can read.
    pub fn search_session_notes(
        &self,
        session_id: &str,
        query: &str,
    ) -> Result<Vec<claw_fleet_core::session_notes::NoteMatch>, String> {
        claw_fleet_core::session_notes::search(
            session_id,
            query,
            None,
            claw_fleet_core::session_notes::SEARCH_MAX_FILES,
            claw_fleet_core::session_notes::SEARCH_MAX_MATCHES_PER_FILE,
        )
    }

    /// Accept a side question about a session; the answer streams into the
    /// returned record's file, which the UI polls via `get_explanation`.
    pub fn explain_selection(
        &self,
        request: claw_fleet_core::session_explain::ExplainRequest,
    ) -> Result<claw_fleet_core::session_explain::ExplainRecord, String> {
        claw_fleet_core::session_explain::ask(request)
    }

    pub fn get_explanation(
        &self,
        session_id: &str,
        id: &str,
    ) -> Result<claw_fleet_core::session_explain::ExplainRecord, String> {
        claw_fleet_core::session_explain::get(session_id, id)
            .ok_or_else(|| "no such explanation".to_string())
    }

    pub fn list_explanations(
        &self,
        session_id: &str,
    ) -> Vec<claw_fleet_core::session_explain::ExplainRecord> {
        claw_fleet_core::session_explain::list(session_id)
    }

    /// Take a side question out of the rail (or hand it back), for good.
    pub fn dismiss_explanation(
        &self,
        session_id: &str,
        id: &str,
        dismissed: bool,
    ) -> Result<(), String> {
        claw_fleet_core::session_explain::set_dismissed(session_id, id, dismissed)
    }

    pub fn git_status(
        &self,
        workspace: &str,
        root: &str,
    ) -> Result<crate::git_ops::GitStatus, String> {
        crate::git_ops::git_status(workspace, root, &self.known_workspaces())
    }

    pub fn git_push(
        &self,
        workspace: &str,
        root: &str,
    ) -> Result<crate::git_ops::GitOpResult, String> {
        crate::git_ops::git_push(workspace, root, &self.known_workspaces())
    }

    pub fn git_pull(
        &self,
        workspace: &str,
        root: &str,
    ) -> Result<crate::git_ops::GitOpResult, String> {
        crate::git_ops::git_pull(workspace, root, &self.known_workspaces())
    }

    pub fn start_git_clone(
        &self,
        url: &str,
        dest: &str,
    ) -> Result<claw_fleet_core::proc_runner::ProcRecord, String> {
        let prepared = claw_fleet_core::git_ops::prepare_clone(url, dest)?;
        let exe = std::env::current_exe().map_err(|e| format!("cannot locate own binary: {e}"))?;
        claw_fleet_core::proc_runner::spawn_proc(
            &exe,
            &prepared.parent.to_string_lossy(),
            &prepared.command,
            claw_fleet_core::git_ops::CLONE_PTY_COLS,
            claw_fleet_core::git_ops::CLONE_PTY_ROWS,
        )
    }

    pub fn git_clone(&self, url: &str, dest: &str) -> Result<crate::git_ops::GitOpResult, String> {
        let result = crate::git_ops::git_clone(url, dest)?;
        // A fresh clone has no sessions, so without registering it the repository page
        // would list the card and then refuse to open its file tree.
        if let Err(e) = claw_fleet_core::browse_paths::add(dest) {
            claw_fleet_core::log_debug(&format!(
                "[local_backend] clone succeeded but registering {dest} as browsable failed: {e}"
            ));
        }
        Ok(result)
    }

    pub fn list_skills(&self) -> Vec<crate::skills::SkillItem> {
        crate::skills::scan_all_skills_for_workspaces(&self.known_workspaces())
    }

    pub fn skill_sync_inventory(&self) -> Result<Vec<crate::skill_sync::SkillSyncEntry>, String> {
        crate::skill_sync::inventory()
    }

    pub fn skill_sync_apply(&self) -> Result<crate::skill_sync::SkillSyncReport, String> {
        crate::skill_sync::sync(true)
    }

    pub fn skill_sync_adopt(
        &self,
        path: &str,
    ) -> Result<crate::skill_sync::SkillSyncReport, String> {
        crate::skill_sync::adopt(std::path::Path::new(path))
    }

    pub fn skill_sync_unlink(
        &self,
        slug: &str,
        target: crate::skill_sync::SkillTarget,
    ) -> Result<crate::skill_sync::SkillSyncAction, String> {
        crate::skill_sync::unlink(slug, target)
    }

    pub fn get_skill_autosync(&self) -> Result<bool, String> {
        Ok(crate::skill_sync::auto_sync_enabled())
    }

    pub fn set_skill_autosync(&self, enabled: bool) -> Result<(), String> {
        crate::skill_sync::set_auto_sync_enabled(enabled)
    }

    pub fn list_plugins(&self) -> Vec<crate::plugins::PluginItem> {
        crate::plugins::scan_with_catalog()
    }

    pub fn set_plugin_enabled(&self, plugin_id: &str, enabled: bool) -> Result<(), String> {
        crate::claude_cli::set_plugin_enabled(plugin_id, enabled).map_err(|e| e.to_string())
    }

    pub fn install_plugin(&self, plugin_id: &str) -> Result<(), String> {
        crate::claude_cli::install_plugin(plugin_id).map_err(|e| e.to_string())
    }

    pub fn uninstall_plugin(&self, plugin_id: &str) -> Result<(), String> {
        crate::claude_cli::uninstall_plugin(plugin_id).map_err(|e| e.to_string())
    }

    pub fn list_marketplaces(&self) -> Vec<crate::claude_cli::CliMarketplace> {
        crate::claude_cli::list_marketplaces().unwrap_or_default()
    }

    pub fn add_marketplace(&self, source: &str) -> Result<(), String> {
        crate::claude_cli::add_marketplace(source).map_err(|e| e.to_string())
    }

    pub fn remove_marketplace(&self, name: &str) -> Result<(), String> {
        crate::claude_cli::remove_marketplace(name).map_err(|e| e.to_string())
    }

    pub fn get_skill_content(&self, path: &str) -> Result<String, String> {
        crate::skills::read_skill_file(path)
    }

    pub fn list_skill_files(
        &self,
        skill_path: &str,
    ) -> Result<Vec<crate::skills::SkillFileEntry>, String> {
        crate::skills::list_skill_files(skill_path)
    }

    pub fn delete_skill(&self, skill_path: &str) -> Result<(), String> {
        crate::skills::delete_skill(skill_path)
    }

    pub fn get_skill_history(
        &self,
        jsonl_path: &str,
    ) -> Result<Vec<claw_fleet_core::skill_history::SkillInvocation>, String> {
        use claw_fleet_core::skill_history;
        let main_path = std::path::Path::new(jsonl_path);
        let main_msgs = self.get_messages(jsonl_path)?;
        let mut out = skill_history::extract_from_messages(&main_msgs, false);

        for sub in skill_history::subagent_jsonl_paths(main_path) {
            let sub_str = sub.to_string_lossy().to_string();
            // Best-effort: a single broken subagent file shouldn't lose the rest.
            let Ok(msgs) = self.get_messages(&sub_str) else {
                continue;
            };
            out.extend(skill_history::extract_from_messages(&msgs, true));
        }

        skill_history::sort_by_timestamp(&mut out);
        Ok(out)
    }

    pub fn get_workflow_trees(
        &self,
        jsonl_path: &str,
    ) -> Result<Vec<claw_fleet_core::workflow::WorkflowTree>, String> {
        Ok(claw_fleet_core::workflow::discover_workflow_trees(
            std::path::Path::new(jsonl_path),
        ))
    }

    pub fn get_task_token_breakdown(
        &self,
        main_jsonl_path: &str,
        project_root: Option<&str>,
    ) -> Result<claw_fleet_core::token_analysis::TaskTokenBreakdown, String> {
        let main_path = std::path::Path::new(main_jsonl_path);
        let project_path = project_root.map(std::path::Path::new);
        claw_fleet_core::token_analysis::aggregate_task(main_path, project_path)
    }

    pub fn get_codex_token_breakdown(
        &self,
        jsonl_path: &str,
    ) -> Result<claw_fleet_core::codex_source::CodexTokenBreakdown, String> {
        claw_fleet_core::codex_source::codex_token_breakdown(jsonl_path)
    }

    pub fn get_dsh_token_breakdown(
        &self,
        uri: &str,
    ) -> Result<claw_fleet_core::dsh_source::DshTokenBreakdown, String> {
        claw_fleet_core::dsh_source::dsh_token_breakdown(uri)
    }

    pub fn get_dsh_session_cost(
        &self,
        uri: &str,
    ) -> Result<claw_fleet_core::dsh_cost::DshSessionCost, String> {
        claw_fleet_core::dsh_cost::dsh_session_cost(uri)
    }

    pub fn dsh_models(&self) -> Result<claw_fleet_core::dsh_source::DshModelCatalog, String> {
        claw_fleet_core::dsh_source::dsh_models()
    }

    /// Fleet's own model catalog for the launcher's model / effort menus.
    pub fn model_catalog(&self) -> Vec<claw_fleet_core::model_catalog::PickerHarness> {
        claw_fleet_core::model_catalog::picker_catalog()
    }

    pub fn get_waiting_alerts(&self) -> Vec<WaitingAlert> {
        self.waiting_alerts
            .lock()
            .unwrap()
            .values()
            .cloned()
            .collect()
    }

    pub fn get_hooks_plan(&self) -> crate::hooks::HookSetupPlan {
        crate::hooks::plan_hook_setup()
    }

    pub fn apply_guard_hook(&self) -> Result<(), String> {
        crate::hooks::apply_guard_hook()
    }

    pub fn remove_guard_hook(&self) -> Result<(), String> {
        crate::hooks::remove_guard_hook()
    }

    pub fn respond_to_guard(
        &self,
        id: &str,
        allow: bool,
        always_allow: Option<crate::guard::GuardAlwaysAllow>,
        reason: Option<String>,
    ) -> Result<(), String> {
        use crate::guard::{GuardDecision, GuardResponse};

        // Persist the user's "always allow" rule before writing the response
        // file — that way a later guard invocation for the same prefix already
        // sees the rule on disk and short-circuits.  Only honour always_allow
        // when the user actually allowed; a "Block + always allow" combo would
        // be nonsensical.
        if allow {
            if let Some(rule) = always_allow.as_ref() {
                if !rule.prefix.trim().is_empty() {
                    crate::audit::add_guard_allow_rule(
                        rule.prefix.clone(),
                        rule.source_tag.clone(),
                    );
                }
            }
        }

        let resp = GuardResponse {
            id: id.to_string(),
            decision: if allow {
                GuardDecision::Allow
            } else {
                GuardDecision::Block
            },
            reason: if allow { None } else { reason },
        };
        let result = crate::guard::write_response(&resp);
        result
    }

    pub fn analyze_guard_command(
        &self,
        command: &str,
        context: &str,
        lang: &str,
    ) -> Result<String, String> {
        use crate::audit;
        use crate::guard;
        use crate::llm_provider;

        let risk_tags = audit::classify_bash_command_pub(command)
            .map(|(_, tags)| tags)
            .unwrap_or_default();

        let prompt = guard::build_analysis_prompt(command, &risk_tags, context, lang);

        let llm_cfg = self.get_llm_config();
        if llm_cfg.provider == "none" {
            return Err("LLM provider is disabled".to_string());
        }

        let timeout = std::time::Duration::from_secs(30);
        llm_provider::complete_routed(
            &llm_cfg,
            llm_provider::ModelSlot::Fast,
            &prompt,
            timeout,
            crate::llm_usage::SCENARIO_GUARD_COMMAND,
        )
        .ok_or_else(|| "LLM analysis timed out or failed".to_string())
    }

    pub fn list_permission_grants(
        &self,
    ) -> Vec<claw_fleet_core::permission_grants::PermissionGrant> {
        claw_fleet_core::permission_grants::list()
    }

    pub fn remove_permission_grant(&self, tool_name: &str) -> Result<(), String> {
        claw_fleet_core::permission_grants::remove(tool_name)
    }

    pub fn list_guard_allow_rules(&self) -> Vec<crate::audit::GuardAllowRule> {
        crate::audit::list_guard_allow_rules()
    }

    pub fn remove_guard_allow_rule(&self, id: &str) -> Result<(), String> {
        crate::audit::remove_guard_allow_rule(id)
    }

    pub fn apply_elicitation_hook(&self) -> Result<(), String> {
        crate::hooks::apply_elicitation_hook()
    }

    pub fn remove_elicitation_hook(&self) -> Result<(), String> {
        crate::hooks::remove_elicitation_hook()
    }

    pub fn apply_interaction_mode(&self, user_title: &str, locale: &str) -> Result<(), String> {
        crate::interaction_mode::apply_interaction_mode(user_title, locale)
    }

    pub fn remove_interaction_mode(&self) -> Result<(), String> {
        crate::interaction_mode::remove_interaction_mode()
    }

    pub fn apply_wiki_guidance(&self, locale: &str) -> Result<(), String> {
        crate::wiki_guidance::apply_wiki_guidance(locale)
    }

    pub fn remove_wiki_guidance(&self) -> Result<(), String> {
        crate::wiki_guidance::remove_wiki_guidance()
    }

    pub fn apply_model_guidance(&self, locale: &str) -> Result<(), String> {
        crate::model_guidance::apply_model_guidance(locale)
    }

    pub fn remove_model_guidance(&self) -> Result<(), String> {
        crate::model_guidance::remove_model_guidance()
    }

    pub fn apply_session_title_guidance(
        &self,
        user_title: &str,
        locale: &str,
    ) -> Result<(), String> {
        crate::session_title_guidance::apply_session_title_guidance(user_title, locale)
    }

    pub fn remove_session_title_guidance(&self) -> Result<(), String> {
        crate::session_title_guidance::remove_session_title_guidance()
    }

    pub fn interaction_diagnostics(
        &self,
    ) -> Vec<crate::interaction_mode_diagnostics::DiagnosticCheck> {
        crate::interaction_mode_diagnostics::run_checks()
    }

    pub fn test_decision_end_to_end(
        &self,
    ) -> Result<crate::interaction_mode_test::TestRunResult, String> {
        crate::interaction_mode_test::run_end_to_end_test(std::time::Duration::from_secs(10))
    }

    pub fn test_decision_via_claude_cli(
        &self,
    ) -> Result<crate::interaction_mode_test::TestRunResult, String> {
        crate::interaction_mode_test::run_claude_cli_test(std::time::Duration::from_secs(60))
    }

    pub fn apply_prd_mode(&self, user_title: &str, locale: &str) -> Result<(), String> {
        crate::prd_discipline::apply_prd_discipline(user_title, locale)?;
        crate::hooks::apply_prd_context_hook()?;
        // Rule 5's enforcement layer — denies the built-in schedulers that
        // silently strand a Fleet turn. Applied here (not behind its own
        // toggle) so an already-enabled PRD mode picks it up on the next
        // auto-apply pass.
        crate::hooks::apply_wakeup_guard_hook()?;
        Ok(())
    }

    pub fn apply_recent_sessions(&self) -> Result<(), String> {
        crate::hooks::apply_recent_sessions()
    }

    pub fn remove_recent_sessions(&self) -> Result<(), String> {
        crate::hooks::remove_recent_sessions()
    }

    pub fn apply_notes_hint(&self) -> Result<(), String> {
        crate::hooks::apply_notes_hint()
    }

    pub fn remove_notes_hint(&self) -> Result<(), String> {
        crate::hooks::remove_notes_hint()
    }

    pub fn apply_lessons(&self) -> Result<(), String> {
        crate::lessons_store::apply_lessons()
    }

    pub fn remove_lessons(&self) -> Result<(), String> {
        crate::lessons_store::remove_lessons()
    }

    pub fn remove_prd_mode(&self) -> Result<(), String> {
        // Remove all three halves regardless of which fails — best effort, then
        // surface the first error if any so the UI can re-try.
        let r1 = crate::prd_discipline::remove_prd_discipline();
        let r2 = crate::hooks::remove_prd_context_hook();
        let r3 = crate::hooks::remove_wakeup_guard_hook();
        r1.and(r2).and(r3)
    }

    pub fn reconcile_codex_guidance(&self, user_title: &str, locale: &str) -> Result<(), String> {
        // Both non-Claude carriers, not just codex — see the trait doc for why
        // the method keeps its codex-era name. Each is attempted regardless of
        // the other's outcome so one broken harness home cannot strand the
        // other's blocks; the first error is what the UI retries on.
        let codex = crate::codex_guidance::reconcile_codex_from_claude_state(user_title, locale);
        let dsh = crate::dsh_guidance::reconcile_dsh_from_claude_state(user_title, locale);
        // And the guidance Fleet hands its own claude sessions at launch.
        let claude = crate::claude_launch::reconcile_guidance(user_title, locale);
        // agy (Beta): Fleet's named hook + MCP entry in agy's shared config.
        let agy = crate::agy_hooks::reconcile();
        codex.and(dsh).and(claude).and(agy)
    }

    pub fn respond_to_elicitation(
        &self,
        id: &str,
        declined: bool,
        answers: std::collections::HashMap<String, String>,
        task_outcome: Option<claw_fleet_core::task_outcome::TaskOutcome>,
    ) -> Result<(), String> {
        let resp = crate::elicitation::ElicitationResponse {
            id: id.to_string(),
            declined,
            answers,
            task_outcome,
        };
        // A parked card has no producer left polling for a response file: the
        // hook that asked timed out and its turn was interrupted. `deliver_response`
        // stamps the task's terminal state (when the card was ended with its
        // terminal button) and then resumes the session with the answer instead
        // (or, if the user declined, just drops the question).
        crate::elicitation::deliver_response(&resp)
    }

    pub fn respond_to_fleet_ask(
        &self,
        id: &str,
        cancelled: bool,
        answers: std::collections::BTreeMap<String, String>,
        task_outcome: Option<claw_fleet_core::task_outcome::TaskOutcome>,
    ) -> Result<(), String> {
        let resp = claw_fleet_core::mcp_ipc::FleetAskResponse {
            id: id.to_string(),
            answers,
            cancelled,
            task_outcome,
            side_question_digest: None,
        };
        claw_fleet_core::mcp_ipc::deliver_response(&resp)
    }

    pub fn respond_to_permission_prompt(
        &self,
        id: &str,
        allow: bool,
        always_allow: bool,
        always_allow_server: bool,
        reason: Option<String>,
    ) -> Result<(), String> {
        let resp = claw_fleet_core::permission_prompt_ipc::PermissionPromptResponse {
            id: id.to_string(),
            decision: if allow && always_allow {
                // The `fleet mcp` gate persists the grant when it reads this.
                claw_fleet_core::permission_prompt_ipc::PermissionPromptDecision::AlwaysAllow
            } else if allow {
                claw_fleet_core::permission_prompt_ipc::PermissionPromptDecision::Allow
            } else {
                claw_fleet_core::permission_prompt_ipc::PermissionPromptDecision::Deny
            },
            always_allow_server: allow && always_allow && always_allow_server,
            reason,
        };
        claw_fleet_core::permission_prompt_ipc::write_response(&resp)
    }

    pub fn respond_to_a2ui_render(
        &self,
        id: &str,
        cancelled: bool,
        action_name: Option<String>,
        action_context: std::collections::BTreeMap<String, String>,
    ) -> Result<(), String> {
        let resp = claw_fleet_core::mcp_a2ui_ipc::A2uiRenderResponse {
            id: id.to_string(),
            action_name,
            action_context,
            cancelled,
        };
        claw_fleet_core::parked::deliver(
            id,
            &resp,
            cancelled,
            claw_fleet_core::mcp_a2ui_ipc::write_response,
        )
    }

    pub fn apply_plan_approval_hook(&self) -> Result<(), String> {
        crate::hooks::apply_plan_approval_hook()
    }

    pub fn remove_plan_approval_hook(&self) -> Result<(), String> {
        crate::hooks::remove_plan_approval_hook()
    }

    pub fn list_pending_plan_approvals(&self) -> Vec<crate::plan_approval::PlanApprovalRequest> {
        let ids = crate::plan_approval::list_pending_requests();
        let sessions = self.sessions.lock().unwrap().clone();
        ids.iter()
            .filter_map(|id| {
                let mut req = crate::plan_approval::read_request(id)?;
                claw_fleet_core::pending_decisions::decorate(&mut req, &sessions);
                Some(req)
            })
            .collect()
    }

    pub fn list_pending_decisions(&self) -> claw_fleet_core::ui_types::PendingDecisions {
        let sessions = self.sessions.lock().unwrap().clone();
        claw_fleet_core::pending_decisions::collect(&sessions)
    }

    pub fn respond_to_plan_approval(
        &self,
        id: &str,
        decision: &str,
        edited_plan: Option<String>,
        feedback: Option<String>,
    ) -> Result<(), String> {
        let resp = crate::plan_approval::PlanApprovalResponse {
            id: id.to_string(),
            decision: decision.to_string(),
            edited_plan,
            feedback,
        };
        // `dismissed: false` — a rejection is an answer the agent has to be woken
        // up to hear ("Boss rejected it, reason is…"), not a card the user waved away.
        let result = claw_fleet_core::parked::deliver(
            id,
            &resp,
            false,
            crate::plan_approval::write_response,
        );
        result
    }

    pub fn list_session_decisions(
        &self,
        session_id: &str,
        jsonl_path: Option<&str>,
    ) -> Vec<crate::decision_history::DecisionHistoryRecord> {
        let resolved = if jsonl_path.is_none() {
            self.sessions
                .lock()
                .unwrap()
                .iter()
                .find(|s| s.id == session_id)
                .map(|s| s.jsonl_path.clone())
        } else {
            None
        };
        let path = jsonl_path.or(resolved.as_deref()).map(std::path::Path::new);
        crate::decision_history::list_session_records_with_jsonl(session_id, path)
    }

    pub fn get_sources_config(&self) -> Vec<crate::agent_source::SourceInfo> {
        crate::agent_source::get_sources_config_local()
    }

    pub fn list_codex_profiles(&self) -> Vec<claw_fleet_core::codex_launch::CodexProfile> {
        claw_fleet_core::codex_launch::list_codex_profiles()
    }

    pub fn set_source_enabled(&self, name: &str, enabled: bool) -> Result<(), String> {
        crate::agent_source::set_source_enabled_local(name, enabled)
    }

    pub fn list_claude_binaries(&self) -> Vec<crate::claude_binary::ClaudeBinary> {
        crate::claude_binary::discover()
    }

    pub fn get_claude_binary_override(&self) -> Option<String> {
        crate::claude_binary::ClaudeBinaryConfig::load().override_path
    }

    pub fn set_claude_binary_override(&self, path: Option<String>) -> Result<(), String> {
        let cleaned = path.and_then(|p| {
            let trimmed = p.trim().to_string();
            if trimmed.is_empty() {
                None
            } else {
                Some(trimmed)
            }
        });
        let config = crate::claude_binary::ClaudeBinaryConfig {
            override_path: cleaned,
        };
        config.save()
    }

    pub fn get_audit_events(&self) -> crate::audit::AuditSummary {
        let all_sessions = self.sessions.lock().unwrap().clone();
        let active_ids: HashSet<String> = all_sessions
            .iter()
            .filter(|s| s.status != SessionStatus::Idle)
            .map(|s| s.id.clone())
            .collect();
        let sessions: Vec<_> = all_sessions
            .into_iter()
            .filter(|s| active_ids.contains(&s.id))
            .collect();
        let total = sessions.len();

        let mut cache = self.audit_cache.lock().unwrap();

        // Collect events from sessions that just went idle — persist them
        // before evicting from the cache.
        let evicted: Vec<crate::audit::AuditEvent> = cache
            .iter()
            .filter(|(id, _)| !active_ids.contains(id.as_str()))
            .flat_map(|(_, (_, events))| events.clone())
            .collect();
        cache.retain(|id, _| active_ids.contains(id));

        let mut history = self.audit_history.lock().unwrap();
        history.persist_evicted(evicted);

        // If a session became active again, remove it from history so we don't
        // double-count.  The live cache will re-scan the full file.
        history.remove_sessions(&active_ids);

        let mut all_events = Vec::new();

        // Include persisted historical events.
        all_events.extend_from_slice(history.events());
        drop(history);

        for session in &sessions {
            let path = &session.jsonl_path;
            let is_plain_path = !path.contains("://");

            if is_plain_path {
                // Incremental scan: only read bytes added since last scan.
                let file_size = fs::metadata(path).map(|m| m.len()).unwrap_or(0);
                let (prev_offset, prev_events) =
                    cache.get(&session.id).cloned().unwrap_or((0, Vec::new()));

                if file_size <= prev_offset {
                    // File unchanged (or truncated) — reuse cached events.
                    all_events.extend(prev_events);
                    continue;
                }

                // Read only the new bytes from prev_offset → EOF.
                let new_messages = match fs::File::open(path) {
                    Ok(mut file) => {
                        if file.seek(SeekFrom::Start(prev_offset)).is_err() {
                            all_events.extend(prev_events);
                            continue;
                        }
                        let mut buf = String::new();
                        if file.read_to_string(&mut buf).is_err() {
                            all_events.extend(prev_events);
                            continue;
                        }
                        buf.lines()
                            .filter(|l| !l.trim().is_empty())
                            .filter_map(|l| serde_json::from_str(l).ok())
                            .collect::<Vec<Value>>()
                    }
                    Err(_) => {
                        all_events.extend(prev_events);
                        continue;
                    }
                };

                let new_events = crate::audit::extract_audit_events(&new_messages, session);
                let mut combined = prev_events;
                combined.extend(new_events);
                cache.insert(session.id.clone(), (file_size, combined.clone()));
                all_events.extend(combined);
            } else {
                // URI-prefixed path (cursor://, etc.) — full re-read via source.
                let source = self.sources.iter().find(|s| {
                    let prefix = s.uri_prefix();
                    !prefix.is_empty() && path.starts_with(prefix)
                });
                if let Some(src) = source {
                    if let Ok(messages) = src.get_messages(path) {
                        let events = crate::audit::extract_audit_events(&messages, session);
                        all_events.extend(events);
                    }
                }
            }
        }

        all_events.sort_by(|a, b| b.timestamp.cmp(&a.timestamp));
        crate::audit::AuditSummary {
            events: all_events,
            total_sessions_scanned: total,
        }
    }

    pub fn get_audit_rules(&self) -> Vec<crate::audit::AuditRuleInfo> {
        crate::audit::get_all_rules()
    }

    pub fn set_audit_rule_enabled(&self, id: &str, enabled: bool) -> Result<(), String> {
        crate::audit::set_rule_enabled(id, enabled)
    }

    pub fn save_custom_audit_rule(&self, rule: crate::audit::AuditRuleInfo) -> Result<(), String> {
        crate::audit::save_custom_rule(rule)
    }

    pub fn delete_custom_audit_rule(&self, id: &str) -> Result<(), String> {
        crate::audit::delete_custom_rule(id)
    }

    pub fn suggest_audit_rules(
        &self,
        concern: &str,
        lang: &str,
    ) -> Result<Vec<crate::audit::SuggestedRule>, String> {
        let existing_tags: Vec<String> = crate::audit::get_all_rules()
            .iter()
            .map(|r| r.tag.clone())
            .collect();
        let prompt = crate::audit::build_suggest_rules_prompt(concern, lang, &existing_tags);

        let cfg = self.llm_config.lock().unwrap().clone();
        let response = crate::llm_provider::complete_routed(
            &cfg,
            crate::llm_provider::ModelSlot::Standard,
            &prompt,
            std::time::Duration::from_secs(120),
            crate::llm_usage::SCENARIO_AUDIT_RULES,
        )
        .ok_or_else(|| "LLM did not return a response".to_string())?;

        // Extract JSON array from the response (may have markdown fences).
        let json_str = response.trim();
        let json_str = json_str
            .strip_prefix("```json")
            .or_else(|| json_str.strip_prefix("```"))
            .unwrap_or(json_str);
        let json_str = json_str.strip_suffix("```").unwrap_or(json_str).trim();

        serde_json::from_str::<Vec<crate::audit::SuggestedRule>>(json_str)
            .map_err(|e| format!("Failed to parse LLM response: {e}"))
    }

    pub fn search_sessions(
        &self,
        query: &str,
        limit: usize,
    ) -> Vec<crate::search_index::SearchHit> {
        match self.search_index.lock() {
            Ok(idx) => {
                idx.index_deferred();
                idx.search(query, limit).unwrap_or_default()
            }
            Err(_) => vec![],
        }
    }

    pub fn get_daily_report(
        &self,
        date: &str,
    ) -> Result<Option<crate::daily_report::DailyReport>, String> {
        self.report_store.lock().unwrap().get_report(date)
    }

    pub fn list_daily_report_stats(
        &self,
        from: &str,
        to: &str,
    ) -> Vec<crate::daily_report::DailyReportStats> {
        self.report_store
            .lock()
            .unwrap()
            .list_stats(from, to)
            .unwrap_or_default()
    }

    pub fn generate_daily_report(
        &self,
        date: &str,
    ) -> Result<crate::daily_report::DailyReport, String> {
        // Try in-memory session cache first (covers last 7 days)
        let cached: Vec<SessionInfo> = {
            let all = self.sessions.lock().unwrap();
            all.iter()
                .filter(|s| crate::daily_report::session_overlaps_date(s, date))
                .cloned()
                .collect()
        };

        let sessions = if cached.is_empty() {
            // Fallback: scan from disk (for older dates / backfill)
            crate::daily_report::scan_sessions_for_date(date)
        } else {
            cached
        };

        if sessions.is_empty() {
            return Err(format!("No sessions found for {date}"));
        }

        let session_refs: Vec<&SessionInfo> = sessions.iter().collect();
        let tz = crate::daily_report::local_tz_tag(date);
        let report = crate::daily_report::generate_report_from_sessions(date, &tz, &session_refs);

        self.report_store
            .lock()
            .unwrap()
            .save_report(&report)
            .map_err(|e| format!("save report: {e}"))?;

        Ok(report)
    }

    pub fn generate_daily_report_lessons(
        &self,
        date: &str,
    ) -> Result<Vec<crate::daily_report::Lesson>, String> {
        let report = self
            .report_store
            .lock()
            .unwrap()
            .get_report(date)
            .map_err(|e| format!("load report: {e}"))?
            .ok_or_else(|| format!("No report found for {date}"))?;

        let lang = self.locale.lock().unwrap().clone();
        let cfg = self.llm_config.lock().unwrap().clone();
        let outcome = crate::daily_report::generate_lessons_routed(&cfg, &report, &lang)
            .ok_or_else(|| "Lessons generation failed".to_string())?;

        self.report_store
            .lock()
            .unwrap()
            .save_lessons_outcome(date, &outcome)
            .map_err(|e| format!("save lessons: {e}"))?;

        Ok(outcome.lessons)
    }

    pub fn append_lesson_to_claude_md(
        &self,
        lesson: &crate::daily_report::Lesson,
    ) -> Result<(), String> {
        crate::daily_report::append_lesson_to_claude_md(lesson)
    }

    pub fn get_daily_attention(&self, date: &str) -> claw_fleet_core::daily_report::DailyAttention {
        claw_fleet_core::daily_report::attention_for_date(date)
    }

    pub fn list_task_reviews(&self, date: &str) -> Vec<claw_fleet_core::task_review::TaskReview> {
        claw_fleet_core::daily_report::task_reviews_for_date(date)
    }

    pub fn list_managed_lessons(&self) -> Result<Vec<crate::lessons_store::ManagedLesson>, String> {
        Ok(crate::lessons_store::list_lessons())
    }

    pub fn remove_managed_lesson(&self, id: &str) -> Result<(), String> {
        crate::lessons_store::remove_lesson(id)
    }

    pub fn list_llm_providers(&self) -> Vec<crate::llm_provider::LlmProviderInfo> {
        crate::llm_provider::all_provider_infos()
    }

    pub fn get_llm_config(&self) -> crate::llm_provider::LlmConfig {
        self.llm_config.lock().unwrap().clone()
    }

    pub fn set_llm_config(&self, config: crate::llm_provider::LlmConfig) -> Result<(), String> {
        // Mirror into the process-wide slot so the mobile relay's
        // `guard_analyze` follows the same provider choice.
        config.save()?;
        crate::llm_provider::set_shared_config(config.clone());
        *self.llm_config.lock().unwrap() = config;
        Ok(())
    }

    pub fn list_fleet_llm_usage_daily(
        &self,
        from_ms: u64,
        to_ms: u64,
    ) -> Vec<crate::llm_usage::FleetLlmUsageDailyBucket> {
        crate::llm_usage::list_usage_daily_buckets(from_ms, to_ms)
    }

    pub fn usage_history(
        &self,
        from_ms: i64,
        to_ms: i64,
    ) -> Vec<crate::account::UsageHistoryPoint> {
        crate::account::load_usage_history(from_ms, to_ms)
    }

    pub fn codex_usage_history(
        &self,
        from_ms: i64,
        to_ms: i64,
    ) -> Vec<crate::codex_usage_history::CodexUsageHistoryPoint> {
        crate::codex_usage_history::load_codex_usage_history(from_ms, to_ms)
    }

    pub fn upload_attachment(
        &self,
        source_path: &std::path::Path,
        from_clipboard: bool,
    ) -> Result<String, String> {
        let abs = source_path.canonicalize().map_err(|e| e.to_string())?;
        let meta = std::fs::metadata(&abs).map_err(|e| e.to_string())?;
        if meta.len() > claw_fleet_core::ui_types::MAX_ATTACHMENT_BYTES {
            return Err(format!(
                "attachment too large: {} bytes (max {})",
                meta.len(),
                claw_fleet_core::ui_types::MAX_ATTACHMENT_BYTES
            ));
        }
        if !from_clipboard {
            // A file the user picked — the agent runs on this machine and the
            // path already means something. Hand it back untouched.
            return Ok(abs.to_string_lossy().into_owned());
        }
        // Pasted bytes, currently parked in $TMPDIR. Move them somewhere that
        // outlives the OS's temp reaper, since this path goes into the transcript.
        let name = abs
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "attachment.bin".to_string());
        let stored = claw_fleet_core::user_attachments::ingest(&abs, &name)?;
        Ok(stored.to_string_lossy().into_owned())
    }

    pub fn get_user_attachment(
        &self,
        key: &str,
        name: &str,
    ) -> Result<claw_fleet_core::mcp_ipc::DecisionAssetBytes, String> {
        claw_fleet_core::user_attachments::read_user_attachment(key, name)
    }

    pub fn get_mobile_relay_config(
        &self,
    ) -> Result<claw_fleet_core::mobile_relay::MobileRelayConfig, String> {
        Ok(claw_fleet_core::mobile_relay::load_config())
    }

    pub fn set_mobile_relay_config(
        &self,
        cfg: claw_fleet_core::mobile_relay::MobileRelayConfig,
    ) -> Result<claw_fleet_core::mobile_relay::MobileRelayConfig, String> {
        claw_fleet_core::mobile_relay::set_config_normalized(cfg)
    }

    pub fn rotate_mobile_relay_secret(
        &self,
    ) -> Result<claw_fleet_core::mobile_relay::MobileRelayConfig, String> {
        claw_fleet_core::mobile_relay::rotate_secret()
    }

    pub fn mobile_relay_status(
        &self,
    ) -> Result<claw_fleet_core::mobile_relay::MobileRelayStatus, String> {
        Ok(claw_fleet_core::mobile_relay::status())
    }

    pub fn mobile_relay_qr_svg(&self, lang: Option<&str>) -> Result<String, String> {
        claw_fleet_core::mobile_relay::qr_svg(lang)
    }

    pub fn mobile_relay_pairing_url(&self, lang: Option<&str>) -> Result<String, String> {
        claw_fleet_core::mobile_relay::pairing_url_text(lang)
    }
}

/// Fetch usage summaries from all available sources via trait dispatch.
/// All network I/O happens here, outside any Mutex guard.
pub fn fetch_usage_summaries_from_sources(
    sources: &[Box<dyn AgentSource>],
) -> Vec<crate::ui_types::SourceUsageSummary> {
    sources
        .iter()
        .filter(|s| s.is_available())
        .filter_map(|s| s.usage_summary())
        .collect()
}

// ── Waiting-input detection & outcome analysis ──────────────────────────────

/// Statuses that represent the agent actively working. A transition from any
/// of these into `WaitingInput` is a genuine "task completed" signal worth
/// notifying the user about.
///
/// Note: `Delegating` belongs here — a main session in `Delegating` is waiting
/// on its subagents and is genuinely busy. A `Delegating → WaitingInput`
/// transition (subagents finish, main session returns to prompt) must notify.
const BUSY_STATUSES: &[SessionStatus] = &[
    SessionStatus::Thinking,
    SessionStatus::Executing,
    SessionStatus::Streaming,
    SessionStatus::Processing,
    SessionStatus::Delegating,
    SessionStatus::Active,
];

/// Decide whether a status change should fire a "task completed" notification.
///
/// Requires a genuine busy→WaitingInput transition: the previous observation
/// must have been one of `BUSY_STATUSES`. This intentionally suppresses:
/// - Cold start (prev is None) — Fleet just saw this session for the first time.
/// - `--resume` of an old session (prev is None or Idle) — opening a past
///   session re-touches the JSONL and makes it look WaitingInput, but no task
///   was actually completed just now.
/// - WaitingInput → WaitingInput (already waiting, no new transition).
/// - A session whose process is still alive — it is parked on a decision card
///   or a permission prompt, which already notifies on its own. (A genuine
///   end-of-turn is a headless `-p` that exited.)
pub(crate) fn should_notify_waiting_transition(
    prev: Option<&SessionStatus>,
    current: &SessionStatus,
    proc_alive: bool,
) -> bool {
    if current != &SessionStatus::WaitingInput || proc_alive {
        return false;
    }
    match prev {
        Some(p) => BUSY_STATUSES.contains(p),
        None => false,
    }
}

fn detect_waiting_transitions(
    sessions: &Arc<Mutex<Vec<SessionInfo>>>,
    prev_statuses: &mut HashMap<String, SessionStatus>,
    analyzing: &Arc<Mutex<HashSet<String>>>,
    waiting_alerts: &Arc<Mutex<HashMap<String, WaitingAlert>>>,
    session_outcomes: &Arc<Mutex<HashMap<String, Vec<String>>>>,
    app: &AppHandle,
    locale: &Arc<Mutex<String>>,
    llm_config: &Arc<Mutex<crate::llm_provider::LlmConfig>>,
) {
    // What one round asks of the alerting below, worked out under the session
    // lock without cloning the list: this runs after every rescan round, and
    // copying ~1,500 rows to compare one status each was most of its cost.
    struct Notify {
        id: String,
        display_name: String,
        jsonl_path: String,
        last_text: String,
        agent_source: String,
        incognito: bool,
    }
    let mut notify: Vec<Notify> = Vec::new();
    let mut left_waiting: Vec<String> = Vec::new();
    let mut busy_again: Vec<String> = Vec::new();
    let mut waiting_ids: HashSet<String> = HashSet::new();
    {
        let current = sessions.lock().unwrap();
        let mut mains = 0usize;
        for sess in current.iter() {
            if sess.is_subagent {
                continue;
            }
            mains += 1;
            let prev = prev_statuses.get(&sess.id);
            let is_waiting = sess.status == SessionStatus::WaitingInput;
            let was_waiting = prev == Some(&SessionStatus::WaitingInput);
            let was_busy = prev.map_or(false, |p| BUSY_STATUSES.contains(p));
            if is_waiting {
                waiting_ids.insert(sess.id.clone());
            }
            // Session just transitioned from a busy state into WaitingInput →
            // run semantic analysis. Cold start / --resume (prev == None) is
            // deliberately suppressed by should_notify_waiting_transition.
            if should_notify_waiting_transition(prev, &sess.status, sess.proc_alive) {
                notify.push(Notify {
                    id: sess.id.clone(),
                    display_name: sess
                        .ai_title
                        .clone()
                        .unwrap_or_else(|| sess.workspace_name.clone()),
                    jsonl_path: sess.jsonl_path.clone(),
                    last_text: sess.last_message_preview.clone().unwrap_or_default(),
                    agent_source: sess.agent_source.clone(),
                    incognito: sess.incognito,
                });
            } else if !is_waiting && was_waiting {
                left_waiting.push(sess.id.clone());
            }
            // Session became busy again → clear stale outcome tags.
            if BUSY_STATUSES.contains(&sess.status) && !was_busy {
                busy_again.push(sess.id.clone());
            }
            if prev != Some(&sess.status) {
                prev_statuses.insert(sess.id.clone(), sess.status.clone());
            }
        }
        // Every current main is in `prev_statuses` now; anything beyond them is
        // a session that left the list.
        if prev_statuses.len() != mains {
            let ids: HashSet<&str> = current
                .iter()
                .filter(|s| !s.is_subagent)
                .map(|s| s.id.as_str())
                .collect();
            prev_statuses.retain(|id, _| ids.contains(id.as_str()));
        }
    }

    let mut alerts_changed = false;
    for id in &left_waiting {
        // Session left WaitingInput → clear alert.
        if waiting_alerts.lock().unwrap().remove(id).is_some() {
            alerts_changed = true;
        }
    }
    if !busy_again.is_empty() {
        let mut so = session_outcomes.lock().unwrap();
        for id in &busy_again {
            so.remove(id);
        }
    }

    for n in notify {
        {
            let mut guard = analyzing.lock().unwrap();
            if guard.contains(&n.id) {
                continue;
            }
            guard.insert(n.id.clone());
        }
        {
            let session_id = n.id;
            let display_name = n.display_name;
            let jsonl_path = n.jsonl_path;
            let last_text = n.last_text;
            let agent_source = n.agent_source;
            // An incognito session's text is never sent off for a summary;
            // its alert takes the generic fallback wording.
            let incognito = n.incognito;
            let wa = waiting_alerts.clone();
            let so = session_outcomes.clone();
            let an = analyzing.clone();
            let app_bg = app.clone();
            let lang = locale.lock().unwrap().clone();
            let title = get_user_title(&app_bg);
            let cfg = llm_config.lock().unwrap().clone();

            std::thread::spawn(move || {
                let analysis_text =
                    extract_last_assistant_text(&jsonl_path, 1000).unwrap_or(last_text);

                let result = (!incognito)
                    .then(|| {
                        crate::claude_analyze::analyze_session_outcome_routed(
                            &cfg,
                            &analysis_text,
                            &lang,
                            &session_id,
                            &title,
                        )
                    })
                    .flatten();
                an.lock().unwrap().remove(&session_id);

                // Always store outcome tags for the mascot.
                if let Some(ref result) = result {
                    so.lock()
                        .unwrap()
                        .insert(session_id.clone(), result.tags.clone());
                }

                let has_needs_input = result
                    .as_ref()
                    .map_or(false, |r| r.tags.contains(&"needs_input".to_string()));
                let mode = get_notification_mode(&app_bg);

                // Decide whether to create an in-app alert and/or OS notification.
                let should_alert = mode == "all" || has_needs_input;
                let should_os_notify = mode != "none" && (mode == "all" || has_needs_input);

                if should_alert {
                    let summary = result
                        .as_ref()
                        .and_then(|r| r.summary.clone())
                        .unwrap_or_else(|| {
                            fallback_summary_for_tags(
                                result.as_ref().map(|r| r.tags.as_slice()).unwrap_or(&[]),
                            )
                        });
                    let alert = WaitingAlert {
                        session_id: session_id.clone(),
                        workspace_name: display_name.clone(),
                        summary: summary.clone(),
                        detected_at_ms: SystemTime::now()
                            .duration_since(UNIX_EPOCH)
                            .unwrap_or_default()
                            .as_millis() as u64,
                        jsonl_path: jsonl_path.clone(),
                        source: agent_source.clone(),
                    };
                    wa.lock().unwrap().insert(session_id, alert);
                    let alerts: Vec<WaitingAlert> = wa.lock().unwrap().values().cloned().collect();
                    let _ = app_bg.emit("waiting-alerts-updated", &alerts);
                    if should_os_notify {
                        send_os_notification(&app_bg, &display_name, &summary);
                    }

                    // Play TTS from backend (blocks until done).
                    // Claude Code sessions route their wait-for-input through
                    // the AskUserQuestion → DecisionPanel bridge, which owns
                    // audio playback there. Suppress the waitalert TTS for
                    // those to avoid double-announcements.
                    if agent_source != "claude-code" {
                        crate::play_tts_for_notification(&app_bg, &summary);
                    }
                }
            });
        }
    }

    {
        // Prune alerts for sessions that no longer exist or left WaitingInput.
        let mut wa = waiting_alerts.lock().unwrap();
        let before = wa.len();
        wa.retain(|id, _| waiting_ids.contains(id));
        if wa.len() != before {
            alerts_changed = true;
        }
    }

    if alerts_changed {
        let alerts: Vec<WaitingAlert> = waiting_alerts.lock().unwrap().values().cloned().collect();
        let _ = app.emit("waiting-alerts-updated", &alerts);
    }
}

fn extract_last_assistant_text(jsonl_path: &str, max_chars: usize) -> Option<String> {
    let content = claw_fleet_core::bom::read_to_string_no_bom(jsonl_path).ok()?;
    let lines: Vec<&str> = content.lines().rev().take(100).collect();

    for line in &lines {
        let msg: Value = serde_json::from_str(line).ok()?;
        if msg.get("type").and_then(|t| t.as_str()) != Some("assistant") {
            continue;
        }
        let content = msg.get("message")?.get("content")?.as_array()?;
        for block in content.iter().rev() {
            if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                    let preview: String = text
                        .chars()
                        .rev()
                        .take(max_chars)
                        .collect::<String>()
                        .chars()
                        .rev()
                        .collect();
                    return Some(preview);
                }
            }
        }
    }
    None
}

/// Produce a short fallback summary based on outcome tags when the LLM did not
/// return a SUMMARY field.
pub(crate) fn fallback_summary_for_tags(tags: &[String]) -> String {
    let first = tags.first().map(|s| s.as_str()).unwrap_or("reporting");
    match first {
        "needs_input" => "Waiting for input".to_string(),
        "bug_fixed" => "Bug fixed".to_string(),
        "feature_added" => "Feature added".to_string(),
        "stuck" => "Agent is stuck".to_string(),
        "apologizing" => "Agent ran into an issue".to_string(),
        "show_off" => "Task completed".to_string(),
        "concerned" => "Potential issues detected".to_string(),
        "confused" => "Agent is confused".to_string(),
        "celebrating" => "Task completed successfully".to_string(),
        "quick_fix" => "Quick fix applied".to_string(),
        "overwhelmed" => "Extensive changes made".to_string(),
        "scheming" => "Planning next steps".to_string(),
        "reporting" => "Status update".to_string(),
        _ => "Status update".to_string(),
    }
}

/// Read the current notification mode from AppState ("all" | "user_action" | "none").
pub(crate) fn get_notification_mode(app: &AppHandle) -> String {
    use tauri::Manager;
    app.try_state::<crate::AppState>()
        .map(|s| s.notification_mode.lock().unwrap().clone())
        .unwrap_or_else(|| "user_action".to_string())
}

/// Read the current user title from AppState (empty string = default "Boss").
pub(crate) fn get_user_title(app: &AppHandle) -> String {
    use tauri::Manager;
    app.try_state::<crate::AppState>()
        .map(|s| s.user_title.lock().unwrap().clone())
        .unwrap_or_default()
}

pub(crate) fn send_os_notification(app: &AppHandle, title: &str, body: &str) {
    use tauri_plugin_notification::NotificationExt;
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        log_debug(&format!("[notify] tauri notification failed: {e}"));
    } else {
        log_debug("[notify] tauri notification sent");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui_types::{SourceUsageSummary, UsageBar};
    use serde_json::json;
    use std::path::PathBuf;

    // Reproduces the local watcher path (emit_tail_lines' file read + offset
    // advance) on a REAL file across a two-stage write: a resumed turn's write
    // burst is caught mid-flush, so the first read sees a complete line plus a
    // half-written record; the rest lands on the next read. The half-written
    // record — the resumed turn's first block — must survive exactly once.
    //
    // Drives the real production reader: `emit_tail_lines` now routes through
    // `AgentSource::tail_incremental`, and Claude uses its default (byte-offset)
    // impl — so exercising `ClaudeCodeSource::tail_incremental` mirrors the
    // watcher's Claude path exactly.
    #[test]
    fn resumed_turn_first_block_survives_midflush_watch() {
        use claw_fleet_core::agent_source::AgentSource;
        use claw_fleet_core::claude_source::ClaudeCodeSource;
        use std::io::Write as _;
        let source = ClaudeCodeSource::new();
        let path = std::env::temp_dir().join(format!(
            "fleet-emit-tail-repro-{}-{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));

        // Stage 0: the watch starts at the end of the already-complete transcript.
        let base = "{\"type\":\"user\",\"i\":0}\n";
        fs::write(&path, base.as_bytes()).unwrap();
        let mut offset = base.len() as u64;

        let path_str = path.to_string_lossy().into_owned();
        let mut seen: Vec<Value> = Vec::new();
        let pump = |offset: &mut u64, seen: &mut Vec<Value>| {
            if let Ok((lines, new_off)) = source.tail_incremental(&path_str, *offset) {
                seen.extend(lines);
                *offset = new_off; // exactly what emit_tail_lines saves to the guard
            }
        };

        // Stage 1: user prompt fully flushed; assistant's first block half-written.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"type\":\"user\",\"i\":1}\n{\"type\":\"assistant\",\"blo")
                .unwrap();
            f.flush().unwrap();
        }
        pump(&mut offset, &mut seen);

        // Stage 2: the rest of that block plus a following record land.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"ck\":\"first\"}\n{\"type\":\"assistant\",\"i\":3}\n")
                .unwrap();
            f.flush().unwrap();
        }
        pump(&mut offset, &mut seen);

        fs::remove_file(&path).ok();

        let first_seen = seen
            .iter()
            .filter(|v| v.get("block").and_then(|b| b.as_str()) == Some("first"))
            .count();
        assert_eq!(
            first_seen, 1,
            "resumed turn's first block must be emitted exactly once, got {seen:?}"
        );
        // Sanity: the trailing record after it also arrives.
        assert!(
            seen.iter()
                .any(|v| v.get("i").and_then(|i| i.as_i64()) == Some(3)),
            "record following the recovered block must also arrive, got {seen:?}"
        );
    }

    /// The contract `Backend::get_messages_since` is built on: take the cursor
    /// at EOF, and a later read from it returns exactly what was appended in
    /// between — no re-read of the history, nothing skipped.
    ///
    /// This is the whole point of the incremental follow. The window path it
    /// replaces re-read every fetched record on every 1.5s tick, which on a
    /// 4513-record transcript cost 1-3s per poll against a 1.5s interval.
    #[test]
    fn cursor_then_read_returns_only_what_was_appended() {
        use claw_fleet_core::agent_source::AgentSource;
        use claw_fleet_core::claude_source::ClaudeCodeSource;
        use std::io::Write as _;
        let source = ClaudeCodeSource::new();
        let path = std::env::temp_dir().join(format!(
            "fleet-since-cursor-{}-{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));

        // A transcript with history the follower must NOT be handed again.
        let history: String = (0..200)
            .map(|i| format!("{{\"type\":\"user\",\"i\":{i}}}\n"))
            .collect();
        fs::write(&path, history.as_bytes()).unwrap();
        let path_str = path.to_string_lossy().into_owned();

        // The cursor, taken the way `get_messages_since(_, None)` takes it.
        let cursor = source
            .resolve_file_path(&path_str)
            .and_then(|p| fs::metadata(p).ok())
            .map(|m| m.len())
            .unwrap_or(0);
        assert_eq!(cursor, history.len() as u64, "cursor must sit at EOF");

        // Nothing appended yet: a read from the cursor returns nothing at all.
        let (idle, off_idle) = source.tail_incremental(&path_str, cursor).unwrap();
        assert!(
            idle.is_empty(),
            "idle poll must return nothing, got {idle:?}"
        );
        assert_eq!(off_idle, cursor, "an idle poll must not move the cursor");

        // Two records land.
        {
            let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
            f.write_all(b"{\"type\":\"assistant\",\"i\":200}\n{\"type\":\"user\",\"i\":201}\n")
                .unwrap();
            f.flush().unwrap();
        }
        let (fresh, off_fresh) = source.tail_incremental(&path_str, cursor).unwrap();
        assert_eq!(fresh.len(), 2, "only the appended records, got {fresh:?}");
        assert_eq!(fresh[0]["i"], json!(200));
        assert_eq!(fresh[1]["i"], json!(201));
        assert!(
            off_fresh > cursor,
            "the cursor must advance past what was read"
        );

        // And the follower stays caught up rather than re-reading.
        let (again, _) = source.tail_incremental(&path_str, off_fresh).unwrap();
        assert!(
            again.is_empty(),
            "a caught-up poll must return nothing, got {again:?}"
        );

        fs::remove_file(&path).ok();
    }

    #[test]
    fn live_tail_image_result_uses_transport_trimming_contract() {
        let path = std::env::temp_dir().join(format!(
            "fleet-live-tail-image-{}-{}.jsonl",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let tool_use_id = "toolu_live_image";
        let line = json!({
            "type": "user",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": tool_use_id,
                    "content": [{
                        "type": "image",
                        "source": {
                            "type": "base64",
                            "media_type": "image/png",
                            "data": "A".repeat(8_192)
                        }
                    }]
                }]
            }
        });
        let encoded = format!("{line}\n");
        fs::write(&path, encoded.as_bytes()).unwrap();

        // Mirror `emit_tail_lines` exactly: source-aware incremental read, then
        // the shared transport trim it applies before emitting to the webview.
        use claw_fleet_core::agent_source::AgentSource;
        use claw_fleet_core::claude_source::ClaudeCodeSource;
        let source = ClaudeCodeSource::new();
        let path_str = path.to_string_lossy().into_owned();
        let (mut lines, offset) = source
            .tail_incremental(&path_str, 0)
            .expect("one complete line");
        claw_fleet_core::message_trim::trim_messages_for_transport(&mut lines);
        fs::remove_file(&path).ok();

        assert_eq!(offset, encoded.len() as u64);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0]["_fleetTruncated"], true);
        assert_eq!(
            lines[0]["message"]["content"][0]["tool_use_id"],
            tool_use_id
        );
        let data = lines[0]["message"]["content"][0]["content"][0]["source"]["data"]
            .as_str()
            .expect("trimmed base64 preview");
        assert!(data.len() < 8_192);
        assert!(data.contains("Fleet truncated"));
    }

    fn mk_session(id: &str, source: &str) -> crate::session::SessionInfo {
        use crate::session::{SessionInfo, SessionStatus};
        SessionInfo {
            id: id.into(),
            workspace_path: "/tmp/test".into(),
            workspace_name: "test".into(),
            entrypoint: None,
            incognito: false,
            is_subagent: false,
            parent_session_id: None,
            agent_type: None,
            agent_description: None,
            slug: None,
            ai_title: None,
            status: SessionStatus::Idle,
            current_tool: None,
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
            pending_messages: Vec::new(),
            last_skill: None,
            context_percent: None,
            agent_source: source.into(),
            fleet_spawned: false,
            last_outcome: None,
            rate_limit: None,
            todos: None,
            background_tasks: Vec::new(),
            watches: Vec::new(),
            waited_by: Vec::new(),
            remote_disconnect: None,
            mirror_write: None,
            out_of_credits: None,
            task_id: None,
            parent_task_id: None,
            task_summary: None,
            task_plan: None,
            handoff: None,
            user_mark: None,
            task_outcome: None,
            title_override: None,
            compact_count: 0,
            compact_pre_tokens: 0,
            compact_post_tokens: 0,
            compact_cost_usd: 0.0,
        }
    }

    /// The launchpad's mark filter reads `user_mark` off the sessions the
    /// scanner emits. It is stamped by a scan-time enricher, and the
    /// *incremental* rescan (the hot path behind every file event) used to run
    /// only the handoff enricher — so a freshly-scanned session came back with
    /// the field cleared and the segment counts never moved off "all pending".
    #[test]
    fn incremental_rescan_stamps_mark_state() {
        use claw_fleet_core::session_mark::SessionMark;

        let _lock = claw_fleet_core::paths::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        // The human marked this session done — that lives on disk.
        claw_fleet_core::session_mark::set_mark("sess-1", "/tmp/test", Some(SessionMark::Done))
            .unwrap();

        // A file event marks the source dirty, so its sessions get re-scanned
        // fresh off the jsonl — i.e. with `user_mark` unset.
        let sources: Vec<Box<dyn AgentSource>> = vec![Box::new(MockSource {
            sessions: vec![mk_session("sess-1", "claude-code")],
            ..MockSource::new("claude-code", "claude", "")
        })];
        let out = build_incremental_sessions(&sources, &[], &HashSet::from([0]), 0);

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }

        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].user_mark,
            Some(SessionMark::Done),
            "incremental rescan dropped the on-disk done mark",
        );
    }

    /// A polling source's status is a roster answer, not a file mtime — so the
    /// retain branch must not age it out. dsh is the only `WatchStrategy::Poll`
    /// source: `session/list` hands over a `running` bit (→ `Active`) while
    /// `last_activity_ms` is dsh's `updatedAt`, which sits still for minutes
    /// during one long turn. Every filesystem-watcher tick leaves dsh clean, so
    /// the retained row got `Active && age >= 30s ⇒ Idle` — and the 3s dsh poll
    /// tick then rescanned it back to `Active`. The two writers alternating on
    /// the same list is what made the launchpad's run dot blink green / gone /
    /// green every couple of seconds (dsh also carries no `proc_alive`, so the
    /// frontend's quiet-alive latch could not hold a faded green either).
    #[test]
    fn incremental_rescan_keeps_polling_source_status() {
        let _lock = claw_fleet_core::paths::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        // A dsh session the last poll reported as running, whose `updatedAt`
        // is six minutes stale (one long turn in flight).
        let mut dsh_sess = mk_session("dsh-1", "dsh");
        dsh_sess.status = SessionStatus::Active;
        dsh_sess.last_activity_ms = 0;
        let now_ms = 6 * 60 * 1000;

        // The tick is driven by a filesystem event, so only the fs source is
        // dirty; dsh is retained.
        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockSource {
                watch_fs: true,
                ..MockSource::new("claude-code", "claude", "")
            }),
            Box::new(MockSource {
                sessions: vec![dsh_sess.clone()],
                ..MockSource::new("dsh", "dsh", "dsh://")
            }),
        ];
        let out = build_incremental_sessions(&sources, &[dsh_sess], &HashSet::from([0]), now_ms);

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }

        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].status,
            SessionStatus::Active,
            "a polling source's status must survive the retain branch — aging it \
             out here fights the poll tick and blinks the run dot",
        );
    }

    /// A subagent parked in one long tool call must survive the retain branch.
    ///
    /// The claude-code scan holds such a subagent at Executing past the 60s
    /// window (`apply_subagent_tool_liveness`: the parent's process is alive and
    /// the `tool_use` has no result yet). But every dsh poll tick (3s) leaves
    /// claude-code clean, and the retain branch re-ran only `age_out_status` —
    /// which demoted it to Idle, so the task rail's subagent card vanished, then
    /// came back on the next claude-code file event, then vanished again.
    #[test]
    fn incremental_rescan_keeps_subagent_in_long_tool_call() {
        let _lock = claw_fleet_core::paths::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        // As the last claude-code scan left it: two minutes into a Bash call,
        // its parent's process alive (the subagent row carries the parent's pid).
        let mut sub = mk_session("agent-1", "claude-code");
        sub.is_subagent = true;
        sub.parent_session_id = Some("parent-1".into());
        sub.status = SessionStatus::Executing;
        sub.pending_tool_batch = true;
        sub.pid = Some(4242);
        sub.last_activity_ms = 0;
        let now_ms = 2 * 60 * 1000;

        // The same subagent after its parent's process has gone away.
        let mut orphan = sub.clone();
        orphan.id = "agent-2".into();
        orphan.jsonl_path = "/tmp/agent-2.jsonl".into();
        orphan.pid = None;

        // A dsh poll tick: only dsh is dirty, claude-code rows are retained.
        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockSource {
                watch_fs: true,
                ..MockSource::new("claude-code", "claude", "")
            }),
            Box::new(MockSource::new("dsh", "dsh", "dsh://")),
        ];
        let out = build_incremental_sessions(&sources, &[sub, orphan], &HashSet::from([1]), now_ms);

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }

        let status_of = |id: &str| out.iter().find(|s| s.id == id).map(|s| s.status.clone());
        assert_eq!(
            status_of("agent-1"),
            Some(SessionStatus::Executing),
            "a subagent mid tool call was aged out by another source's tick — \
             the rail card blinks out until the next claude-code rescan",
        );
        assert_eq!(
            status_of("agent-2"),
            Some(SessionStatus::Idle),
            "without a live parent the age-out must still apply",
        );
    }

    /// A Fleet-spawned main session parked in one long tool call must survive
    /// the retain branch, the main-session counterpart of the subagent case.
    ///
    /// Observed 2026-10-26: a handoff session blocked in `fleet__job wait`
    /// alternated between "Running tools…" and nothing in the detail pane, its
    /// stop button flipping with it, while `fleet agents` read Executing
    /// throughout.
    #[test]
    fn incremental_rescan_keeps_live_main_session_in_long_tool_call() {
        let _lock = claw_fleet_core::paths::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        // As the last claude-code scan left it: two minutes into a tool call,
        // its own process alive.
        let mut live = mk_session("main-1", "claude-code");
        live.entrypoint = Some(claw_fleet_core::handoff::HANDOFF_ENTRYPOINT.into());
        live.status = SessionStatus::Executing;
        live.pending_tool_batch = true;
        live.proc_alive = true;
        live.pid = Some(4242);
        live.last_activity_ms = 0;
        let now_ms = 2 * 60 * 1000;

        // The same session after its process has gone away.
        let mut dead = live.clone();
        dead.id = "main-2".into();
        dead.jsonl_path = "/tmp/main-2.jsonl".into();
        dead.proc_alive = false;
        dead.pid = None;

        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockSource {
                watch_fs: true,
                ..MockSource::new("claude-code", "claude", "")
            }),
            Box::new(MockSource::new("dsh", "dsh", "dsh://")),
        ];
        let out = build_incremental_sessions(&sources, &[live, dead], &HashSet::from([1]), now_ms);

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }

        let status_of = |id: &str| out.iter().find(|s| s.id == id).map(|s| s.status.clone());
        assert_eq!(
            status_of("main-1"),
            Some(SessionStatus::Executing),
            "a live session mid tool call was aged out by another source's tick",
        );
        assert_eq!(
            status_of("main-2"),
            Some(SessionStatus::Idle),
            "without a live process the age-out must still apply",
        );
    }

    /// A slow rescan must not roll back what another thread committed while it
    /// was scanning.
    ///
    /// Every source's sessions live in one shared `Vec`, and every rescan writes
    /// the whole thing — the clean sources' rows included. The old code built
    /// that write-back from a copy of the list taken *before* the scan, so a dsh
    /// poll tick (the only `WatchStrategy::Poll` source, 3s interval, 5–9s per
    /// tick on a busy box) republished claude-code rows as they were 5s earlier.
    /// A session spawned inside that window was erased from the launchpad and
    /// its open detail pane fell back to "session not found", until the next
    /// fs-watch rescan brought it back 5–10s later (Boss, 2026-09-10).
    #[test]
    fn slow_rescan_does_not_revert_a_session_added_mid_scan() {
        let _lock = claw_fleet_core::paths::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        let dsh_sess = mk_session("dsh-1", "dsh");
        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockSource {
                watch_fs: true,
                ..MockSource::new("claude-code", "claude", "")
            }),
            Box::new(MockSource {
                sessions: vec![dsh_sess.clone()],
                ..MockSource::new("dsh", "dsh", "dsh://")
            }),
        ];

        // The shared list as the dsh tick starts: one existing claude session.
        let sessions: Arc<Mutex<Vec<SessionInfo>>> =
            Arc::new(Mutex::new(vec![mk_session("claude-old", "claude-code")]));

        // What the old code captured here, before scanning.
        let pre_scan_snapshot = sessions.lock().unwrap().clone();

        // The dsh tick scans (slow, no lock held) …
        let dirty = HashSet::from([1]);
        let scanned = scan_dirty_sources(&sources, &dirty);

        // … and meanwhile the fs-watch thread commits a freshly-spawned session.
        sessions
            .lock()
            .unwrap()
            .push(mk_session("claude-new", "claude-code"));

        // Only now does the dsh tick publish its result.
        let out = commit_rescan(
            &sources,
            &sessions,
            scanned.clone(),
            &dirty,
            &HashMap::new(),
        );

        // The shape the old code produced, kept here so this test provably
        // covers the defect rather than merely passing: merging against the
        // pre-scan copy is what dropped the new session.
        let old_shape =
            merge_incremental_sessions(&sources, &pre_scan_snapshot, scanned, &dirty, 0);

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }

        let ids: Vec<&str> = out.iter().map(|s| s.id.as_str()).collect();
        assert!(
            ids.contains(&"claude-new"),
            "a session committed during the scan was rolled back by the write-back \
             (ids: {ids:?}) — this is the 找不到这个会话 blink",
        );
        assert!(
            ids.contains(&"claude-old"),
            "existing clean-source rows must survive"
        );
        assert!(
            ids.contains(&"dsh-1"),
            "the dirty source's fresh rows must be spliced in"
        );
        assert_eq!(
            sessions.lock().unwrap().len(),
            out.len(),
            "the stored list and the emitted list must agree",
        );
        assert!(
            !old_shape.iter().any(|s| s.id == "claude-new"),
            "the pre-scan-snapshot merge is supposed to lose the new session — if \
             it no longer does, this test has stopped covering the defect",
        );
    }

    /// Filesystem sources keep the age-out: their status is derived from the
    /// transcript's own mtime, so a retained row whose file stopped moving
    /// genuinely has gone idle.
    #[test]
    fn incremental_rescan_still_ages_out_filesystem_source() {
        let _lock = claw_fleet_core::paths::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        let mut sess = mk_session("claude-1", "claude-code");
        sess.status = SessionStatus::Active;
        sess.last_activity_ms = 0;

        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockSource {
                watch_fs: true,
                ..MockSource::new("claude-code", "claude", "")
            }),
            Box::new(MockSource::new("dsh", "dsh", "dsh://")),
        ];
        // dsh is the dirty one this tick, so the claude session is retained.
        let out = build_incremental_sessions(&sources, &[sess], &HashSet::from([1]), 60 * 1000);

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }

        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0].status,
            SessionStatus::Idle,
            "a retained filesystem-source session must still age out",
        );
    }

    /// Minimal mock for local_backend tests (duplicated to avoid cross-module test deps).
    struct MockSource {
        name: &'static str,
        api_name: &'static str,
        prefix: &'static str,
        available: bool,
        account: Result<serde_json::Value, String>,
        usage: Result<serde_json::Value, String>,
        summary: Option<SourceUsageSummary>,
        sessions: Vec<crate::session::SessionInfo>,
        /// When true, report `WatchStrategy::Filesystem` (like Codex/Claude).
        watch_fs: bool,
        /// When set, `resolve_file_path` maps any URI to this real path
        /// (mimics Codex's `codex://…` → rollout-file resolution).
        resolve_target: Option<PathBuf>,
    }

    impl MockSource {
        fn new(name: &'static str, api_name: &'static str, prefix: &'static str) -> Self {
            Self {
                name,
                api_name,
                prefix,
                available: true,
                account: Err("n/a".into()),
                usage: Err("n/a".into()),
                summary: None,
                sessions: vec![],
                watch_fs: false,
                resolve_target: None,
            }
        }
    }

    impl AgentSource for MockSource {
        fn name(&self) -> &'static str {
            self.name
        }
        fn api_name(&self) -> &'static str {
            self.api_name
        }
        fn uri_prefix(&self) -> &'static str {
            self.prefix
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn scan_sessions(&self) -> Vec<crate::session::SessionInfo> {
            self.sessions.clone()
        }
        fn get_messages(&self, _: &str) -> Result<Vec<serde_json::Value>, String> {
            Ok(vec![])
        }
        fn watch_strategy(&self) -> WatchStrategy {
            if self.watch_fs {
                WatchStrategy::Filesystem
            } else {
                WatchStrategy::Poll(Duration::from_secs(5))
            }
        }
        fn resolve_file_path(&self, path: &str) -> Option<PathBuf> {
            match &self.resolve_target {
                Some(p) => Some(p.clone()),
                None => Some(PathBuf::from(path)),
            }
        }
        fn fetch_account(&self) -> Result<serde_json::Value, String> {
            self.account.clone()
        }
        fn fetch_usage(&self) -> Result<serde_json::Value, String> {
            self.usage.clone()
        }
        fn usage_summary(&self) -> Option<SourceUsageSummary> {
            self.summary.clone()
        }
    }

    /// Codex sessions store a `codex://…` URI as `jsonl_path` and report
    /// `WatchStrategy::Filesystem`. `start_watch` must resolve that URI to the
    /// real rollout file before `stat`ing it — otherwise `std::fs::metadata`
    /// fails on the URI, `start_watching_session` rejects, and the desktop
    /// detail view's `store.open()` hangs forever on "loading..." (isLoading never
    /// cleared). The stored watch path must also be the real path so the fs
    /// watcher's tail matches against real filesystem-event paths.
    #[test]
    fn watch_start_target_resolves_uri_before_stat() {
        let tmp = tempfile::tempdir().unwrap();
        let real = tmp.path().join("rollout-abc.jsonl");
        std::fs::write(&real, b"{}\n{}\n").unwrap(); // 6 bytes

        let sources: Vec<Box<dyn AgentSource>> = vec![Box::new(MockSource {
            watch_fs: true,
            resolve_target: Some(real.clone()),
            ..MockSource::new("codex", "codex", "codex://")
        })];

        let out = watch_start_target(&sources, "codex://2026/07/16/rollout-abc.jsonl")
            .expect("codex-like filesystem source must resolve, not error on the URI");
        let (real_path, size) =
            out.expect("filesystem source should yield a tail target, not None");
        assert_eq!(
            real_path,
            real.to_string_lossy(),
            "must store the resolved real path"
        );
        assert_eq!(size, 6, "size must be read from the resolved file");
    }

    /// Polling sources have no on-disk file to tail; `start_watch` stores the
    /// raw path with offset 0 and does not stat anything.
    #[test]
    fn watch_start_target_none_for_polling_source() {
        let sources: Vec<Box<dyn AgentSource>> = vec![Box::new(MockSource {
            watch_fs: false,
            ..MockSource::new("poll", "poll", "poll://")
        })];
        let out = watch_start_target(&sources, "poll://whatever").unwrap();
        assert!(
            out.is_none(),
            "polling source must not produce a filesystem tail target"
        );
    }

    #[test]
    fn fetch_usage_summaries_from_sources_collects_available_only() {
        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockSource {
                summary: Some(SourceUsageSummary {
                    source: "a".into(),
                    plan: Some("pro".into()),
                    bars: vec![UsageBar {
                        label: "5h".into(),
                        utilization: 0.3,
                        resets_at: None,
                    }],
                    balances: vec![],
                    usage_source: None,
                    email: None,
                }),
                ..MockSource::new("a", "a", "a://")
            }),
            Box::new(MockSource {
                available: false,
                summary: Some(SourceUsageSummary {
                    source: "b".into(),
                    plan: None,
                    bars: vec![],
                    balances: vec![],
                    usage_source: None,
                    email: None,
                }),
                ..MockSource::new("b", "b", "b://")
            }),
            Box::new(MockSource::new("c", "c", "c://")), // no summary
        ];

        let result = fetch_usage_summaries_from_sources(&sources);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].source, "a");
        assert_eq!(result[0].bars.len(), 1);
        assert!((result[0].bars[0].utilization - 0.3).abs() < f64::EPSILON);
    }

    #[test]
    fn fetch_usage_summaries_empty_sources() {
        let sources: Vec<Box<dyn AgentSource>> = vec![];
        let result = fetch_usage_summaries_from_sources(&sources);
        assert!(result.is_empty());
    }

    #[test]
    fn find_source_by_api_name_delegates_account_and_usage() {
        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockSource {
                account: Ok(json!({"plan": "max5x"})),
                usage: Ok(json!({"used": 42})),
                ..MockSource::new("claude-code", "claude", "")
            }),
            Box::new(MockSource {
                account: Ok(json!({"email": "u@example.com"})),
                usage: Ok(json!({"requests": 100})),
                ..MockSource::new("codex", "codex", "codex://")
            }),
        ];

        // Simulate what LocalBackend::source_account does
        let s = crate::agent_source::find_source_by_api_name(&sources, "claude").unwrap();
        assert_eq!(s.fetch_account().unwrap()["plan"], "max5x");

        let s = crate::agent_source::find_source_by_api_name(&sources, "codex").unwrap();
        assert_eq!(s.fetch_usage().unwrap()["requests"], 100);

        // Unknown source
        assert!(crate::agent_source::find_source_by_api_name(&sources, "unknown").is_none());
    }

    // ── should_notify_waiting_transition ───────────────────────────────────

    use SessionStatus::*;

    #[test]
    fn notify_busy_to_waiting_fires_for_all_busy_statuses() {
        // Canonical "task just completed" transitions — all must notify.
        for busy in &[
            Thinking, Executing, Streaming, Processing, Delegating, Active,
        ] {
            assert!(
                should_notify_waiting_transition(Some(busy), &WaitingInput, false),
                "{:?} → WaitingInput should notify",
                busy
            );
        }
    }

    #[test]
    fn notify_cold_start_waiting_does_not_fire() {
        // Fleet just started / session was previously absent. We have no
        // evidence the agent was busy, so we must NOT claim "task completed".
        assert!(!should_notify_waiting_transition(
            None,
            &WaitingInput,
            false
        ));
    }

    #[test]
    fn notify_resume_from_idle_does_not_fire() {
        // `--resume` of a session that had aged out to Idle: opening it can
        // re-touch the JSONL and flip it to WaitingInput, but no task was
        // actually completed right now — suppress the notification.
        assert!(!should_notify_waiting_transition(
            Some(&Idle),
            &WaitingInput,
            false
        ));
    }

    #[test]
    fn notify_waiting_to_waiting_does_not_fire() {
        // Already in WaitingInput — the user hasn't done anything new.
        assert!(!should_notify_waiting_transition(
            Some(&WaitingInput),
            &WaitingInput,
            false
        ));
    }

    #[test]
    fn notify_non_waiting_target_never_fires() {
        // Only transitions *to* WaitingInput are notification triggers.
        for target in &[
            Thinking, Executing, Streaming, Processing, Delegating, Active, Idle,
        ] {
            assert!(
                !should_notify_waiting_transition(Some(&Streaming), target, false),
                "Streaming → {:?} should not notify",
                target
            );
            assert!(
                !should_notify_waiting_transition(None, target, false),
                "None → {:?} should not notify",
                target
            );
        }
    }

    #[test]
    fn notify_skips_a_session_whose_process_is_still_alive() {
        // A live process at WaitingInput is parked on a decision card or a
        // permission prompt, not finished: the card raises its own notification,
        // and the analysis this would kick off costs an LLM call per card.
        assert!(!should_notify_waiting_transition(
            Some(&Executing),
            &WaitingInput,
            true
        ));
        assert!(should_notify_waiting_transition(
            Some(&Executing),
            &WaitingInput,
            false
        ));
    }

    // ── ScanGate ────────────────────────────────────────────────────────────

    #[test]
    fn scan_gate_blocks_second_entrant_until_first_drops() {
        let gate = ScanGate::new();
        let first = gate.try_enter().expect("first try_enter must succeed");
        assert!(
            gate.try_enter().is_none(),
            "second try_enter must fail while first guard is held"
        );
        drop(first);
        assert!(
            gate.try_enter().is_some(),
            "try_enter must succeed once the prior guard drops"
        );
    }

    #[test]
    fn scan_gate_never_admits_two_at_once_under_contention() {
        // Mimics the Windows pathology: many threads racing into the gate
        // while one is already holding it. The contract is "at any instant
        // ≤ 1 guard exists". We track concurrent guard count and assert
        // it never exceeds 1 across all racing threads.
        use std::sync::atomic::AtomicUsize;
        let gate = Arc::new(ScanGate::new());
        let concurrent = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let mut handles = Vec::new();
        for _ in 0..32 {
            let g = gate.clone();
            let c = concurrent.clone();
            let p = peak.clone();
            handles.push(std::thread::spawn(move || {
                if let Some(_slot) = g.try_enter() {
                    let now = c.fetch_add(1, Ordering::SeqCst) + 1;
                    p.fetch_max(now, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(20));
                    c.fetch_sub(1, Ordering::SeqCst);
                }
            }));
        }
        for h in handles {
            h.join().unwrap();
        }
        assert_eq!(
            peak.load(Ordering::SeqCst),
            1,
            "gate let two scans run at once"
        );
        assert!(
            gate.try_enter().is_some(),
            "gate must be free after all contenders exit"
        );
    }

    /// A rescan round before the initial scan commits would publish a list
    /// holding only the sources it scanned (Claude alone on the watcher's
    /// first round) — sub-tasks of agy tasks then showed as tasks of their own.
    #[test]
    fn rescan_rounds_wait_for_the_initial_scan_to_seed_the_list() {
        let gate = ScanGate::new();
        assert!(
            gate.try_enter_round().is_none(),
            "a round must not run before the list is seeded, even with the slot free"
        );
        {
            let _initial = gate.enter();
            gate.mark_seeded();
            assert!(
                gate.try_enter_round().is_none(),
                "a round must not run while the initial scan holds the slot"
            );
        }
        assert!(gate.try_enter_round().is_some(), "a seeded, free gate admits a round");
    }

    #[test]
    fn initial_scan_waits_for_the_slot_instead_of_skipping() {
        let gate = Arc::new(ScanGate::new());
        let held = gate.try_enter().expect("slot starts free");
        let g = gate.clone();
        let waiter = std::thread::spawn(move || {
            let _slot = g.enter();
            g.mark_seeded();
        });
        std::thread::sleep(Duration::from_millis(250));
        assert!(!gate.is_seeded(), "enter must block while the slot is held");
        drop(held);
        waiter.join().unwrap();
        assert!(gate.is_seeded(), "enter must take the slot once it is released");
    }

    #[test]
    fn index_requests_coalesce_full_over_partial() {
        let req = |rows: &[&str], full: bool| IndexRequest {
            rows: rows.iter().map(|p| (p.to_string(), p.to_string())).collect(),
            full,
        };
        let mut acc = req(&["a"], false);
        coalesce_index_requests(&mut acc, req(&["b"], false));
        assert!(!acc.full);
        assert_eq!(acc.rows.len(), 2);
        // A full list supersedes the partials before it…
        coalesce_index_requests(&mut acc, req(&["x", "y"], true));
        assert!(acc.full);
        assert_eq!(acc.rows, req(&["x", "y"], true).rows);
        // …and partials after it add to it, keeping it full.
        coalesce_index_requests(&mut acc, req(&["z"], false));
        assert!(acc.full);
        assert_eq!(acc.rows.len(), 3);
    }

    #[test]
    fn poll_skip_parts_matches_on_identical_parts() {
        let mut skip = PollSkip::default();
        let a = vec![mk_session("dsh-1", "dsh")];
        let b = vec![mk_session("cx-1", "codex")];
        let t0 = Instant::now();
        assert!(!skip.should_skip_parts(&[a.as_slice(), b.as_slice()], t0));
        assert!(skip.should_skip_parts(&[a.as_slice(), b.as_slice()], t0 + Duration::from_secs(3)));
        assert!(!skip.should_skip_parts(&[a.as_slice()], t0 + Duration::from_secs(6)));
    }

    #[test]
    fn poll_skip_commits_first_tick_then_skips_identical_scans() {
        let mut skip = PollSkip::default();
        let rows = vec![mk_session("dsh-1", "dsh")];
        let t0 = Instant::now();
        assert!(!skip.should_skip(&rows, t0), "first tick must commit");
        assert!(skip.should_skip(&rows, t0 + Duration::from_secs(3)));
        assert!(skip.should_skip(&rows, t0 + Duration::from_secs(6)));
    }

    #[test]
    fn poll_skip_commits_when_scan_changes() {
        let mut skip = PollSkip::default();
        let t0 = Instant::now();
        assert!(!skip.should_skip(&[mk_session("dsh-1", "dsh")], t0));
        let mut changed = mk_session("dsh-1", "dsh");
        changed.ai_title = Some("renamed".into());
        assert!(!skip.should_skip(&[changed.clone()], t0 + Duration::from_secs(3)));
        assert!(skip.should_skip(&[changed], t0 + Duration::from_secs(6)));
        // A source going away (empty scan) is a change too.
        assert!(!skip.should_skip(&[], t0 + Duration::from_secs(9)));
    }

    #[test]
    fn poll_skip_forces_a_commit_after_the_refresh_window() {
        let mut skip = PollSkip::default();
        let rows = vec![mk_session("dsh-1", "dsh")];
        let t0 = Instant::now();
        assert!(!skip.should_skip(&rows, t0));
        assert!(skip.should_skip(&rows, t0 + POLL_FORCE_COMMIT_EVERY - Duration::from_secs(1)));
        assert!(!skip.should_skip(&rows, t0 + POLL_FORCE_COMMIT_EVERY));
        // The window restarts from the forced commit.
        assert!(skip.should_skip(&rows, t0 + POLL_FORCE_COMMIT_EVERY + Duration::from_secs(3)));
    }
}
