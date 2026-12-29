use super::quiet_stat::{Probe, QuietStats};
use super::*;

// ── Scan cache ───────────────────────────────────────────────────────────────

/// Caches expensive operations across rescans: already-parsed session files
/// whose mtime hasn't changed.
pub struct ScanCache {
    /// JSONL path → (mtime_ms, SessionInfo).
    pub session_cache: Mutex<HashMap<String, (u64, SessionInfo)>>,
    /// JSONL path → how far that transcript has been folded, plus the running
    /// accumulator. Lets a session that appended a few lines be advanced with
    /// just those lines instead of re-read from byte zero.
    ///
    /// Memory-only, deliberately: the disk cache (`scan_cache_disk`) stores the
    /// finished `SessionInfo`, not this. Persisting the accumulator would mean
    /// persisting its full `seen_msg_ids` set per session, which is exactly the
    /// unbounded thing the disk cache should not grow. A cold start therefore
    /// folds each transcript once, as it always did.
    pub incr_cache: Mutex<HashMap<String, IncrParse>>,
    /// Last time `session_cache` was flushed to disk via `scan_cache_disk::save`.
    /// `None` means never persisted in this process.
    pub last_persisted_at: Mutex<Option<Instant>>,
    /// What the disk copy held when this cache was seeded from it.
    on_disk: crate::scan_cache_disk::OnDisk,
    /// `<id>/subagents` dir → its agent transcripts, keyed on the mtimes of
    /// the dirs they were listed from. See [`list_agent_transcripts`].
    agent_listings: Mutex<HashMap<PathBuf, AgentListing>>,
    /// `stat` answers for quiet transcripts, in a process that watches them.
    quiet: QuietStats,
}

/// One listed `subagents/` dir: the direct `agent-*.jsonl` transcripts, plus
/// those of each `workflows/<run>/` dir. Every level carries the mtime it was
/// read at — a file created in a run dir bumps that dir's mtime only, so each
/// level has to be stamped on its own.
#[derive(Clone)]
struct AgentListing {
    mtime: SystemTime,
    direct: Vec<PathBuf>,
    workflows: Option<(SystemTime, Vec<RunListing>)>,
}

#[derive(Clone)]
struct RunListing {
    dir: PathBuf,
    mtime: SystemTime,
    agents: Vec<PathBuf>,
}

/// Minimum gap between `scan_cache_disk::save` flushes. The cache is overwritten
/// completely on each save, so a tighter interval would burn IO without buying
/// us anything — the disk copy is only consulted at process startup anyway.
/// At 30s it was ~8 MB twice a minute, about half of what the desktop wrote
/// (2026-12-29). A clean exit flushes ([`ScanCache::persist`]); a crash costs
/// the next start a re-parse of the transcripts that moved since the last save.
pub const PERSIST_INTERVAL: Duration = Duration::from_secs(600);

/// Pure throttle predicate. Returns `true` when the cache should be persisted
/// now given the time of the previous save (`None` on the very first call).
pub fn should_persist_now(last: Option<Instant>, now: Instant, interval: Duration) -> bool {
    match last {
        None => true,
        Some(t) => now.duration_since(t) >= interval,
    }
}

impl ScanCache {
    pub fn new() -> Self {
        // `None` timestamp instead of `Instant::now() - 999s`: that
        // subtraction panics on Windows runners with low uptime
        // ("overflow when subtracting duration from instant").
        let (rows, on_disk) = crate::scan_cache_disk::load_tracked();
        Self {
            session_cache: Mutex::new(rows),
            on_disk,
            incr_cache: Mutex::new(HashMap::new()),
            last_persisted_at: Mutex::new(None),
            agent_listings: Mutex::new(HashMap::new()),
            quiet: QuietStats::default(),
        }
    }

    /// Hear from a file watcher on the transcript dirs: `paths` moved, or
    /// (`None`) something may have been missed. The first call, empty or not,
    /// is what lets scans stop asking the disk about quiet transcripts — so
    /// only a process that keeps reporting may make it.
    pub fn note_changed(&self, paths: Option<&[PathBuf]>) {
        self.quiet.note_changed(paths);
    }

    /// Write `session_cache` to disk now, whatever the throttle says.
    pub fn persist(&self) -> std::io::Result<()> {
        *self.last_persisted_at.lock().unwrap() = Some(Instant::now());
        let snapshot = self.session_cache.lock().unwrap().clone();
        crate::scan_cache_disk::save(&snapshot)
    }

    /// The fold state to advance `key` from. The `incr_cache` guard is released
    /// before this returns: the parse it feeds must not run under the lock.
    fn take_incr(&self, key: &str) -> Option<IncrParse> {
        self.incr_cache
            .lock()
            .unwrap()
            .get_mut(key)
            .map(IncrParse::take_for_advance)
    }

    fn put_incr(&self, key: String, mut incr: IncrParse) {
        // A cold start parses thousands of long-quiet transcripts; their
        // windows must not pile up until the end-of-scan sweep.
        incr.drop_quiet_tail(SystemTime::now());
        self.incr_cache.lock().unwrap().insert(key, incr);
    }
}

fn dir_mtime(probe: Probe, dir: &Path) -> Option<SystemTime> {
    let facts = probe.facts(dir);
    facts.mtime.filter(|_| facts.is_dir)
}

fn jsonl_entries(dir: &Path, keep: impl Fn(&Path) -> bool) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("jsonl") && keep(p))
        .collect()
}

/// The agent transcripts under one session's `subagents/` dir: direct
/// subagents (`subagents/agent-*.jsonl`) plus Claude Code Workflow fan-out
/// agents (`subagents/workflows/wf_*/agent-*.jsonl`), so workflow nodes can
/// link to an openable session. `None` when there is no `subagents/` dir.
///
/// Every fs-watch rescan walks ~465 of these dirs, and re-listing them was
/// ~10% of a debug-build Claude scan (measured 2026-10-15). A listing is reused
/// while each dir it came from keeps its mtime, so a quiet dir costs one `stat`
/// per level instead of a `read_dir`.
fn list_agent_transcripts(
    subagents_dir: &Path,
    scan_cache: &ScanCache,
    probe: Probe,
) -> Option<Vec<PathBuf>> {
    let mtime = dir_mtime(probe, subagents_dir)?;
    let prev = scan_cache
        .agent_listings
        .lock()
        .unwrap()
        .get(subagents_dir)
        .cloned();

    let direct = match &prev {
        Some(p) if p.mtime == mtime => p.direct.clone(),
        _ => jsonl_entries(subagents_dir, |_| true),
    };

    let wf_dir = subagents_dir.join("workflows");
    let workflows = dir_mtime(probe, &wf_dir).map(|wf_mtime| {
        let prev_runs = prev.as_ref().and_then(|p| p.workflows.as_ref());
        let run_dirs: Vec<PathBuf> = match prev_runs {
            Some((m, runs)) if *m == wf_mtime => runs.iter().map(|r| r.dir.clone()).collect(),
            _ => fs::read_dir(&wf_dir)
                .map(|it| it.flatten().map(|e| e.path()).collect())
                .unwrap_or_default(),
        };
        let runs = run_dirs
            .into_iter()
            .filter_map(|dir| {
                let run_mtime = dir_mtime(probe, &dir)?;
                let cached = prev_runs
                    .and_then(|(_, runs)| runs.iter().find(|r| r.dir == dir))
                    .filter(|r| r.mtime == run_mtime);
                let agents = match cached {
                    Some(r) => r.agents.clone(),
                    None => jsonl_entries(&dir, |p| {
                        p.file_name()
                            .and_then(|n| n.to_str())
                            .is_some_and(|n| n.starts_with("agent-"))
                    }),
                };
                Some(RunListing {
                    dir,
                    mtime: run_mtime,
                    agents,
                })
            })
            .collect::<Vec<_>>();
        (wf_mtime, runs)
    });

    let mut out = direct.clone();
    if let Some((_, runs)) = &workflows {
        for r in runs {
            out.extend(r.agents.iter().cloned());
        }
    }
    scan_cache.agent_listings.lock().unwrap().insert(
        subagents_dir.to_path_buf(),
        AgentListing {
            mtime,
            direct,
            workflows,
        },
    );
    Some(out)
}

/// Downgrade a cached session's status when the file hasn't been touched
/// and enough wall-clock time has elapsed.
pub fn age_out_status(info: &mut SessionInfo, age_secs: f64) {
    // Zero the speed contribution for long-tail waiting states well before
    // their status downgrades. WaitingInput/Delegating keep a 5-minute status
    // window so the UI can still distinguish them from Idle, but once the
    // file has been quiet for 30s the session isn't generating anything —
    // keeping the cached speed around until 300s inflates fleet totals.
    if matches!(
        info.status,
        SessionStatus::WaitingInput | SessionStatus::Delegating
    ) && age_secs >= 30.0
    {
        info.token_speed = 0.0;
        info.agent_token_speed = 0.0;
        info.cost_speed_usd_per_min = 0.0;
    }

    // A rate-limited session is blocked by the API and generating nothing, but
    // its 5-minute speed window still holds the burst of output tokens emitted
    // just before the limit hit — so `token_speed` stays frozen at a high value
    // and keeps inflating fleet-wide totals (observed: ~21 RateLimited agents
    // contributing thousands of ghost tok/s while only a handful were actually
    // streaming). Unlike WaitingInput/Delegating there is no age at which a
    // rate-limited session resumes generating, so zero it immediately. The
    // RateLimited *status* is preserved so the UI can still show the limit card.
    // ServerErrored is the same shape: the turn ended in an API error with a
    // burst of tokens frozen in the 5-minute window, and it won't resume
    // generating on its own — zero the ghost speed exactly like RateLimited.
    if matches!(
        info.status,
        SessionStatus::RateLimited | SessionStatus::ServerErrored
    ) {
        info.token_speed = 0.0;
        info.agent_token_speed = 0.0;
        info.cost_speed_usd_per_min = 0.0;
    }

    // Thresholds must mirror `determine_status` so the cache-hit path (which
    // reuses a stale SessionInfo and only calls this function) agrees with
    // the cache-miss path (which re-parses the JSONL). Specifically,
    // `determine_status` keeps a session classified as Streaming when the
    // last assistant message's stop_reason is still null and file_age < 120s;
    // aging out earlier here caused live-streaming sessions to flicker into
    // Idle between JSONL flush batches.
    let idle = match info.status {
        SessionStatus::Streaming if age_secs >= 120.0 => true,
        SessionStatus::Thinking if age_secs >= 120.0 => true,
        SessionStatus::Executing if age_secs >= 60.0 => true,
        SessionStatus::Processing if age_secs >= 60.0 => true,
        SessionStatus::Active if age_secs >= 30.0 => true,
        SessionStatus::WaitingInput if age_secs >= 300.0 => true,
        SessionStatus::Delegating if age_secs >= 300.0 => true,
        _ => false,
    };
    if idle {
        info.status = SessionStatus::Idle;
        info.token_speed = 0.0;
        info.agent_token_speed = 0.0;
        info.cost_speed_usd_per_min = 0.0;
    }
}

/// Claude-side entrypoints whose spawns always name the session id in argv
/// (`--session-id` on the first turn, `--resume` after), which is what makes the
/// pid match below definitive. All of them go through
/// [`crate::session_launch::spawn_claude_detached_with_envs`].
///
/// Deliberately not [`crate::session_launch::is_fleet_owned_entrypoint`]: that
/// one also accepts Fleet-launched *Codex* sessions, which have no `claude`
/// process to match against, so the dead-process branch below would wrongly
/// demote them.
fn is_argv_pinned_entrypoint(entrypoint: Option<&str>) -> bool {
    matches!(
        entrypoint,
        Some(e) if e == crate::session_launch::NEW_SESSION_ENTRYPOINT
            || e == crate::handoff::HANDOFF_ENTRYPOINT
            || e == crate::schedule::SCHEDULE_ENTRYPOINT
            || e == crate::agent_loop::LOOP_ENTRYPOINT
    )
}

/// Hard pid-based liveness override for Fleet-spawned headless sessions.
///
/// Fleet spawns always carry the session id in argv (`--session-id` on the
/// first turn, `--resume` on follow-ups), so for the entrypoints
/// [`is_argv_pinned_entrypoint`] accepts — the "New Session" button, a handoff
/// relay, a fired schedule / loop iteration — the presence/absence of an exact
/// argv match is definitive, unlike the mtime-age heuristics that govern every
/// other session:
///
/// - **Process alive but transcript quiet** (blocked on an AskUserQuestion /
///   permission decision card, or a long-running tool): the age heuristics
///   decay the status to Idle even though the agent is mid-turn. Re-promote —
///   the live process pinned to exactly this session id is stronger evidence
///   than file age. (The general "never promote on age alone" invariant is
///   about mtime guessing; this branch has a live pid as proof.)
/// - **Process dead**: any lingering in-flight status (e.g. a stale
///   ToolExecuting hook pinning Executing after a `kill -9`) is a ghost.
///   Downgrade to Idle immediately instead of waiting out the age windows.
///
/// Subagents never have their own argv-matched process; skip them.
pub fn apply_pid_liveness(
    info: &mut SessionInfo,
    exact_proc_alive: bool,
    hook_state: Option<&HookState>,
    age_secs: f64,
) {
    // Stamped for every session (subagents included, where it is always false):
    // the UI needs the raw liveness bit, not just the status it feeds into.
    info.proc_alive = exact_proc_alive;

    if info.is_subagent || !is_argv_pinned_entrypoint(info.entrypoint.as_deref()) {
        return;
    }
    if exact_proc_alive {
        // Deadlock guard: a live Fleet-spawned process whose transcript froze
        // mid tool-batch is wedged inside the turn — the model can't resume
        // until every tool_use_id has a tool_result, and one never came. Left
        // alone, the ToolExecuting-hook / Idle-promote logic below would keep
        // painting it as busy forever (the exact masking that hid a 1.5h hang).
        // Override to Stuck so the UI can surface a one-click interrupt.
        if info.pending_tool_batch && age_secs >= STUCK_TOOL_BATCH_FLOOR_SECS {
            info.status = SessionStatus::Stuck;
            info.token_speed = 0.0;
            info.agent_token_speed = 0.0;
            info.cost_speed_usd_per_min = 0.0;
            return;
        }
        // Tool-batch anchor: the transcript's last assistant message issued a
        // non-interactive `tool_use` that still has no `tool_result`, and the
        // process owning this session id is alive. That is proof the agent is
        // inside a tool call right now — stronger than any age heuristic, and
        // it does not expire the way the hook signal does.
        //
        // Without it the status flickered out of the working set on every tool
        // that writes nothing for a minute: `age_out_status` demotes Executing
        // at 60s, and the only thing that re-promoted it was a ToolExecuting
        // hook state read from the last 500 lines of the machine-wide
        // `hooks.jsonl`. On a busy box that window is minutes wide (measured
        // 2026-09-17: ~56 events/min across 11 sessions ≈ 9 min of history), so
        // a session parked in a long tool slid out of it, fell back to
        // WaitingInput, and the desktop's trailing activity band vanished
        // mid-turn — then came back the moment its next hook event landed.
        //
        // Interactive waits (a decision card, a permission prompt) are excluded
        // upstream by `has_pending_noninteractive_tool_batch`, so a session
        // parked on a card still reads as WaitingInput. The Stuck branch above
        // takes over once the batch has been unresolved for 20 minutes.
        //
        // Scoped to a status that decayed to Idle: a WaitingInput this scan
        // derived some other way (an `end_turn` tail, a Stop hook, an Esc
        // interrupt) is a real terminal signal and must not be overruled.
        if info.status == SessionStatus::Idle {
            info.status = if info.pending_tool_batch {
                SessionStatus::Executing
            } else {
                match hook_state {
                    Some(HookState::ToolExecuting) => SessionStatus::Executing,
                    Some(HookState::ModelProcessing) => SessionStatus::Thinking,
                    // Parked on a card is exactly what WaitingInput means.
                    Some(HookState::AwaitingUserInput) => SessionStatus::WaitingInput,
                    // No hook signal (it slid out of the hooks.jsonl window,
                    // or the turn has been one long request retry while the
                    // machine slept or the network was down): the transcript
                    // tail still says whose move it is. A user tail means the
                    // API response is owed — the turn is open, not ended.
                    _ if info.awaiting_model => SessionStatus::Thinking,
                    _ => SessionStatus::WaitingInput,
                }
            };
        }
    } else if matches!(
        info.status,
        SessionStatus::Thinking
            | SessionStatus::Executing
            | SessionStatus::Streaming
            | SessionStatus::Processing
            | SessionStatus::Active
    ) {
        info.status = SessionStatus::Idle;
        info.token_speed = 0.0;
        info.agent_token_speed = 0.0;
        info.cost_speed_usd_per_min = 0.0;
    }
}

/// Check if a cached session entry is still valid (mtime matches).
/// Returns `(cached_info, age_secs)` on hit.
/// Tool-batch anchor for subagents, the counterpart of the one in
/// [`apply_pid_liveness`] (which skips subagents because they have no process of
/// their own).
///
/// A background subagent parked in a long tool call (a 10-minute `Bash`
/// download, say) writes nothing to its transcript, so `age_out_status` demotes
/// its Executing to Idle after 60s and the UI shows it as finished while the
/// parent is still waiting on it. Observed 2026-10-12 on fleet-cloud: a
/// storyboard agent reported `idle` with `pending_tool_batch` set and its
/// parent's `claude -p` alive, and its transcript kept growing minutes later.
///
/// The parent's Fleet-registered process being alive is the evidence: a
/// subagent runs inside it, and the unresolved `tool_use` says it is mid-call.
/// Capped at [`STUCK_TOOL_BATCH_FLOOR_SECS`] so a subagent that died with an
/// unanswered `tool_use` (the parent stopped it, say) does not read as busy for
/// the rest of the parent's turn.
pub fn apply_subagent_tool_liveness(info: &mut SessionInfo, parent_proc_alive: bool, age_secs: f64) {
    if info.is_subagent
        && parent_proc_alive
        && info.pending_tool_batch
        && info.status == SessionStatus::Idle
        && age_secs < STUCK_TOOL_BATCH_FLOOR_SECS
    {
        info.status = SessionStatus::Executing;
    }
}

enum CacheLookup {
    /// Unchanged since it was parsed: the cached info and the file's age.
    Hit(SessionInfo, f64),
    /// Untouched for over 7 days. `parse_session_info` drops such a file, so
    /// there is nothing to parse — and on a busy box these are most of the
    /// registered transcripts (~3.5k of ~4.9k, measured 2026-10-15), each of
    /// which used to be stat'ed again and have its meta.json read every scan.
    Expired,
    Miss,
}

/// Looks up one entry under the cache lock rather than taking a copy of the
/// whole cache: a scan used to clone all ~1.5k cached rows up front.
fn check_session_cache(path: &Path, scan_cache: &ScanCache, probe: Probe) -> CacheLookup {
    let Some(last_modified) = probe.facts(path).mtime else {
        return CacheLookup::Miss;
    };
    let Some(mtime_ms) = last_modified
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as u64)
    else {
        return CacheLookup::Miss;
    };
    let age_secs = SystemTime::now()
        .duration_since(last_modified)
        .unwrap_or(Duration::from_secs(3600))
        .as_secs_f64();

    if age_secs > 7.0 * 24.0 * 3600.0 {
        return CacheLookup::Expired;
    }

    let cache = scan_cache.session_cache.lock().unwrap();
    match cache.get(path.to_string_lossy().as_ref()) {
        Some((cached_mt, cached_info)) if *cached_mt == mtime_ms => {
            CacheLookup::Hit(cached_info.clone(), age_secs)
        }
        _ => CacheLookup::Miss,
    }
}

// ── Public entry point ───────────────────────────────────────────────────────

#[derive(Deserialize)]
struct SubagentMeta {
    #[serde(rename = "agentType")]
    agent_type: Option<String>,
    description: Option<String>,
    model: Option<String>,
    #[serde(rename = "thinkingLevel")]
    thinking_level: Option<String>,
}

/// How long a session whose workspace directory has been removed stays visible
/// after its last activity. Long enough to cover a session that outlives its own
/// worktree (Rule 3 has the agent delete it when the plan merges, while the
/// session keeps running and may still be holding an unanswered decision card);
/// short enough that transcripts of long-dead worktrees don't clutter the list
/// with cards whose Resume can never work.
const MISSING_WS_KEEP_MS: u64 = 24 * 60 * 60 * 1000;

/// Was `path` (a transcript file, or a subagent dir) touched inside the keep
/// window? Unreadable metadata counts as stale — the old behaviour was to hide
/// these outright.
fn touched_within_keep_window(probe: Probe, path: &Path) -> bool {
    let Some(modified) = probe.facts(path).mtime else {
        return false;
    };
    let modified_ms = modified
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    now_ms.saturating_sub(modified_ms) <= MISSING_WS_KEEP_MS
}

/// A registered Claude session whose transcript was found.
struct RegisteredTranscript {
    id: String,
    transcript: PathBuf,
    workspace: Option<String>,
    /// The spawned process, while it runs ([`crate::launch_spec::LaunchSpec::live_pid`]).
    live_pid: Option<u32>,
    /// Whether answers remembered about its files will do.
    trust_kept: bool,
}

/// How long after a spawn a note with no transcript on record is still worth
/// searching every project dir for. Past that, the spawn never wrote one.
const TRANSCRIPT_SEARCH_WINDOW_MS: u64 = 24 * 60 * 60 * 1000;

/// The transcripts of every Claude session in the launch registry, grouped by
/// project dir.
///
/// A note's stored transcript is trusted when the file exists; one that is
/// gone was cleaned up and is not looked for again. A note with none on record
/// is resolved from its workspace (`projects/<encoded>/<id>.jsonl`), and, while
/// the spawn is recent, by searching the project dirs — the encoding of a
/// long workspace path is a hash only Claude Code knows. A found path is
/// written back so the next scan is a single `stat`.
///
/// Sessions that may still be running (a live process, or spawned within
/// [`TRANSCRIPT_SEARCH_WINDOW_MS`]) and ones outside `projects_dir` are always
/// looked up on disk; the rest go through `quiet`.
fn registered_claude_transcripts(
    projects_dir: &Path,
    quiet: &QuietStats,
) -> std::collections::BTreeMap<PathBuf, Vec<RegisteredTranscript>> {
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    let name_of = |id: &str| format!("{id}.jsonl");
    let mut groups: std::collections::BTreeMap<PathBuf, Vec<RegisteredTranscript>> =
        Default::default();
    let registry = crate::launch_spec::registry();
    // The watcher names files by their real path; behind a symlink its reports
    // would never match the paths asked about here.
    let watchable = fs::canonicalize(projects_dir).is_ok_and(|real| real == projects_dir);
    for (id, spec) in registry.iter() {
        if spec.source.as_deref() != Some("claude") {
            continue;
        }
        // An incognito session writes under its own config dir.
        let incognito_projects = crate::incognito::projects_dir(id);
        let recent = spec
            .last_spawn_at_ms
            .is_some_and(|t| now_ms.saturating_sub(t) <= TRANSCRIPT_SEARCH_WINDOW_MS);
        let trust_kept = watchable
            && !recent
            && incognito_projects.is_none()
            && spec.transcript.as_deref().is_none_or(|t| Path::new(t).starts_with(projects_dir));
        let probe = Probe::new(quiet, trust_kept);
        let projects_dir = incognito_projects.as_deref().unwrap_or(projects_dir);
        let found = match spec.transcript.as_deref() {
            Some(stored) => Some(PathBuf::from(stored)).filter(|p| probe.is_file(p)),
            None => {
                let guessed = spec
                    .workspace
                    .as_deref()
                    .map(|w| projects_dir.join(encode_workspace_path(w)).join(name_of(&id)))
                    .filter(|p| probe.is_file(p));
                let found = guessed.or_else(|| {
                    recent
                        .then(|| {
                            fs::read_dir(projects_dir)
                                .ok()?
                                .flatten()
                                .map(|e| e.path().join(name_of(&id)))
                                .find(|p| p.is_file())
                        })
                        .flatten()
                });
                if let Some(p) = &found {
                    crate::launch_spec::note_transcript(&id, &p.to_string_lossy());
                }
                found
            }
        };
        let Some(transcript) = found else {
            continue;
        };
        let Some(dir) = transcript.parent().map(Path::to_path_buf) else {
            continue;
        };
        let live_pid = spec.live_pid();
        groups.entry(dir).or_default().push(RegisteredTranscript {
            id: id.clone(),
            transcript,
            workspace: spec.workspace.clone(),
            live_pid,
            trust_kept: trust_kept && live_pid.is_none(),
        });
    }
    groups
}

/// What every transcript of one project dir shares while it is scanned.
struct TranscriptCtx<'a> {
    workspace_path: &'a str,
    ws_name: &'a str,
    hooks: &'a crate::hooks::HookSnapshot,
    scan_cache: &'a ScanCache,
}

/// The row for one main-session transcript, or `None` when it lists nothing
/// (untouched for over 7 days, or a parse that yields no session).
///
/// `session_pid` is the process Fleet spawned for exactly this session: its
/// pid is always precise, and its liveness is the definitive signal.
fn scan_main_transcript(
    path: &Path,
    session_id: &str,
    session_pid: Option<u32>,
    probe: Probe,
    ctx: &TranscriptCtx,
) -> Option<SessionInfo> {
    let pid_precise = session_pid.is_some();
    let exact_proc_alive = session_pid.is_some();
    let hook_states = &ctx.hooks.states;
    let background_tasks = || {
        ctx.hooks
            .background_tasks
            .get(session_id)
            .cloned()
            .unwrap_or_default()
    };

    // Try session cache first (skip re-reading unchanged files).
    match check_session_cache(path, ctx.scan_cache, probe) {
        CacheLookup::Expired => None,
        CacheLookup::Hit(mut info, age) => {
            age_out_status(&mut info, age);
            // Re-stamp the workspace identity resolved by the caller rather
            // than trusting the cached copy. The cache is keyed on transcript
            // mtime, so a workspace path that was wrong when it was written
            // (issue #105) would otherwise stay wrong — on disk, in
            // `~/.fleet/session-cache.json`, across restarts — for as long as
            // the session stays quiet. The caller's value is derived from the
            // same project dir and can only be better.
            info.workspace_path = ctx.workspace_path.to_string();
            info.workspace_name = ctx.ws_name.to_string();
            apply_pid_liveness(&mut info, exact_proc_alive, hook_states.get(session_id), age);
            info.background_tasks = background_tasks();
            info.pid = session_pid;
            info.pid_precise = pid_precise;
            Some(info)
        }
        CacheLookup::Miss => {
            let key = path.to_string_lossy().to_string();
            let prev_incr = ctx.scan_cache.take_incr(&key);
            let (mut info, incr) = parse_session_info(
                path,
                session_id.to_string(),
                ctx.workspace_path.to_string(),
                ctx.ws_name.to_string(),
                false,
                None,
                None,
                None,
                None,
                None,
                session_pid,
                pid_precise,
                hook_states.get(session_id),
                prev_incr,
            )?;
            // Cache-miss = the transcript just changed, so it is not frozen;
            // pass age 0 so a freshly-written turn is never misread as stuck.
            // Stuck only fires on the cache-hit path above, where `age`
            // reflects a genuinely quiet file.
            apply_pid_liveness(&mut info, exact_proc_alive, hook_states.get(session_id), 0.0);
            info.background_tasks = background_tasks();
            ctx.scan_cache
                .session_cache
                .lock()
                .unwrap()
                .insert(key.clone(), (info.last_activity_ms, info.clone()));
            ctx.scan_cache.put_incr(key, incr);
            Some(info)
        }
    }
}

/// The row for one subagent transcript (`<parent>/subagents/…/agent-*.jsonl`),
/// or `None` when it lists nothing. `sub_pid` is the parent's live pid:
/// subagents run in the parent's process and are never precise on their own,
/// since the subagent alone can't be killed.
fn scan_agent_transcript(
    agent_path: &Path,
    parent_session_id: &str,
    sub_pid: Option<u32>,
    probe: Probe,
    ctx: &TranscriptCtx,
) -> Option<SessionInfo> {
    let agent_id = agent_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_string();

    match check_session_cache(agent_path, ctx.scan_cache, probe) {
        CacheLookup::Expired => None,
        CacheLookup::Hit(mut info, age) => {
            age_out_status(&mut info, age);
            apply_subagent_tool_liveness(&mut info, sub_pid.is_some(), age);
            // Same re-stamp as the main-session cache hit.
            info.workspace_path = ctx.workspace_path.to_string();
            info.workspace_name = ctx.ws_name.to_string();
            info.pid = sub_pid;
            info.pid_precise = false;
            Some(info)
        }
        CacheLookup::Miss => {
            let key = agent_path.to_string_lossy().to_string();
            let prev_incr = ctx.scan_cache.take_incr(&key);

            // The optional meta.json only feeds the parse, so it is read on a
            // miss alone — reading it for every cached subagent was a quarter
            // of a quiet scan (~1.9k reads).
            let meta = fs::read_to_string(agent_path.with_extension("meta.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<SubagentMeta>(&s).ok());
            let agent_type = meta.as_ref().and_then(|m| m.agent_type.clone());
            let agent_description = meta.as_ref().and_then(|m| m.description.clone());
            let meta_model = meta.as_ref().and_then(|m| m.model.clone());
            let meta_thinking_level = meta.and_then(|m| m.thinking_level.clone());

            let (info, incr) = parse_session_info(
                agent_path,
                agent_id.clone(),
                ctx.workspace_path.to_string(),
                ctx.ws_name.to_string(),
                true,
                Some(parent_session_id.to_string()),
                agent_type,
                agent_description,
                meta_model,
                meta_thinking_level,
                sub_pid,
                false, // subagents are never pid_precise: stop parent instead
                ctx.hooks.states.get(&agent_id),
                prev_incr,
            )?;
            ctx.scan_cache
                .session_cache
                .lock()
                .unwrap()
                .insert(key.clone(), (info.last_activity_ms, info.clone()));
            ctx.scan_cache.put_incr(key, incr);
            Some(info)
        }
    }
}

/// Is the workspace behind a project dir gone? TCC-protected paths count as
/// present: we can't stat them without triggering a macOS permission dialog,
/// so we never hide those (decode already left them naively decoded).
fn workspace_is_missing(workspace_path: &str) -> bool {
    let ws_path = Path::new(workspace_path);
    !crate::tcc::is_tcc_protected(ws_path) && !ws_path.is_dir()
}

pub fn scan_claude_sessions(claude_dir: &Path, scan_cache: &ScanCache) -> Vec<SessionInfo> {
    let mut sessions = Vec::new();

    // One pass over hooks.jsonl yields both the state map and the outstanding
    // background tasks — the file is huge, so the scan must not read it twice.
    let hook_snapshot = crate::hooks::read_hook_snapshot();

    // Only the sessions Fleet started are listed: walk the launch registry,
    // not `projects/`. A `claude` the user opened by hand has no note and is
    // never read.
    let projects_dir = claude_dir.join("projects");
    let groups = registered_claude_transcripts(&projects_dir, &scan_cache.quiet);
    // Every slug below decodes against the filesystem; list each level once.
    let _sweep = super::paths::DecodeSweep::begin();
    let mut listed_subagent_dirs: HashSet<PathBuf> = HashSet::new();

    for (workspace_dir, members) in groups {
        let encoded = workspace_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();

        // The workspace Fleet spawned in is exact; fall back to the lossy
        // decode, healed against the transcripts' own `cwd` when it names
        // nothing on disk (issue #105 — see `heal_workspace_path`).
        let workspace_path = members
            .iter()
            .filter_map(|m| m.workspace.as_deref())
            .find(|w| encode_workspace_path(w) == encoded)
            .map(str::to_string)
            .unwrap_or_else(|| {
                heal_workspace_path(&workspace_dir, decode_workspace_path(&encoded))
            });

        // Sessions whose workspace directory no longer exists — e.g. a git
        // worktree that was removed. Their transcripts linger under
        // ~/.claude/projects/<encoded>/ and would otherwise show as permanently
        // RateLimited cards with a Resume button that can never work (`claude
        // --resume` bails the moment it sees the cwd is gone).
        //
        // Hiding them *unconditionally* was too blunt: the Rule-3 worktree
        // workflow has an agent remove its own worktree when the plan merges, so
        // a session that is still alive — still holding an unanswered decision
        // card — can lose its cwd mid-flight. Such a session would vanish from
        // the scan, and with it the workspace label and session-history panel of
        // its pending card. So keep the recently active ones (see
        // `MISSING_WS_KEEP_MS`) and hide only the stale zombies this filter was
        // written for.
        let workspace_missing = workspace_is_missing(&workspace_path);

        let ws_name = workspace_name(&workspace_path);
        let ctx = TranscriptCtx {
            workspace_path: &workspace_path,
            ws_name: &ws_name,
            hooks: &hook_snapshot,
            scan_cache,
        };

        for m in &members {
            // Liveness is the launch note's pid (and its start time), per session.
            let live_pid = m.live_pid;
            let probe = Probe::new(&scan_cache.quiet, m.trust_kept);

            // Main session JSONL file. Workspace gone: keep only transcripts
            // still being written to.
            let path = &m.transcript;
            if !(workspace_missing && !touched_within_keep_window(probe, path))
                && probe.is_file(path)
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
            {
                let session_id = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string();
                if let Some(info) = scan_main_transcript(path, &session_id, live_pid, probe, &ctx) {
                    sessions.push(info);
                }
            }

            // Subagent directory: <session-uuid>/subagents/agent-*.jsonl
            let sub_root = workspace_dir.join(&m.id);
            if workspace_missing && !touched_within_keep_window(probe, &sub_root) {
                continue;
            }
            if !probe.is_dir(&sub_root) {
                continue;
            }
            let subagents_dir = sub_root.join("subagents");
            let Some(agent_paths) = list_agent_transcripts(&subagents_dir, scan_cache, probe) else {
                continue;
            };
            listed_subagent_dirs.insert(subagents_dir);
            for agent_path in agent_paths {
                if let Some(info) = scan_agent_transcript(&agent_path, &m.id, live_pid, probe, &ctx) {
                    sessions.push(info);
                }
            }
        }
    }

    promote_delegating_parents(&mut sessions);
    aggregate_subagent_rollup(&mut sessions);

    // Prune stale entries from session cache.
    {
        let live_paths: HashSet<String> = sessions.iter().map(|s| s.jsonl_path.clone()).collect();
        scan_cache
            .session_cache
            .lock()
            .unwrap()
            .retain(|k, _| live_paths.contains(k));

        // The fold state must be pruned on the same beat, or a session that
        // ages out of the 7-day window leaves its accumulator (including its
        // whole seen_msg_ids set) resident forever. Also bound the speed
        // samples the surviving accumulators carry.
        let now_secs = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64();
        let mut incr = scan_cache.incr_cache.lock().unwrap();
        incr.retain(|k, _| live_paths.contains(k));
        for state in incr.values_mut() {
            state.acc.prune(now_secs);
            state.drop_quiet_tail(SystemTime::now());
        }
        drop(incr);
        scan_cache
            .agent_listings
            .lock()
            .unwrap()
            .retain(|k, _| listed_subagent_dirs.contains(k));
        scan_cache.quiet.sweep();
    }

    sort_sessions(&mut sessions);

    // Persist the cleaned cache to disk, throttled. Subsequent process starts
    // can then seed `session_cache` and bypass the per-file re-parse on the
    // mtime-equality path inside `check_session_cache`.
    {
        let mut last_guard = scan_cache.last_persisted_at.lock().unwrap();
        let now = Instant::now();
        if should_persist_now(*last_guard, now, PERSIST_INTERVAL) {
            let first = last_guard.replace(now).is_none();
            drop(last_guard);
            let snapshot = scan_cache.session_cache.lock().unwrap().clone();
            if first {
                // Most processes that scan are short-lived commands that never
                // get past this one save, so it writes only what moved.
                if let Err(e) = crate::scan_cache_disk::save_changes(&snapshot, &scan_cache.on_disk) {
                    eprintln!("[session-cache] save failed: {e}");
                }
            } else {
                std::thread::spawn(move || {
                    if let Err(e) = crate::scan_cache_disk::save(&snapshot) {
                        eprintln!("[session-cache] save failed: {e}");
                    }
                });
            }
        }
    }

    sessions
}

/// The outcome of [`scan_claude_paths`]: rows to insert or replace (keyed on
/// `jsonl_path`), and transcript paths whose row must go.
#[derive(Debug, Default)]
pub struct PathScan {
    pub upserts: Vec<SessionInfo>,
    pub removed_paths: Vec<String>,
}

/// Where a transcript path sits in `projects/`.
enum TranscriptKind {
    /// `<projdir>/<id>.jsonl`
    Main { projdir: PathBuf, id: String },
    /// `<projdir>/<parent>/subagents/[workflows/<run>/]agent-*.jsonl`
    Agent { projdir: PathBuf, parent: String },
}

/// The main transcript (`<projdir>/<parent>.jsonl`) of the session a subagent
/// transcript belongs to; `None` for anything that is not a subagent transcript.
pub fn parent_transcript_of(path: &Path) -> Option<PathBuf> {
    match classify_transcript(path)? {
        TranscriptKind::Agent { projdir, parent } => Some(projdir.join(format!("{parent}.jsonl"))),
        TranscriptKind::Main { .. } => None,
    }
}

fn classify_transcript(path: &Path) -> Option<TranscriptKind> {
    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return None;
    }
    let name_of = |p: &Path| p.file_name().and_then(|n| n.to_str()).map(str::to_string);
    let file = name_of(path)?;
    let dir = path.parent()?;
    let subagents = if name_of(dir).as_deref() == Some("subagents") {
        Some(dir)
    } else {
        // `subagents/workflows/<run>/agent-*.jsonl`
        let workflows = dir.parent()?;
        let subagents = workflows.parent()?;
        (name_of(workflows).as_deref() == Some("workflows")
            && name_of(subagents).as_deref() == Some("subagents"))
        .then_some(subagents)
    };
    match subagents {
        Some(subagents) if file.starts_with("agent-") => {
            let parent_dir = subagents.parent()?;
            Some(TranscriptKind::Agent {
                parent: name_of(parent_dir)?,
                projdir: parent_dir.parent()?.to_path_buf(),
            })
        }
        Some(_) => None,
        None => Some(TranscriptKind::Main {
            projdir: dir.to_path_buf(),
            id: path.file_stem()?.to_str()?.to_string(),
        }),
    }
}

/// Rescan just `paths` — Claude transcripts the file watcher saw change, plus
/// whatever the caller wants re-derived (age-out, liveness) — instead of every
/// registered transcript.
///
/// Each path yields exactly the row a full [`scan_claude_sessions`] would
/// derive for it, with one launch note read instead of the whole registry and
/// one cache entry looked up instead of the whole cache cloned. For an
/// unchanged file that is a `stat` plus the cache-hit path, so re-deriving a
/// quiet row costs microseconds.
///
/// Deliberately left to the next full scan: the cross-row passes (subagent
/// promotion and rollup — the caller runs them over the rows it splices),
/// pruning the caches of transcripts nobody mentions, and persisting the cache.
pub fn scan_claude_paths(claude_dir: &Path, scan_cache: &ScanCache, paths: &[PathBuf]) -> PathScan {
    let mut out = PathScan::default();
    if paths.is_empty() {
        return out;
    }
    let hook_snapshot = crate::hooks::read_hook_snapshot();
    let projects_dir = claude_dir.join("projects");
    let mut seen: HashSet<&Path> = HashSet::new();
    for path in paths {
        if !seen.insert(path.as_path()) {
            continue;
        }
        match scan_one_path(&projects_dir, scan_cache, &hook_snapshot, path) {
            PathRow::Row(info) => out.upserts.push(info),
            PathRow::Gone => {
                let key = path.to_string_lossy().to_string();
                scan_cache.session_cache.lock().unwrap().remove(&key);
                scan_cache.incr_cache.lock().unwrap().remove(&key);
                out.removed_paths.push(key);
            }
            PathRow::Defer => {}
        }
    }
    out
}

enum PathRow {
    Row(SessionInfo),
    /// The path lists no row (any more).
    Gone,
    /// Can't be settled from this path alone; the next full scan decides.
    Defer,
}

fn scan_one_path(
    projects_dir: &Path,
    scan_cache: &ScanCache,
    hooks: &crate::hooks::HookSnapshot,
    path: &Path,
) -> PathRow {
    let Some(kind) = classify_transcript(path) else {
        return PathRow::Defer;
    };
    let (projdir, main_id) = match &kind {
        TranscriptKind::Main { projdir, id } => (projdir, id),
        TranscriptKind::Agent { projdir, parent } => (projdir, parent),
    };
    let Some(spec) = crate::launch_spec::get(main_id) else {
        return PathRow::Gone;
    };
    if spec.kind.as_deref() == Some("fork") {
        return PathRow::Gone;
    }
    match spec.source.as_deref() {
        Some("claude") => {}
        // `registry()` fills a missing source from the agent stores; that is
        // the full scan's business.
        None => return PathRow::Defer,
        Some(_) => return PathRow::Gone,
    }
    // The full scan lists a session at its recorded transcript only, and its
    // subagents under that transcript's dir.
    let main_transcript = projdir.join(format!("{main_id}.jsonl"));
    match spec.transcript.as_deref() {
        Some(stored) if Path::new(stored) != main_transcript => {
            // Under the default projects dir a mismatch means another copy;
            // anywhere else (an incognito config dir) defer to the full scan.
            return if projdir.starts_with(projects_dir) {
                PathRow::Gone
            } else {
                PathRow::Defer
            };
        }
        Some(_) => {}
        None => {
            if main_transcript.is_file() {
                crate::launch_spec::note_transcript(main_id, &main_transcript.to_string_lossy());
            }
        }
    }
    if !main_transcript.is_file() {
        return PathRow::Gone;
    }
    if !path.is_file() {
        return PathRow::Gone;
    }

    // Workspace identity: the spawn's own workspace when it names this dir,
    // else the cached row's (resolved by an earlier full scan), else the
    // healed decode — the same precedence the full scan reaches.
    let encoded = projdir
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    let cached_ws = || {
        scan_cache
            .session_cache
            .lock()
            .unwrap()
            .get(path.to_string_lossy().as_ref())
            .map(|(_, info)| info.workspace_path.clone())
    };
    // Asked about by name, usually because it just moved: read the disk.
    let probe = Probe::new(&scan_cache.quiet, false);
    let workspace_path = spec
        .workspace
        .as_deref()
        .filter(|w| encode_workspace_path(w) == encoded)
        .map(str::to_string)
        .or_else(cached_ws)
        .unwrap_or_else(|| heal_workspace_path(projdir, decode_workspace_path(encoded)));
    if workspace_is_missing(&workspace_path) {
        let keep_probe = match &kind {
            TranscriptKind::Main { .. } => path.to_path_buf(),
            TranscriptKind::Agent { parent, .. } => projdir.join(parent),
        };
        if !touched_within_keep_window(probe, &keep_probe) {
            return PathRow::Gone;
        }
    }
    let ws_name = workspace_name(&workspace_path);
    let ctx = TranscriptCtx {
        workspace_path: &workspace_path,
        ws_name: &ws_name,
        hooks,
        scan_cache,
    };
    let live_pid = spec.live_pid();
    let row = match &kind {
        TranscriptKind::Main { id, .. } => scan_main_transcript(path, id, live_pid, probe, &ctx),
        TranscriptKind::Agent { parent, .. } => {
            scan_agent_transcript(path, parent, live_pid, probe, &ctx)
        }
    };
    match row {
        Some(info) => PathRow::Row(info),
        None => PathRow::Gone,
    }
}

/// Sort sessions: active first, then by created_at_ms asc.
pub fn sort_sessions(sessions: &mut Vec<SessionInfo>) {
    sessions.sort_by(|a, b| {
        let a_active = matches!(
            a.status,
            SessionStatus::Thinking
                | SessionStatus::Executing
                | SessionStatus::Streaming
                | SessionStatus::Delegating
                | SessionStatus::Processing
                | SessionStatus::WaitingInput
                | SessionStatus::RateLimited
                | SessionStatus::ServerErrored
        );
        let b_active = matches!(
            b.status,
            SessionStatus::Thinking
                | SessionStatus::Executing
                | SessionStatus::Streaming
                | SessionStatus::Delegating
                | SessionStatus::Processing
                | SessionStatus::WaitingInput
                | SessionStatus::RateLimited
                | SessionStatus::ServerErrored
        );
        // The id breaks creation-time ties (a fork and its parent can share
        // the millisecond). Without it the order of tied rows follows source
        // scan order, which varies between scans, so an unchanged list read as
        // reordered and every push frame carried the full id order.
        b_active
            .cmp(&a_active)
            .then(a.created_at_ms.cmp(&b.created_at_ms))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Scan all agent sources and merge into a single sorted list.
pub fn scan_sessions(claude_dir: &Path, scan_cache: &ScanCache) -> Vec<SessionInfo> {
    let mut sessions = scan_claude_sessions(claude_dir, scan_cache);
    sort_sessions(&mut sessions);
    sessions
}

/// Is this subagent working right now?
///
/// `WaitingInput` is the pointed exclusion: a parked subagent has finished its
/// turn, and counting it would both inflate the badge and hide a parent's own
/// `WaitingInput` behind a `Delegating`.
///
/// `Active` is in the set because it is what a source reports when it knows the
/// session is running but not which phase it is in — dsh's roster has exactly
/// one liveness bit, so every live dsh subagent lands here. Leaving it out is
/// what kept dsh parents at `running_subagent_count: 0` with a demonstrably
/// live child (measured 2026-09-19).
///
/// Shared by the two readings that must not drift apart: the badge's count and
/// the `Delegating` promotion. They were separate literals until one of them
/// had to learn about `Active`.
fn subagent_is_in_flight(status: &SessionStatus) -> bool {
    matches!(
        status,
        SessionStatus::Active
            | SessionStatus::Thinking
            | SessionStatus::Executing
            | SessionStatus::Streaming
            | SessionStatus::Delegating
            | SessionStatus::Processing
    )
}

/// Show a main session as `Delegating` while at least one of its subagents is
/// working.
///
/// Idempotent: a parent already promoted is `Delegating`, which is not one of
/// the statuses this overwrites, so a second pass leaves it alone.
pub fn promote_delegating_parents(sessions: &mut [SessionInfo]) {
    let active_parent_ids: HashSet<String> = sessions
        .iter()
        .filter(|s| s.is_subagent && subagent_is_in_flight(&s.status))
        .filter_map(|s| s.parent_session_id.clone())
        .collect();

    for session in sessions.iter_mut() {
        if !session.is_subagent
            && session.parent_session_id.is_none()
            && active_parent_ids.contains(&session.id)
            && matches!(
                session.status,
                SessionStatus::Active | SessionStatus::Idle | SessionStatus::Processing
            )
        {
            session.status = SessionStatus::Delegating;
        }
    }
}

/// Roll every subagent's contribution up onto its parent main session, keyed by
/// `parent_session_id`. Four aggregates land here in one pass over the list:
/// `agent_total_cost_usd`, `agent_token_speed`, `agent_last_activity_ms` and
/// `running_subagent_count`.
///
/// **All four are recomputed from the parent's own value, never accumulated
/// onto whatever the field already held.** The `agent_*` pair used to be `+=`,
/// which made the function safe to call exactly once per list. That was true
/// while only [`scan_claude_sessions`] called it; it stopped being a property
/// worth relying on the moment the merged [`scan_all_sources`] needed a second
/// pass to reach the sources that scan themselves. Assigning makes a second
/// call a no-op instead of a double-count, and costs nothing: every source
/// seeds `agent_total_cost_usd`/`agent_token_speed` from the session's own
/// `total_cost_usd`/`token_speed`, which is exactly what this recomputes from.
///
/// Every subagent counts — including the hidden workflow fan-out agents — so the
/// per-card rollup reconciles with the global aggregate.
pub fn aggregate_subagent_rollup(sessions: &mut [SessionInfo]) {
    let mut cost_by_parent: HashMap<String, f64> = HashMap::new();
    let mut speed_by_parent: HashMap<String, f64> = HashMap::new();
    let mut activity_by_parent: HashMap<String, u64> = HashMap::new();
    let mut running_by_parent: HashMap<String, u32> = HashMap::new();
    for s in sessions.iter() {
        if s.is_subagent {
            if let Some(pid) = &s.parent_session_id {
                *cost_by_parent.entry(pid.clone()).or_insert(0.0) += s.total_cost_usd;
                *speed_by_parent.entry(pid.clone()).or_insert(0.0) += s.token_speed;
                let act = activity_by_parent.entry(pid.clone()).or_insert(0);
                *act = (*act).max(s.last_activity_ms);
                if subagent_is_in_flight(&s.status) {
                    *running_by_parent.entry(pid.clone()).or_insert(0) += 1;
                }
            }
        }
    }
    for session in sessions.iter_mut() {
        if session.is_subagent {
            continue;
        }
        session.agent_total_cost_usd =
            session.total_cost_usd + cost_by_parent.get(&session.id).copied().unwrap_or(0.0);
        session.agent_token_speed =
            session.token_speed + speed_by_parent.get(&session.id).copied().unwrap_or(0.0);
        let sub_activity = activity_by_parent.get(&session.id).copied().unwrap_or(0);
        session.agent_last_activity_ms = session.last_activity_ms.max(sub_activity);
        session.running_subagent_count = running_by_parent.get(&session.id).copied().unwrap_or(0);
    }
}

/// Minimal `SessionInfo` for tests. Lives here (rather than being re-spelled as
/// a 40-field literal in each module's test mod) so the enricher suites can
/// build one cheaply.
#[cfg(test)]
pub(crate) fn test_session(id: &str) -> SessionInfo {
    SessionInfo {
        id: id.into(),
        workspace_path: "/ws".into(),
        workspace_name: "ws".into(),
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

/// Stamp the scan-time state that lives outside the jsonl — relay position,
/// manual mark, read state. Every path that hands sessions to the frontend must
/// go through this, including the incremental rescan: a source's sessions come
/// back off disk with these fields unset, so skipping an enricher silently
/// clears whatever the human had set.
pub fn enrich_all(sessions: &mut [SessionInfo]) {
    enrich_rows(sessions);
    // Last: it rolls up statuses, watches and outcomes stamped above.
    crate::task_model::enrich_summaries(sessions);
}

/// Every enricher of [`enrich_all`] that stamps a row from that row alone —
/// all but the task summaries, which roll up whole tasks. What an incremental
/// round runs over the rows it touched; it then recomputes the summaries of
/// just the affected tasks (`task_model::enrich_summaries_for`).
pub fn enrich_rows(sessions: &mut [SessionInfo]) {
    crate::incognito::enrich_sessions(sessions);
    crate::handoff::enrich_sessions(sessions);
    crate::task_model::enrich_sessions(sessions);
    crate::watch::enrich_sessions(sessions);
    crate::session_mark::enrich_sessions(sessions);
    crate::task_outcome::enrich_sessions(sessions);
    crate::session_title::enrich_sessions(sessions);
    crate::pending_message::enrich_sessions(sessions);
    // Last: it overrides `status`, so it must run after everything that reads or
    // sets one. A disconnected session's transcript-derived status describes a
    // process Fleet has already killed.
    crate::remote_disconnect::enrich_sessions(sessions);
    crate::mirror_guard::enrich_sessions(sessions);
    // After every status override above.
    settle_current_tool(sessions);
}

/// Drop `current_tool` from sessions whose final status says no tool is in
/// flight. The parse records the latest unanswered `tool_use` regardless of
/// age, and the scan then rewrites `status` in many places (aged out, pid
/// dead, disconnected…); only this last pass sees the status the UI will.
pub(crate) fn settle_current_tool(sessions: &mut [SessionInfo]) {
    for s in sessions.iter_mut() {
        let in_flight = matches!(
            s.status,
            SessionStatus::Executing
                | SessionStatus::WaitingInput
                | SessionStatus::Stuck
                | SessionStatus::Delegating
        );
        if !in_flight {
            s.current_tool = None;
        }
    }
}

/// Scan all registered agent sources and merge into a single sorted list.
pub fn scan_all_sources(sources: &[Box<dyn crate::agent_source::AgentSource>]) -> Vec<SessionInfo> {
    let mut sessions = Vec::new();
    for source in sources {
        if source.is_available() {
            sessions.extend(source.scan_sessions());
        }
    }
    // Every source that discovers subagents of its own has to be in the list
    // before the tree aggregates can be right, so both passes run here rather
    // than inside any one source. The Claude scan has already run them over its
    // own slice by now; both are idempotent precisely so this second pass costs
    // it nothing.
    promote_delegating_parents(&mut sessions);
    aggregate_subagent_rollup(&mut sessions);
    enrich_all(&mut sessions);
    sort_sessions(&mut sessions);
    sessions
}

#[cfg(test)]
mod rollup_tests {
    use super::*;

    /// Build a subagent pointing at `parent`, with a given status/activity/cost.
    fn sub(
        id: &str,
        parent: &str,
        status: SessionStatus,
        activity: u64,
        cost: f64,
        speed: f64,
    ) -> SessionInfo {
        let mut s = test_session(id);
        s.is_subagent = true;
        s.parent_session_id = Some(parent.into());
        s.status = status;
        s.last_activity_ms = activity;
        s.total_cost_usd = cost;
        // Subagents carry only their own speed/cost pre-aggregation.
        s.agent_total_cost_usd = cost;
        s.token_speed = speed;
        s.agent_token_speed = speed;
        s
    }

    #[test]
    fn rolls_up_running_count_and_freshest_activity() {
        // Parent with its own stale activity; three subagents — two in-flight,
        // one parked on input (must NOT count as running), and the freshest
        // activity lives on a subagent.
        let mut main = test_session("main");
        main.last_activity_ms = 1_000;
        main.total_cost_usd = 0.10;
        main.agent_total_cost_usd = 0.10;
        main.token_speed = 5.0;
        main.agent_token_speed = 5.0;

        let mut sessions = vec![
            main,
            sub("a", "main", SessionStatus::Executing, 9_000, 0.02, 3.0),
            sub("b", "main", SessionStatus::Streaming, 5_000, 0.03, 7.0),
            // Parked — finished its turn; excluded from the running count.
            sub("c", "main", SessionStatus::WaitingInput, 8_000, 0.01, 0.0),
        ];

        aggregate_subagent_rollup(&mut sessions);
        let m = &sessions[0];

        assert_eq!(
            m.running_subagent_count, 2,
            "only the two in-flight subagents run"
        );
        assert_eq!(
            m.agent_last_activity_ms, 9_000,
            "freshest is subagent a, not the parent's 1000"
        );
        // Accumulators sum own + all subagents (parked ones included for cost).
        assert!((m.agent_total_cost_usd - 0.16).abs() < 1e-9);
        assert!((m.agent_token_speed - 15.0).abs() < 1e-9);
        // Own scalar fields are untouched.
        assert_eq!(m.last_activity_ms, 1_000);
    }

    #[test]
    fn no_subagents_leaves_activity_at_own_and_zero_count() {
        let mut main = test_session("solo");
        main.last_activity_ms = 4_242;
        let mut sessions = vec![main];
        aggregate_subagent_rollup(&mut sessions);
        assert_eq!(sessions[0].running_subagent_count, 0);
        assert_eq!(
            sessions[0].agent_last_activity_ms, 4_242,
            "falls back to own activity"
        );
    }

    #[test]
    fn subagent_rows_are_never_credited_a_count() {
        // A subagent is never itself a parent in the rollup, even if some other
        // row erroneously pointed at it — the loop only writes to `!is_subagent`.
        let mut sub_row = sub("x", "main", SessionStatus::Executing, 2_000, 0.0, 1.0);
        sub_row.running_subagent_count = 0;
        let mut sessions = vec![sub_row];
        aggregate_subagent_rollup(&mut sessions);
        assert_eq!(sessions[0].running_subagent_count, 0);
    }

    /// The merged scan rolls up after every source has contributed, and the
    /// Claude scan has already rolled up its own slice by then — so the second
    /// pass has to land on the same numbers as the first. Back when the
    /// `agent_*` pair accumulated, it doubled a parent's tree cost and speed.
    #[test]
    fn rolling_up_twice_lands_on_the_same_numbers() {
        let mut main = test_session("main");
        main.last_activity_ms = 1_000;
        main.total_cost_usd = 0.10;
        main.agent_total_cost_usd = 0.10;
        main.token_speed = 5.0;
        main.agent_token_speed = 5.0;
        let mut sessions = vec![
            main,
            sub("a", "main", SessionStatus::Executing, 9_000, 0.03, 2.0),
            sub("b", "main", SessionStatus::Thinking, 3_000, 0.03, 1.0),
        ];

        aggregate_subagent_rollup(&mut sessions);
        let once = sessions[0].clone();
        aggregate_subagent_rollup(&mut sessions);
        let twice = &sessions[0];

        assert!((once.agent_total_cost_usd - 0.16).abs() < 1e-9, "{once:?}");
        assert!((once.agent_token_speed - 8.0).abs() < 1e-9, "{once:?}");
        assert!((twice.agent_total_cost_usd - once.agent_total_cost_usd).abs() < 1e-9);
        assert!((twice.agent_token_speed - once.agent_token_speed).abs() < 1e-9);
        assert_eq!(twice.running_subagent_count, once.running_subagent_count);
        assert_eq!(twice.agent_last_activity_ms, once.agent_last_activity_ms);
    }

    /// A source with only a liveness bit reports its live subagents as
    /// `Active`. dsh's roster is exactly that, so excluding `Active` left every
    /// dsh parent at zero with a demonstrably running child.
    #[test]
    fn an_active_subagent_counts_and_promotes_its_parent() {
        let mut main = test_session("main");
        main.status = SessionStatus::Idle;
        let mut sessions = vec![
            main,
            sub("a", "main", SessionStatus::Active, 9_000, 0.0, 3.0),
        ];

        promote_delegating_parents(&mut sessions);
        aggregate_subagent_rollup(&mut sessions);

        assert_eq!(sessions[0].running_subagent_count, 1);
        assert!(matches!(sessions[0].status, SessionStatus::Delegating));
    }

    /// A parked subagent stays excluded — that exclusion is the reason the set
    /// is hand-written rather than "anything but Idle".
    #[test]
    fn a_parked_subagent_neither_counts_nor_promotes() {
        let mut main = test_session("main");
        main.status = SessionStatus::WaitingInput;
        let mut sessions = vec![
            main,
            sub("a", "main", SessionStatus::WaitingInput, 9_000, 0.0, 0.0),
        ];

        promote_delegating_parents(&mut sessions);
        aggregate_subagent_rollup(&mut sessions);

        assert_eq!(sessions[0].running_subagent_count, 0);
        assert!(matches!(sessions[0].status, SessionStatus::WaitingInput));
    }

    /// The merged scan promotes after the Claude scan already did, so a second
    /// pass must not disturb a parent it already moved.
    #[test]
    fn promoting_twice_leaves_the_parent_delegating() {
        let mut main = test_session("main");
        main.status = SessionStatus::Idle;
        let mut sessions = vec![
            main,
            sub("a", "main", SessionStatus::Executing, 9_000, 0.0, 1.0),
        ];
        promote_delegating_parents(&mut sessions);
        promote_delegating_parents(&mut sessions);
        assert!(matches!(sessions[0].status, SessionStatus::Delegating));
    }

    /// A source that never seeded `agent_total_cost_usd` (dsh leaves it at its
    /// `Default`) still gets a truthful tree cost, because the rollup recomputes
    /// from `total_cost_usd` rather than adding onto whatever was there.
    #[test]
    fn an_unseeded_parent_still_gets_its_own_cost_back() {
        let mut main = test_session("main");
        main.total_cost_usd = 0.42;
        main.agent_total_cost_usd = 0.0;
        main.token_speed = 7.0;
        main.agent_token_speed = 0.0;
        let mut sessions = vec![main];
        aggregate_subagent_rollup(&mut sessions);
        assert!((sessions[0].agent_total_cost_usd - 0.42).abs() < 1e-9);
        assert!((sessions[0].agent_token_speed - 7.0).abs() < 1e-9);
    }
}

#[cfg(test)]
mod agent_listing_tests {
    use super::*;

    fn sorted_names(paths: Vec<PathBuf>) -> Vec<String> {
        let mut v: Vec<String> = paths
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[test]
    fn missing_subagents_dir_lists_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let cache = ScanCache::new();
        assert!(list_agent_transcripts(&tmp.path().join("subagents"), &cache, Probe::new(&cache.quiet, false)).is_none());
    }

    #[test]
    fn lists_direct_and_workflow_agents_and_sees_new_files() {
        let tmp = tempfile::tempdir().unwrap();
        let sub = tmp.path().join("subagents");
        let run = sub.join("workflows").join("wf_1");
        fs::create_dir_all(&run).unwrap();
        fs::write(sub.join("agent-a.jsonl"), "").unwrap();
        fs::write(sub.join("agent-a.meta.json"), "{}").unwrap();
        fs::write(run.join("agent-b.jsonl"), "").unwrap();
        fs::write(run.join("journal.jsonl"), "").unwrap();
        let cache = ScanCache::new();

        let first = list_agent_transcripts(&sub, &cache, Probe::new(&cache.quiet, false)).unwrap();
        assert_eq!(sorted_names(first), vec!["agent-a.jsonl", "agent-b.jsonl"]);
        // A second call with nothing changed comes from the cache, unchanged.
        let again = list_agent_transcripts(&sub, &cache, Probe::new(&cache.quiet, false)).unwrap();
        assert_eq!(sorted_names(again), vec!["agent-a.jsonl", "agent-b.jsonl"]);

        // New files at each level bump only their own dir's mtime.
        std::thread::sleep(Duration::from_millis(50));
        fs::write(run.join("agent-c.jsonl"), "").unwrap();
        let run2 = sub.join("workflows").join("wf_2");
        fs::create_dir_all(&run2).unwrap();
        fs::write(run2.join("agent-d.jsonl"), "").unwrap();
        fs::write(sub.join("agent-e.jsonl"), "").unwrap();
        let after = list_agent_transcripts(&sub, &cache, Probe::new(&cache.quiet, false)).unwrap();
        assert_eq!(
            sorted_names(after),
            vec![
                "agent-a.jsonl",
                "agent-b.jsonl",
                "agent-c.jsonl",
                "agent-d.jsonl",
                "agent-e.jsonl"
            ]
        );

        // Linux stamps dir mtimes from the coarse (jiffy) clock, so a delete
        // right after the writes above can land on the same mtime and be
        // served from the cache.
        std::thread::sleep(Duration::from_millis(50));
        fs::remove_file(run.join("agent-b.jsonl")).unwrap();
        let removed = list_agent_transcripts(&sub, &cache, Probe::new(&cache.quiet, false)).unwrap();
        assert!(!sorted_names(removed).contains(&"agent-b.jsonl".to_string()));
    }
}
