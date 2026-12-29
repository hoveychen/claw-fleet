//! AgentSource trait — abstraction for different AI agent backends.
//!
//! Each agent source (Claude Code, Codex) implements this trait
//! to provide session scanning, message reading, and lifecycle management.
//! `LocalBackend` owns a `Vec<Box<dyn AgentSource>>` and delegates to
//! the appropriate source based on URI prefix matching.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::memory::{MemoryHistoryEntry, WorkspaceMemory};
use crate::session::SessionInfo;
use crate::ui_types::SourceUsageSummary;

/// Parameters for launching a brand-new session, source-agnostic.
///
/// Not every field applies to every source: `session_id` and `entrypoint` are
/// Claude-specific (Codex mints its own thread id and has no entrypoint env);
/// Codex ignores them. `permission_mode` is Claude's `--permission-mode` today;
/// the Codex sandbox/approval mapping is a later milestone.
#[derive(Clone, Debug, Default)]
pub struct SpawnSpec {
    pub workspace_path: String,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    /// Caller-pre-assigned session id (Claude `--session-id`); Codex ignores it.
    pub session_id: Option<String>,
    /// `CLAUDE_CODE_ENTRYPOINT` value (Claude only); empty → the source's default.
    pub entrypoint: String,
    /// Absolute paths of images to attach to this turn's prompt.
    ///
    /// Codex takes them as `codex exec -i <FILE>`, which is the only way it
    /// sees an image. Claude ignores this field — it reads images off disk with
    /// its own file tools, so the caller lists the paths in the prompt instead.
    pub images: Vec<String>,
    /// The session that asked for this one (`fleet__spawn` / `fleet spawn`
    /// from inside an agent). Recorded in the launch note so the new session
    /// is grouped under the caller's task as a sub-task. `None` for sessions
    /// the user starts directly, routines and relays.
    pub spawned_by: Option<String>,
}

/// Parameters for resuming an existing session, source-agnostic.
///
/// The analogue of [`SpawnSpec`] for the resume path. `session_id` is the
/// source's own id (Claude session uuid / Codex thread id). `prompt` empty →
/// the source's default follow-up ("continue"). `permission_mode` is Claude's
/// `--permission-mode`; Codex ignores it (its sandbox/approval mapping is a
/// later milestone).
#[derive(Clone, Debug, Default)]
pub struct ResumeSpec {
    pub session_id: String,
    pub workspace_path: String,
    /// Follow-up prompt for the resumed turn; empty → source default.
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub permission_mode: Option<String>,
    /// Images for the resumed turn — same contract as [`SpawnSpec::images`]
    /// (`codex exec resume -i <FILE>`; ignored by Claude).
    pub images: Vec<String>,
    /// Uuid of a safety-classifier refusal record: resume from the last state
    /// before the flagged turns instead of the chain's tip
    /// ([`crate::refusal_rewind`]). Claude only; needs a non-empty `prompt`.
    pub rewind_from_refusal: Option<String>,
}

/// One forked side question — see [`AgentSource::fork_ask`].
#[derive(Clone, Debug)]
pub struct ForkAskSpec {
    /// Session id of the conversation to fork.
    pub session_id: String,
    /// Workspace the session runs in — the fork must start there so the
    /// harness finds the transcript and rebuilds the same project context.
    pub workspace_path: String,
    /// The complete prompt for the single answer turn (already framed by
    /// `session_explain`; sources pass it through verbatim).
    pub prompt: String,
}

/// What a forked side question produced.
#[derive(Clone, Debug, Default)]
pub struct ForkAskOutcome {
    /// The answer text (authoritative; supersedes the streamed deltas).
    pub text: String,
    /// The model that answered, as the harness reported it.
    pub model: Option<String>,
    /// Token usage of the single turn when the harness reports it.
    pub usage: Option<crate::model_cost::TurnUsage>,
    /// Cost in USD when the harness reports it directly (Claude's
    /// `total_cost_usd`); `None` means "price it from `usage` if you can".
    pub cost_usd: Option<f64>,
    /// The fork's own persisted identity, for sources whose fork must land on
    /// disk (dsh child session, codex rollout copy). `None` when the fork left
    /// nothing behind. Scanners use it to keep the fork out of session lists.
    pub fork_session_id: Option<String>,
}

/// How a source should be monitored for changes.
pub enum WatchStrategy {
    /// Watch filesystem paths with `notify` (Claude Code).
    Filesystem,
    /// Poll periodically at the given interval.
    Poll(Duration),
}

/// Trait implemented by each agent source (Claude Code, Codex, …).
///
/// Default implementations return "not supported" for optional capabilities,
/// so sources only need to implement what they actually support.
pub trait AgentSource: Send + Sync {
    /// Unique identifier: "claude-code", "codex".
    fn name(&self) -> &'static str;

    /// URI scheme prefix used in `SessionInfo::jsonl_path`.
    /// - Claude Code: `""` (bare file paths)
    /// - Codex: `"codex://"`
    fn uri_prefix(&self) -> &'static str;

    /// Whether this source is currently available on the system.
    fn is_available(&self) -> bool;

    /// Scan for all sessions from this source.
    fn scan_sessions(&self) -> Vec<SessionInfo>;

    /// Rescan just the transcripts at `paths` (see
    /// [`crate::session::scan_claude_paths`]). `None` means this source can
    /// only rescan whole — the caller falls back to [`scan_sessions`](Self::scan_sessions).
    fn scan_paths(&self, _paths: &[std::path::PathBuf]) -> Option<crate::session::PathScan> {
        None
    }

    /// Write out in-memory caches whose disk copy is refreshed on a throttle.
    /// Called once when the process exits cleanly.
    fn flush_caches(&self) {}

    /// Hear from a file watcher on [`watch_paths`](Self::watch_paths): `paths`
    /// moved, or (`None`) an event may have been lost. A source may stop asking
    /// the disk about quiet files once it has been called, so only a process
    /// that reports every change it sees may call it, starting with an empty
    /// list when the watch is in place.
    fn note_changed(&self, _paths: Option<&[std::path::PathBuf]>) {}

    /// Read messages for a session identified by its path/URI.
    fn get_messages(&self, path: &str) -> Result<Vec<Value>, String>;

    /// Read **at most** the last `n` messages of a session. Used by the
    /// SessionDetail UI to avoid materializing huge transcripts on open.
    /// Default impl falls back to `get_messages` and slices; sources backed by
    /// a single jsonl file should override with a streaming tail reader.
    fn get_messages_tail(&self, path: &str, n: usize) -> Result<Vec<Value>, String> {
        let all = self.get_messages(path)?;
        let start = all.len().saturating_sub(n);
        Ok(all[start..].to_vec())
    }

    /// Incrementally follow a session's transcript for the live detail view,
    /// returning `(messages, new_offset)` for the growth since byte `offset`.
    ///
    /// The default is the byte-offset raw tail every jsonl source used before
    /// this method existed: seek to `offset`, parse the complete lines appended
    /// since, advance the offset past them. It is correct for sources whose
    /// on-disk records are already self-contained, renderable messages one per
    /// line (Claude Code) — the client appends the returned lines verbatim.
    ///
    /// Sources whose rollout format is *folded* (a message reconstructed from
    /// several lines with whole-file context — Codex) MUST override this: a raw
    /// byte slice of such a rollout is not a message, so appending it renders
    /// nothing. The override returns freshly *normalized* messages carrying the
    /// stable per-message `uuid` the clients dedup on.
    ///
    /// Sources with no Fleet-readable file (`resolve_file_path` → `None`, e.g.
    /// dsh) get the window model instead: the offset is a fingerprint of the
    /// last [`FILELESS_TAIL_WINDOW`] messages, and any change re-sends that
    /// window for the client to dedup by `uuid`.
    fn tail_incremental(&self, path: &str, offset: u64) -> Result<(Vec<Value>, u64), String> {
        use std::io::{Read as _, Seek as _};
        let Some(real) = self.resolve_file_path(path) else {
            let window = self.get_messages_tail(path, FILELESS_TAIL_WINDOW)?;
            let fp = window_fingerprint(&window);
            return Ok(if fp == offset { (Vec::new(), fp) } else { (window, fp) });
        };
        let size = std::fs::metadata(&real).map_err(|e| e.to_string())?.len();
        // Truncated/rotated file (offset past EOF) or no growth: resync, no lines.
        if offset >= size {
            return Ok((Vec::new(), size));
        }
        let mut file = std::fs::File::open(&real).map_err(|e| e.to_string())?;
        file.seek(std::io::SeekFrom::Start(offset))
            .map_err(|e| e.to_string())?;
        let mut buf = String::new();
        file.read_to_string(&mut buf).map_err(|e| e.to_string())?;
        // Advance only past complete (newline-terminated) lines; a half-written
        // trailing record stays unconsumed so the next poll re-reads its bytes.
        let (mut lines, consumed) = crate::jsonl_tail::parse_incremental_tail(&buf);
        // The live-edge path matters most for a mid-turn injection: the message
        // is written while the user is watching the turn run. A no-op for every
        // row that is not a peer `queued_command` (so for every source but
        // Claude), which is why it rides the shared default rather than a
        // per-source override.
        crate::queued_command::mark_pending(&mut lines);
        lines.iter_mut().for_each(crate::queued_command::unfold);
        // Same annotation `get_messages` / `get_messages_tail` apply. A watch
        // fire or handoff prompt lands while the session is open and live, so
        // without this it renders as a raw user bubble until the view reloads.
        lines.iter_mut().for_each(crate::fleet_event::annotate);
        Ok((lines, offset + consumed as u64))
    }

    /// The cursor a live follower starts from: the value a later
    /// [`Self::tail_incremental`] call takes as `offset` and that returns
    /// nothing until the session changes. For file-backed sources that is the
    /// file size; sources with no file report the current fingerprint of their
    /// own `tail_incremental` model, so they never need a real path.
    fn tail_cursor(&self, path: &str) -> Result<u64, String> {
        match self.resolve_file_path(path) {
            Some(real) => Ok(std::fs::metadata(&real).map_err(|e| e.to_string())?.len()),
            None => self.tail_incremental(path, 0).map(|(_, cursor)| cursor),
        }
    }

    /// How this source should be watched for changes.
    fn watch_strategy(&self) -> WatchStrategy;

    /// Directories to watch with `notify` (for `WatchStrategy::Filesystem`).
    fn watch_paths(&self) -> Vec<PathBuf> {
        vec![]
    }

    /// File extensions that should trigger a rescan for this source.
    fn trigger_extensions(&self) -> Vec<&'static str> {
        vec![]
    }

    /// Additional filesystem directories to watch for memory file changes
    /// (`.md` files under `*/memory/` subdirectories).
    ///
    /// Return paths that contain memory files but are **not** already covered
    /// by `watch_paths()`.  For sources whose session dirs and memory dirs
    /// overlap (e.g. Claude Code stores everything under `~/.claude/`), this
    /// can return an empty vec — the session watcher already receives the
    /// events and `LocalBackend` filters them by path.
    ///
    /// Sources that keep memory in a separate location (e.g. a different tool
    /// storing memory outside its session dir) should return those dirs here
    /// so they are added to the notify watcher.
    fn memory_watch_paths(&self) -> Vec<PathBuf> {
        vec![]
    }

    /// Whether a given file path belongs to this source's watch domain.
    fn owns_path(&self, path: &str) -> bool {
        let prefix = self.uri_prefix();
        if prefix.is_empty() {
            // Claude Code: owns paths under ~/.claude/
            // Check done externally via watch_paths
            false
        } else {
            path.starts_with(prefix)
        }
    }

    /// Resolve a session URI/path to a real filesystem path (for JSONL-based sources).
    /// Used by the probe's `/tail` and `/file_size` endpoints.
    /// Default implementation returns the path as-is (bare file paths, e.g. Claude Code).
    fn resolve_file_path(&self, path: &str) -> Option<PathBuf> {
        Some(PathBuf::from(path))
    }

    /// Short API name used by the frontend (e.g. "claude", "codex").
    /// Defaults to `self.name()`, override for sources where the config name differs
    /// (e.g. "claude-code" → "claude").
    fn api_name(&self) -> &'static str {
        self.name()
    }

    // ── Account & usage (per-source) ────────────────────────────────────────

    /// Fetch account/profile info for this source. Returns JSON.
    fn fetch_account(&self) -> Result<Value, String> {
        Err(format!("{}: fetch_account not supported", self.name()))
    }

    /// Fetch usage info for this source. Returns JSON.
    fn fetch_usage(&self) -> Result<Value, String> {
        Err(format!("{}: fetch_usage not supported", self.name()))
    }

    /// Build a normalised usage summary for the tray/overview bar.
    fn usage_summary(&self) -> Option<SourceUsageSummary> {
        None
    }

    // ── Optional capabilities ───────────────────────────────────────────────

    /// Kill a process by PID.
    /// Stop the turn `session_id` is running, without touching any other
    /// session.
    ///
    /// Fleet's stop button is otherwise pid-based, which assumes one process per
    /// session. That assumption holds for Claude Code and Codex and fails for
    /// dsh: every dsh session's turn runs inside one shared `dsh web`, so the
    /// pid on a dsh `SessionInfo` is that server's — signalling it would stop
    /// every dsh session at once and take Fleet's own server down with them.
    ///
    /// A source that overrides this is saying "route the stop button here
    /// instead of at my pid". The default refusal is what keeps the pid path in
    /// charge for the two sources where it is correct.
    fn interrupt_session(&self, _session_id: &str) -> Result<(), String> {
        Err(format!("{}: interrupt_session not supported", self.name()))
    }

    fn kill_pid(&self, _pid: u32) -> Result<(), String> {
        Err(format!("{}: kill_pid not supported", self.name()))
    }

    /// Launch a brand-new headless session for this source. Default is "not
    /// supported"; sources that can be Fleet-launched (Claude, Codex) override.
    fn spawn(
        &self,
        _spec: &SpawnSpec,
    ) -> Result<crate::session_launch::SpawnSessionResponse, String> {
        Err(format!("{}: spawn not supported", self.name()))
    }

    /// Headlessly resume an existing session for this source. Default is "not
    /// supported"; sources that can be Fleet-resumed (Claude, Codex) override.
    ///
    /// `on_exit(success)` is invoked from the reaper thread when the spawned
    /// resume process exits — the auto-resume scheduler uses it to free its
    /// concurrency slot and record backoff. Manual (untracked) resume passes a
    /// no-op. A boxed `FnOnce` (rather than a generic) keeps the trait
    /// object-safe for `dyn AgentSource`.
    fn resume(
        &self,
        _spec: &ResumeSpec,
        _on_exit: Box<dyn FnOnce(bool) + Send>,
    ) -> Result<(), String> {
        Err(format!("{}: resume not supported", self.name()))
    }

    /// Ask one side question inside a **fork** of the session at `spec.path`,
    /// blocking until the single answer turn is complete.
    ///
    /// The contract every implementation must honour (see
    /// [`crate::session_explain`] for why each clause exists):
    /// - the source session's own transcript gains no conversation record;
    /// - the fork replays the session's history so the request prefix hits the
    ///   provider's prompt cache (same model, same tool surface);
    /// - exactly one model turn — the answer is text, tools are not run;
    /// - `on_delta` receives text as it streams so the caller can show it
    ///   progressively; the final `text` is authoritative.
    fn fork_ask(
        &self,
        _spec: &ForkAskSpec,
        _on_delta: &mut dyn FnMut(&str),
    ) -> Result<ForkAskOutcome, String> {
        Err(format!(
            "{}: sessions cannot be forked for a side question",
            self.name()
        ))
    }

    /// List memory files from this source.
    fn list_memories(&self) -> Vec<WorkspaceMemory> {
        vec![]
    }

    /// Read a memory file.
    fn get_memory_content(&self, _path: &str) -> Result<String, String> {
        Err(format!("{}: get_memory_content not supported", self.name()))
    }

    /// Get memory edit history.
    fn get_memory_history(&self, _path: &str) -> Vec<MemoryHistoryEntry> {
        vec![]
    }
}

// ── Source registry & configuration ─────────────────────────────────────────

/// Per-source enable/disable config.
/// Stored in `~/.fleet/fleet-sources.json`.
///
/// ```json
/// {
///   "claude-code": { "enabled": true },
///   "codex":       { "enabled": true }
/// }
/// ```
///
/// Missing entries default to `enabled: true` — newly installed sources are
/// automatically picked up.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct SourcesConfig {
    #[serde(flatten)]
    pub sources: HashMap<String, SourceEntry>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct SourceEntry {
    pub enabled: bool,
}

impl SourcesConfig {
    /// Read the config from `~/.fleet/fleet-sources.json`.
    /// Returns default (all enabled) if the file is missing or unparseable.
    pub fn load() -> Self {
        let Some(path) = config_path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(content) => serde_json::from_str(&content).unwrap_or_default(),
            Err(_) => Self::default(),
        }
    }

    /// Write the config to `~/.fleet/fleet-sources.json`.
    pub fn save(&self) -> Result<(), String> {
        let path = config_path().ok_or("Cannot determine config path")?;
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(&path, json).map_err(|e| e.to_string())
    }

    /// Check if a source is enabled.  Missing entries → enabled by default.
    pub fn is_enabled(&self, name: &str) -> bool {
        self.sources.get(name).map(|e| e.enabled).unwrap_or(true)
    }

    /// Check if a source is enabled, accepting both config names ("claude-code")
    /// and API/short names ("claude").
    pub fn is_source_enabled(&self, name: &str) -> bool {
        let config_name = match name {
            "claude" => "claude-code",
            other => other,
        };
        self.is_enabled(config_name)
    }
}

fn config_path() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("fleet-sources.json"))
}

/// Info about a single agent source exposed to the frontend.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SourceInfo {
    pub name: String,
    pub enabled: bool,
    pub available: bool,
}

/// Build the `SourceInfo` list by merging config with availability detection.
pub fn get_sources_config_local() -> Vec<SourceInfo> {
    let config = SourcesConfig::load();

    let all_sources: Vec<(&str, bool)> = vec![
        ("claude-code", {
            let cli_exists = {
                #[cfg(unix)]
                {
                    crate::process_util::command("which")
                        .arg("claude")
                        .output()
                        .map_or(false, |o| o.status.success())
                }
                #[cfg(not(unix))]
                {
                    crate::process_util::command("where")
                        .arg("claude")
                        .output()
                        .map_or(false, |o| o.status.success())
                }
            };
            cli_exists || crate::session::get_claude_dir().map_or(false, |d| d.is_dir())
        }),
        ("codex", {
            let home = crate::session::real_home_dir();
            home.as_ref().map_or(false, |h| h.join(".codex").is_dir()) || {
                #[cfg(unix)]
                {
                    crate::process_util::command("which")
                        .arg("codex")
                        .output()
                        .map_or(false, |o| o.status.success())
                }
                #[cfg(not(unix))]
                {
                    crate::process_util::command("where")
                        .arg("codex")
                        .output()
                        .map_or(false, |o| o.status.success())
                }
            }
        }),
        // dsh. Availability is the *binary*, not a home directory: `~/.dsh`
        // exists as soon as anything writes a setting there, but this source can
        // only reach its sessions through a `dsh web` it starts itself — which is
        // also the gate [`build_sources`] applies. Reusing `is_available` keeps
        // the row's "not detected" label and the actual scan decision from ever
        // disagreeing.
        ("dsh", crate::dsh_server::is_available()),
        // Antigravity CLI. Same availability probe `build_sources` gates on.
        ("agy", crate::agy_source::is_available()),
    ];

    all_sources
        .into_iter()
        .map(|(name, available)| {
            let enabled = config.is_enabled(name);
            SourceInfo {
                name: name.to_string(),
                enabled,
                available,
            }
        })
        .collect()
}

/// Toggle a source on/off and persist to disk.
pub fn set_source_enabled_local(name: &str, enabled: bool) -> Result<(), String> {
    let mut config = SourcesConfig::load();
    config
        .sources
        .insert(name.to_string(), SourceEntry { enabled });
    config.save()?;
    if name == crate::agy_source::SOURCE_NAME {
        // agy's carriers live in shared config files; switching the source off
        // takes Fleet's entries back out of them.
        if let Err(e) = crate::agy_hooks::reconcile() {
            crate::log_debug(&format!("agy hooks reconcile: {e}"));
        }
    }
    Ok(())
}

/// Build the list of enabled agent sources based on config.
///
/// This is the single entry point used by both `LocalBackend` and `fleet serve`
/// to construct the source registry.
pub fn build_sources() -> Vec<Box<dyn AgentSource>> {
    let config = SourcesConfig::load();
    let mut sources = file_backed_sources_from_config(&config);

    // dsh (DeepSeek Harness). Gated on the binary existing, not just on the
    // config flag: this source reaches its sessions through a server it has to
    // start, so on a machine without dsh installed every poll would fail and
    // log. The other two sources read files and degrade to an empty list.
    if config.is_enabled("dsh") && crate::dsh_server::is_available() {
        sources.push(Box::new(crate::dsh_source::DshSource::new()));
    }

    // Antigravity CLI (agy). Gated on the binary or its data dir existing, so a
    // machine without agy never shows an empty source in the launcher.
    if config.is_enabled("agy") && crate::agy_source::is_available() {
        sources.push(Box::new(crate::agy_source::AgySource::new()));
    }

    sources
}

/// Sources whose scans read local transcripts without contacting a harness
/// server. Used by the Codex launch path so a stalled dsh cannot delay it.
pub fn build_file_backed_sources() -> Vec<Box<dyn AgentSource>> {
    file_backed_sources_from_config(&SourcesConfig::load())
}

fn file_backed_sources_from_config(config: &SourcesConfig) -> Vec<Box<dyn AgentSource>> {
    let mut sources: Vec<Box<dyn AgentSource>> = Vec::new();

    // Claude Code — always registered first (bare file path prefix = fallback).
    if config.is_enabled("claude-code") {
        sources.push(Box::new(crate::claude_source::ClaudeCodeSource::new()));
    }

    // Codex
    if config.is_enabled("codex") {
        sources.push(Box::new(crate::codex_source::CodexSource::new()));
    }

    sources
}

/// Launch a new session with the given `tool` ("claude" / "codex"), routing to
/// that source's [`AgentSource::spawn`]. Empty/unknown-blank `tool` defaults to
/// "claude" (older callers omitted it). Errors if the tool's source is not
/// registered (e.g. Codex disabled in `fleet-sources.json`) or doesn't support
/// spawning.
pub fn spawn_session(
    tool: &str,
    spec: &SpawnSpec,
) -> Result<crate::session_launch::SpawnSessionResponse, String> {
    // A session started from inside an incognito session is incognito too.
    if spec
        .spawned_by
        .as_deref()
        .is_some_and(crate::incognito::is_incognito)
    {
        return spawn_incognito_session(tool, spec);
    }
    spawn_session_inner(tool, spec)
}

/// [`spawn_session`] as an incognito session ([`crate::incognito`]): a fresh
/// private `CLAUDE_CONFIG_DIR`, no cross-session injections, a fenced tool
/// set. Claude Code only — any other harness is refused. The session id is
/// pre-assigned (or `spec.session_id` is used) so the marker exists before the
/// first launch reads it.
pub fn spawn_incognito_session(
    tool: &str,
    spec: &SpawnSpec,
) -> Result<crate::session_launch::SpawnSessionResponse, String> {
    let tool = normalize_tool(tool);
    if tool != "claude" {
        return Err(crate::incognito::unsupported_harness(tool));
    }
    let sid = crate::session_launch::resolve_new_session_id(spec.session_id.as_deref())?;
    crate::incognito::purge_idle();
    crate::incognito::register_new(&sid)?;
    // Recorded before the launch, as `spawn_session_inner` does for a
    // pre-signed sub-task, so the first launch already renders as a sub-task.
    if let Some(parent) = spec.spawned_by.as_deref() {
        crate::launch_spec::note_spawned_by(&sid, parent);
    }
    let spec = SpawnSpec {
        session_id: Some(sid.clone()),
        ..spec.clone()
    };
    spawn_session_inner(tool, &spec).inspect_err(|_| {
        if spec.spawned_by.is_some() {
            crate::launch_spec::forget(&sid);
        }
    })
}

fn spawn_session_inner(
    tool: &str,
    spec: &SpawnSpec,
) -> Result<crate::session_launch::SpawnSessionResponse, String> {
    let tool = normalize_tool(tool);
    let sources = sources_for_tool(tool);
    let source = find_source_by_api_name(&sources, tool)
        .ok_or_else(|| format!("agent tool '{tool}' is not available or is disabled"))?;
    // A Claude sub-task gets its id up front and its edge recorded before the
    // launch, so `claude_launch` can already tell it is a sub-task and hand it
    // the sub-task guidance. Codex mints its own thread id, so it keeps
    // learning its role from the per-turn role line only.
    let presigned;
    let mut presigned_id: Option<String> = None;
    let spec = match (tool, spec.spawned_by.as_deref(), spec.session_id.as_deref()) {
        ("claude", Some(parent), None) => {
            let sid = crate::session_launch::resolve_new_session_id(None)?;
            crate::launch_spec::note_spawned_by(&sid, parent);
            presigned_id = Some(sid.clone());
            presigned = SpawnSpec {
                session_id: Some(sid),
                ..spec.clone()
            };
            &presigned
        }
        _ => spec,
    };
    let resp = match source.spawn(spec) {
        Ok(resp) => resp,
        Err(e) => {
            // Do not leave a launch note for a session that never started.
            if let Some(sid) = &presigned_id {
                crate::launch_spec::forget(sid);
            }
            return Err(e);
        }
    };
    // Every source has written its launch note by the time `spawn` returns
    // (Codex does it before handing back the thread id), so this merge does
    // not race the source's own read-modify-write.
    if let (Some(parent), Some(sid)) = (spec.spawned_by.as_deref(), resp.session_id.as_deref()) {
        crate::launch_spec::note_spawned_by(sid, parent);
    }
    // Keep the project list current; a unit test's fake workspace must not
    // land in the developer's own registry.
    if !cfg!(test) {
        if let Err(e) = crate::project_registry::ensure(&spec.workspace_path) {
            crate::log_debug(&format!("project registry: {e}"));
        }
    }
    Ok(resp)
}

/// Launch a new session that *replaces* `replaced_session` (plan revive,
/// finish-button continue). Refused while anything still drives or plans to
/// bring back the replaced session — see [`crate::session_driver::decide`].
pub fn spawn_takeover(
    tool: &str,
    spec: &SpawnSpec,
    replaced_session: &str,
    driver: crate::session_driver::Driver,
) -> Result<crate::session_launch::SpawnSessionResponse, String> {
    crate::session_driver::acquire_takeover(replaced_session, driver)
        .map_err(|r| format!("drive lease: {r}"))?;
    spawn_session(tool, spec)
}

/// Resume an existing session with the given `tool`, routing to that source's
/// [`AgentSource::resume`]. Accepts both api names ("claude"/"codex") and
/// config/`agent_source` names ("claude-code"); blank defaults to "claude"
/// (older callers omitted it). `on_exit(success)` fires when the resume process
/// exits (no-op box for untracked manual resume). Errors if the tool's source
/// is not registered or doesn't support resuming.
///
/// Every resume in Fleet goes through here, so this is where the drive lease is
/// enforced: `driver` says who is asking, and the resume is refused (with a
/// `drive lease:` error, logged) when another driver holds the session. The
/// lease rides inside `on_exit` and is released when the process exits — or
/// immediately when the source fails and drops the callback unrun.
pub fn resume_session(
    tool: &str,
    spec: &ResumeSpec,
    driver: crate::session_driver::Driver,
    on_exit: Box<dyn FnOnce(bool) + Send>,
) -> Result<(), String> {
    resume_session_with_pending(tool, spec, driver, None, on_exit)
}

/// [`resume_session`] for a mechanism that registered a pending intent on the
/// session and is now acting on it: its own intent does not block it.
pub fn resume_session_with_pending(
    tool: &str,
    spec: &ResumeSpec,
    driver: crate::session_driver::Driver,
    own_pending: Option<&str>,
    on_exit: Box<dyn FnOnce(bool) + Send>,
) -> Result<(), String> {
    let tool = normalize_tool(tool);
    let sources = sources_for_tool(tool);
    let source = find_source_by_api_name(&sources, tool)
        .ok_or_else(|| format!("agent tool '{tool}' is not available or is disabled"))?;
    refuse_if_retired(&spec.session_id, driver)?;
    if spec.rewind_from_refusal.is_some() {
        // Only Claude Code can resume from an earlier point of the chain.
        if tool != "claude" {
            return Err(format!("rewinding past a refusal is not supported for '{tool}'"));
        }
        if spec.prompt.trim().is_empty() {
            return Err("rewinding past a refusal needs a new request to send".to_string());
        }
    }
    let lease = match crate::session_driver::acquire(&spec.session_id, driver, own_pending) {
        Ok(lease) => lease,
        Err(refusal) if manual_may_end_idle_turn(driver, &refusal) => {
            end_idle_turn_then_acquire(&spec.session_id, driver, own_pending, refusal)?
        }
        Err(refusal) => return Err(format!("drive lease: {refusal}")),
    };
    // Whatever brings the session back delivers what was queued for it, so a
    // message sent while the session sat rate-limited or errored rides the
    // first resume instead of waiting for a turn to end idle. Taken only once
    // the lease is ours, and put back if the spawn never starts.
    let folded = crate::pending_message::fold_into_resume(&spec.session_id, &spec.prompt);
    let folded_spec;
    let spec = match &folded {
        Some((prompt, _)) => {
            folded_spec = ResumeSpec {
                prompt: prompt.clone(),
                ..spec.clone()
            };
            &folded_spec
        }
        None => spec,
    };
    let result = source.resume(
        spec,
        Box::new(move |success| {
            drop(lease);
            on_exit(success);
        }),
    );
    if let Some((_, f)) = folded {
        match &result {
            Ok(()) => f.commit(),
            Err(_) => f.restore(),
        }
    }
    result
}

/// How long a manual resume waits for an idle turn it ended to exit. The CLI
/// takes about three seconds on SIGTERM; `kill_pid_tree` escalates at two.
const END_IDLE_EXIT_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// A turn whose process outlives its `result` (waiting on a background
/// command that never exits) holds the lease of whoever started it, so the
/// boss's own retry is refused while nothing visibly happens. Only a manual
/// resume may end such a turn; automatic drivers keep waiting.
fn manual_may_end_idle_turn(
    driver: crate::session_driver::Driver,
    refusal: &crate::session_driver::Refusal,
) -> bool {
    use crate::session_driver::Refusal;
    driver.class == crate::session_driver::DriverClass::Manual
        && matches!(refusal, Refusal::Running { .. } | Refusal::ProcessAlive)
}

fn end_idle_turn_then_acquire(
    session_id: &str,
    driver: crate::session_driver::Driver,
    own_pending: Option<&str>,
    refusal: crate::session_driver::Refusal,
) -> Result<crate::session_driver::Lease, String> {
    if let Err(e) = crate::claude_host::end_idle_turn(session_id) {
        crate::log_debug(&format!("resume_session: {session_id} not ended ({e}); {refusal}"));
        return Err(format!("drive lease: {refusal}"));
    }
    crate::log_debug(&format!("resume_session: ended idle turn of {session_id} for {}", driver.mechanism));
    let deadline = std::time::Instant::now() + END_IDLE_EXIT_WAIT;
    while crate::parked::session_alive(session_id) && std::time::Instant::now() < deadline {
        std::thread::sleep(std::time::Duration::from_millis(200));
    }
    crate::session_driver::acquire(session_id, driver, own_pending).map_err(|r| format!("drive lease: {r}"))
}

/// Prefix of the error [`resume_session`] returns for a retired session.
/// Callers carrying something the new owner should see (a watch event, a card
/// answer) re-send it through [`crate::pending_message::enqueue`], which
/// re-addresses it to the live end of the succession.
pub const RETIRED_ERR_PREFIX: &str = "retired:";

/// An automatic resume of a session someone else took over (handoff, plan
/// revive) would run a second agent on the work next to its successor. Only
/// the boss may still do that on purpose; the front ends warn first.
fn refuse_if_retired(session_id: &str, driver: crate::session_driver::Driver) -> Result<(), String> {
    if driver.class == crate::session_driver::DriverClass::Manual {
        return Ok(());
    }
    match crate::session_driver::live_end(session_id) {
        Some(end) => {
            let msg = format!("{RETIRED_ERR_PREFIX} session {session_id} was taken over by {end}");
            crate::log_debug(&format!("resume_session: refused {}: {msg}", driver.mechanism));
            Err(msg)
        }
        None => Ok(()),
    }
}

/// The front ends' gate before a manual resume: a retired session is refused
/// with a [`RETIRED_ERR_PREFIX`] error naming its successor unless the boss
/// already confirmed (`allow_retired`). The front end shows "taken over by X,
/// continue anyway?" and resends with the flag; the dispatcher itself lets
/// every manual resume through.
pub fn guard_manual_resume(session_id: &str, allow_retired: bool) -> Result<(), String> {
    if allow_retired {
        return Ok(());
    }
    match crate::session_driver::live_end(session_id) {
        Some(end) => Err(format!("{RETIRED_ERR_PREFIX} session {session_id} was taken over by {end}")),
        None => Ok(()),
    }
}

fn sources_for_tool(tool: &str) -> Vec<Box<dyn AgentSource>> {
    // Claude and Codex both launch from local files. Do not probe or construct
    // the dsh source while dispatching either harness.
    if matches!(tool, "claude" | "codex") {
        build_file_backed_sources()
    } else {
        build_sources()
    }
}

/// Normalise a caller-supplied tool string to a source api name. Blank →
/// "claude"; the config name "claude-code" → its api name "claude" (the resume
/// path receives `SessionInfo::agent_source`, which uses config names). Other
/// values (e.g. "codex") pass through unchanged.
pub(crate) fn normalize_tool(tool: &str) -> &str {
    match tool.trim() {
        "" | "claude-code" => "claude",
        t => t,
    }
}

// ── model → source routing ───────────────────────────────────────────────────

/// The agent source a model spec names, decided by the *shape* of the spec.
///
/// Fleet stores one plain model string per launch, but each harness spells its
/// selection differently, and three of those spellings are unambiguous:
///
/// - `profile:<name>` — Codex's marker for a profile-v2 file
///   (`codex_launch::push_model_args` splits it into `-p <name>`).
/// - `<provider>/<model>` — dsh's provider-scoped id
///   (`dsh_source::split_model`; e.g. `openrouter/anthropic/claude-opus-5`).
/// - `claude…` / a bare Claude alias, optionally with a `[1m]` context suffix.
/// - `gpt…` — Codex's own catalog (`gpt-6-astra`, `gpt-5.6-sol`, …).
/// - `agy:<id>` — any id served by the Antigravity CLI, and bare `gemini-…`
///   (Gemini models are only reachable through agy). agy also serves
///   `claude-*` / `gpt-oss-*` ids; bare, those keep their own harness.
///
/// Returns config/`agent_source` names ("claude-code" / "codex" / "dsh" / "agy").
/// `None` means "not recognisable" — a third-party id served through a Codex
/// provider block, say — and callers must then keep whatever source they
/// already had rather than guess.
pub fn source_for_model(model: &str) -> Option<&'static str> {
    let m = model.trim();
    if m.is_empty() {
        return None;
    }
    if m.starts_with("profile:") {
        return Some("codex");
    }
    // Before the Claude/Codex shapes: agy also serves `claude-*` and `gpt-oss-*`
    // ids, which only reach agy when written with the explicit `agy:` prefix.
    if crate::agy_source::is_agy_model(m) {
        return Some(crate::agy_source::SOURCE_NAME);
    }
    if m.contains('/') {
        return Some("dsh");
    }
    // `claude-opus-5[1m]` — the bracketed context suffix is Fleet's, not part of
    // any model id, and it rides along on the spec string.
    let base = m.split('[').next().unwrap_or(m).trim().to_ascii_lowercase();
    let claude_alias = ["opus", "sonnet", "haiku", "fable"]
        .iter()
        .any(|a| base == *a || base.starts_with(&format!("{a}-")));
    if base.starts_with("claude") || claude_alias {
        return Some("claude-code");
    }
    if base.starts_with("gpt") {
        return Some("codex");
    }
    None
}

/// Where a successor launch (handoff / schedule / loop / watch) should run,
/// after reconciling the inherited context with an explicit model override.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchRoute {
    /// Config/`agent_source` name the successor must be spawned with.
    pub agent_source: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    /// The source the launch was moved *away* from, set only when the model
    /// override changed harness. Callers surface it so the agent sees that
    /// naming another harness's model re-pointed the whole launch.
    pub switched_from: Option<String>,
}

impl LaunchRoute {
    /// A clause naming the harness switch, for the "ok: …" line the CLI and the
    /// MCP tools print back. Empty when nothing was re-pointed, so callers can
    /// splice it in unconditionally.
    ///
    /// The agent asked for a model and got a different *tool* than the one it is
    /// running on; saying so is what keeps that from looking like a silent
    /// mis-launch when the successor shows up as a Codex session.
    pub fn switch_note(&self) -> String {
        match &self.switched_from {
            None => String::new(),
            Some(from) => format!(
                "（模型 {} 属于 {}，已从 {} 改为用 {} 启动）",
                self.model.as_deref().unwrap_or_default(),
                self.agent_source,
                from,
                self.agent_source
            ),
        }
    }
}

/// The spawn knobs a stored schedule or loop record carries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SpawnKnobs {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub agent_source: Option<String>,
}

/// Apply an edit to a stored record's spawn knobs (shared by `schedule::update`
/// and `agent_loop::update`). For each field `None` leaves it, `Some("")` (or
/// whitespace) clears it back to "inherit the CLI default", `Some(x)` sets it.
///
/// A new model that belongs to another harness re-points the record at that
/// harness — otherwise the fired session would be launched by the old tool with
/// a model it cannot serve ("model not found"). Only when the caller did not
/// name a source itself: the desktop editor sends tool and model together, and
/// its choice wins. On such a switch a carried-over effort is cleared (it may
/// not exist on the new ladder); an effort named in the same edit still wins.
pub fn apply_knob_update(
    knobs: &mut SpawnKnobs,
    model: Option<&str>,
    effort: Option<&str>,
    agent_source: Option<&str>,
) {
    let norm = |s: &str| {
        let t = s.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    if let Some(m) = model {
        knobs.model = norm(m);
        if agent_source.is_none() {
            let target = knobs
                .model
                .as_deref()
                .and_then(source_for_model)
                .filter(|t| {
                    normalize_tool(t)
                        != normalize_tool(knobs.agent_source.as_deref().unwrap_or("claude-code"))
                });
            if let Some(target) = target {
                knobs.agent_source = Some(target.to_string());
                knobs.effort = None;
            }
        }
    }
    if let Some(e) = effort {
        knobs.effort = norm(e);
    }
    if let Some(s) = agent_source {
        knobs.agent_source = norm(s);
    }
}

/// Resolve the launch route for a successor created from `ctx`.
///
/// The override rule the CLI and the MCP tools both used to open-code was
/// `flag.or(ctx.model)` plus "source = whatever this session runs on". That
/// silently mis-routes the one case where the flag exists at all: a Claude
/// session asking for `--model gpt-5.6-sol` got a *Claude* successor launched
/// with `--model gpt-5.6-sol`, which dies on "model not found". A model spec
/// that unambiguously names another harness re-points the launch at that
/// harness instead.
///
/// Effort survives a harness switch, mapped onto the target model's ladder by
/// [`crate::model_catalog::map_effort`]. This used to be a flat drop, justified
/// by "the ladders differ (Claude has `xhigh`/`max`, Codex has `minimal`)" —
/// which the Codex model cache contradicts: every listed Codex model supports
/// `xhigh` and `max`, and none offers `minimal`. The drop was therefore
/// resetting a deliberate `xhigh` session to Codex's `medium` default on every
/// cross-harness handoff, loop and schedule. Effort is only dropped now when
/// the target's ladder is genuinely unknown (a dsh provider-scoped id, a Codex
/// profile marker).
pub fn route_launch(
    ctx: &crate::session::LaunchContext,
    model_flag: Option<&str>,
    effort_flag: Option<&str>,
) -> Result<LaunchRoute, String> {
    route_launch_with(ctx, model_flag, effort_flag, |tool| {
        find_source_by_api_name(&build_sources(), tool).is_some()
    })
}

/// [`route_launch`] against an injectable availability probe, so tests decide
/// which sources exist instead of inheriting the developer's
/// `fleet-sources.json` and installed binaries.
pub fn route_launch_with(
    ctx: &crate::session::LaunchContext,
    model_flag: Option<&str>,
    effort_flag: Option<&str>,
    is_available: impl Fn(&str) -> bool,
) -> Result<LaunchRoute, String> {
    let clean = |s: Option<&str>| {
        s.map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let model_flag = clean(model_flag);
    let effort_flag = clean(effort_flag);
    // With no source on the env, the session's own model is better evidence of
    // its harness than the historical Claude default: a process that lost
    // `FLEET_AGENT_SOURCE` on the way (Codex's MCP children did) would otherwise
    // relay a `gpt-*` session to `claude --model gpt-*`.
    let inherited = clean(ctx.source.as_deref())
        .or_else(|| {
            ctx.model
                .as_deref()
                .and_then(source_for_model)
                .map(str::to_string)
        })
        .unwrap_or_else(|| "claude-code".to_string());
    let model = model_flag.clone().or_else(|| ctx.model.clone());

    let target = model_flag
        .as_deref()
        .and_then(source_for_model)
        .filter(|t| normalize_tool(t) != normalize_tool(&inherited));
    let Some(target) = target else {
        return Ok(LaunchRoute {
            agent_source: inherited,
            model,
            effort: effort_flag.or_else(|| ctx.effort.clone()),
            switched_from: None,
        });
    };
    if !is_available(normalize_tool(target)) {
        return Err(format!(
            "model '{}' belongs to the '{}' agent source, but that source is not available here \
             (not installed, or disabled in ~/.fleet/fleet-sources.json). Enable/install it, or \
             name a '{}' model instead.",
            model.as_deref().unwrap_or_default(),
            target,
            inherited
        ));
    }
    // An explicitly named effort is the caller's own call and rides along
    // verbatim. An *inherited* one is mapped onto the target model's ladder
    // instead of being dropped: the ladders overlap far more than this code
    // used to assume (see `model_catalog`), so dropping it silently reset a
    // deliberate `xhigh` session to the new harness's default.
    let effort = match effort_flag {
        Some(e) => Some(e),
        None => ctx
            .effort
            .as_deref()
            .and_then(|e| {
                model
                    .as_deref()
                    .and_then(|m| crate::model_catalog::map_effort(e, m))
            })
            .map(str::to_string),
    };
    Ok(LaunchRoute {
        agent_source: target.to_string(),
        model,
        effort,
        switched_from: Some(inherited),
    })
}

/// Find a source by its API name (e.g. "claude", "codex").
pub fn find_source_by_api_name<'a>(
    sources: &'a [Box<dyn AgentSource>],
    api_name: &str,
) -> Option<&'a dyn AgentSource> {
    sources
        .iter()
        .find(|s| s.api_name() == api_name)
        .map(|s| s.as_ref())
}

/// Find the source that handles a given path/URI by matching URI prefix.
/// Stop the turn running in the session at `path`, through whichever source
/// owns it.
///
/// The counterpart to the pid-based stop for sources that have no per-session
/// process. Errors when no source claims the path, or when the owning source
/// has no per-session interrupt — in which case the caller should be signalling
/// the pid instead, and the error says so rather than silently doing nothing.
pub fn interrupt_session_at(path: &str) -> Result<(), String> {
    let sources = build_sources();
    let source = find_source_for_path(&sources, path)
        .ok_or_else(|| format!("no agent source owns {path}"))?;
    source.interrupt_session(path)
}

/// How long a session stays in the scanned list after its last activity, for
/// every source. Sources must agree: a sub-task on one harness that outlives
/// the parent task on another (because the parent's source aged it out first)
/// has no parent row, and the task list promotes it to a top-level task.
pub const SCAN_MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

/// Drop sessions whose last activity is older than [`SCAN_MAX_AGE`]. For
/// sources that cannot age sessions out before building them (agy, dsh).
/// A session with no known activity time (0) or a running turn is kept.
pub fn drop_aged_out(sessions: Vec<SessionInfo>, now_ms: u64) -> Vec<SessionInfo> {
    let max_ms = SCAN_MAX_AGE.as_millis() as u64;
    sessions
        .into_iter()
        .filter(|s| {
            s.last_activity_ms == 0
                || s.status == crate::session::SessionStatus::Active
                || now_ms.saturating_sub(s.last_activity_ms) <= max_ms
        })
        .collect()
}

/// [`drop_aged_out`] against the wall clock.
pub fn drop_aged_out_now(sessions: Vec<SessionInfo>) -> Vec<SessionInfo> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0);
    drop_aged_out(sessions, now_ms)
}

/// Trailing messages re-sent by the default `tail_incremental` of a source
/// with no file on disk whenever that window changes.
pub const FILELESS_TAIL_WINDOW: usize = 60;

/// Keep tail cursors inside JavaScript's exact-integer range: every client
/// parses `newOffset` as a JS number and echoes it back, so a full 64-bit
/// hash would come back rounded and never match again.
pub const JS_SAFE_CURSOR_MASK: u64 = (1 << 53) - 1;

/// Change fingerprint of a message window, as a non-zero JS-safe cursor
/// (zero stays free to mean "no cursor yet").
pub fn window_fingerprint(window: &[Value]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    window.len().hash(&mut h);
    for msg in window {
        msg.to_string().hash(&mut h);
    }
    (h.finish() & JS_SAFE_CURSOR_MASK) | 1
}

pub fn find_source_for_path<'a>(
    sources: &'a [Box<dyn AgentSource>],
    path: &str,
) -> Option<&'a dyn AgentSource> {
    // Try non-empty prefixes first (most specific match).
    for source in sources {
        let prefix = source.uri_prefix();
        if !prefix.is_empty() && path.starts_with(prefix) {
            return Some(source.as_ref());
        }
    }
    // Fall back to the source with empty prefix (Claude Code = bare file paths).
    for source in sources {
        if source.uri_prefix().is_empty() {
            return Some(source.as_ref());
        }
    }
    None
}

// ── Shared helpers ──────────────────────────────────────────────────────────

/// Fetch usage summaries from all available sources via trait dispatch.
/// All network I/O happens here, outside any Mutex guard.
pub fn fetch_usage_summaries_from_sources(
    sources: &[Box<dyn AgentSource>],
) -> Vec<SourceUsageSummary> {
    sources
        .iter()
        .filter(|s| s.is_available())
        .filter_map(|s| s.usage_summary())
        .collect()
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drop_aged_out_keeps_recent_running_and_undated_sessions() {
        use crate::session::SessionStatus;
        let day = 24 * 3600 * 1000;
        let now = 100 * day;
        let mk = |id: &str, last: u64, status: SessionStatus| SessionInfo {
            id: id.into(),
            last_activity_ms: last,
            status,
            ..Default::default()
        };
        let kept: Vec<String> = drop_aged_out(
            vec![
                mk("recent", now - 6 * day, SessionStatus::Idle),
                mk("old", now - 8 * day, SessionStatus::Idle),
                mk("old-running", now - 8 * day, SessionStatus::Active),
                mk("undated", 0, SessionStatus::Idle),
            ],
            now,
        )
        .into_iter()
        .map(|s| s.id)
        .collect();
        assert_eq!(kept, ["recent", "old-running", "undated"]);
    }

    #[test]
    fn file_backed_sources_never_include_dsh() {
        let mut config = SourcesConfig::default();
        config
            .sources
            .insert("dsh".into(), SourceEntry { enabled: true });
        let names: Vec<_> = file_backed_sources_from_config(&config)
            .iter()
            .map(|source| source.name())
            .collect();
        assert_eq!(names, vec!["claude-code", "codex"]);

        config
            .sources
            .insert("codex".into(), SourceEntry { enabled: false });
        let names: Vec<_> = file_backed_sources_from_config(&config)
            .iter()
            .map(|source| source.name())
            .collect();
        assert_eq!(names, vec!["claude-code"]);
    }
    /// A `LaunchContext` for a session running `source` on `model`.
    fn ctx(source: &str, model: &str, effort: &str) -> crate::session::LaunchContext {
        crate::session::LaunchContext {
            shell_cwd: "/ws".into(),
            workspace: "/ws".into(),
            model: (!model.is_empty()).then(|| model.to_string()),
            effort: (!effort.is_empty()).then(|| effort.to_string()),
            source: (!source.is_empty()).then(|| source.to_string()),
        }
    }

    /// Every source exists — the common machine, and what isolates the routing
    /// decision from availability.
    fn all_available(_: &str) -> bool {
        true
    }

    /// Each harness spells its model selection differently, and three of those
    /// spellings are unambiguous. A spec Fleet cannot place (a third-party id
    /// behind a Codex provider block) must stay unplaced rather than be guessed.
    #[test]
    fn model_specs_name_their_harness() {
        for m in [
            "claude-opus-5",
            "claude-opus-5[1m]",
            "opus",
            "sonnet-4-6",
            "  fable  ",
        ] {
            assert_eq!(source_for_model(m), Some("claude-code"), "{m}");
        }
        for m in ["gpt-5.6-sol", "gpt-6-astra", "profile:deepseek-flash"] {
            assert_eq!(source_for_model(m), Some("codex"), "{m}");
        }
        for m in [
            "deepseek-official/deepseek-v4-pro",
            "openrouter/anthropic/claude-opus-5",
        ] {
            assert_eq!(source_for_model(m), Some("dsh"), "{m}");
        }
        for m in ["", "   ", "my-finetune-v3"] {
            assert_eq!(source_for_model(m), None, "{m}");
        }
    }

    /// agy serves Gemini, Claude and GPT-OSS ids. Bare `gemini-*` can only mean
    /// agy; bare `claude-*` / `gpt-*` keep their own harness, so reaching those
    /// through agy needs the explicit `agy:` prefix (ids from `agy models`).
    #[test]
    fn agy_routing_needs_the_prefix_except_for_gemini() {
        for m in [
            "gemini-4-neon",
            "gemini-4-neon-high",
            "gemini-4-carbon",
            "gemini-3.8-flash-low",
            "Gemini-4-Argon-Medium",
            "gemini-pro-orchestrator",
            "gemini-pro-orchestrator-neon",
            "agy:gemini-4-neon",
            "agy:gemini-4-neon-high",
            "agy:claude-opus-5-5",
            "agy:claude-sonnet-5-5",
            "agy:claude-opus-5-5-high",
            "agy:gpt-oss-120b-medium",
        ] {
            assert_eq!(source_for_model(m), Some("agy"), "{m}");
        }
        assert_eq!(source_for_model("claude-opus-5-5-high"), Some("claude-code"));
        assert_eq!(source_for_model("claude-sonnet-5-5"), Some("claude-code"));
        assert_eq!(source_for_model("gpt-oss-120b-medium"), Some("codex"));
        assert_eq!(source_for_model("gpt-6.2-sol"), Some("codex"));

        let route = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "xhigh"),
            Some("agy:claude-opus-5-5"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(route.agent_source, "agy");
        assert_eq!(route.switched_from.as_deref(), Some("claude-code"));
        // agy's Claude Opus 5.5 tops out at `high`, so inherited `xhigh` clamps down.
        assert_eq!(route.effort.as_deref(), Some("high"));

        let neon_route = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "max"),
            Some("gemini-4-neon"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(neon_route.agent_source, "agy");
        assert_eq!(neon_route.effort.as_deref(), Some("xhigh"));

        let orch_route = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "high"),
            Some("gemini-pro-orchestrator"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(orch_route.agent_source, "agy");
        assert_eq!(orch_route.effort, None);
    }

    /// The bug this routing exists for: a Claude session naming a Codex model
    /// used to keep `agent_source = claude-code`, so the successor was launched
    /// as `claude --model gpt-5.6-sol` and died on "model not found". The model
    /// override must re-point the whole launch at the harness that owns it.
    #[test]
    fn explicit_cross_harness_model_repoints_the_launch() {
        let route = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "xhigh"),
            Some("gpt-5.6-sol"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(route.agent_source, "codex");
        assert_eq!(route.model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(route.switched_from.as_deref(), Some("claude-code"));
        // `xhigh` *is* on Sol's ladder (verified against the Codex model
        // cache), so the inherited level rides along. This assertion used to
        // read `None` on the belief that Codex tops out at `high`; that belief
        // was demoting every deliberate `xhigh` session to Codex's `medium`
        // default on the way across.
        assert_eq!(route.effort.as_deref(), Some("xhigh"));
    }

    /// Inheriting onto a shorter ladder clamps rather than drops. `gpt-5.5` is
    /// the one listed Codex model that really does stop below `max`.
    #[test]
    fn inherited_effort_clamps_onto_a_shorter_target_ladder() {
        let route = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "max"),
            Some("gpt-5.5"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(route.agent_source, "codex");
        assert_eq!(route.effort.as_deref(), Some("xhigh"));
    }

    /// A target whose ladder is the host's business (a dsh provider-scoped id)
    /// still drops the inherited effort — mapping it would mean inventing a
    /// ladder for someone else's provider block.
    #[test]
    fn inherited_effort_is_dropped_for_an_unknown_ladder() {
        let route = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "xhigh"),
            Some("openrouter/anthropic/claude-opus-5"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(route.agent_source, "dsh");
        assert_eq!(route.effort, None);
    }

    /// The reverse direction, and dsh, route the same way.
    #[test]
    fn codex_session_can_name_a_claude_or_dsh_model() {
        let to_claude = route_launch_with(
            &ctx("codex", "gpt-5.6-sol", "medium"),
            Some("claude-opus-5[1m]"),
            Some("max"),
            all_available,
        )
        .unwrap();
        assert_eq!(to_claude.agent_source, "claude-code");
        assert_eq!(to_claude.model.as_deref(), Some("claude-opus-5[1m]"));
        // An explicitly named effort is the caller's call and survives the switch.
        assert_eq!(to_claude.effort.as_deref(), Some("max"));

        let to_dsh = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "high"),
            Some("deepseek-official/deepseek-v4-pro"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(to_dsh.agent_source, "dsh");
    }

    /// Same-harness and unrecognisable models leave the inherited source alone,
    /// and effort keeps being inherited — the pre-existing behaviour every
    /// non-cross-harness relay depends on.
    #[test]
    fn same_harness_and_unknown_models_keep_the_inherited_source() {
        let same = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "high"),
            Some("claude-fable-5-1"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(same.agent_source, "claude-code");
        assert_eq!(same.effort.as_deref(), Some("high"));
        assert_eq!(same.switched_from, None);

        let unknown = route_launch_with(
            &ctx("codex", "gpt-5.6-sol", "medium"),
            Some("my-finetune-v3"),
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(unknown.agent_source, "codex");
        assert_eq!(unknown.model.as_deref(), Some("my-finetune-v3"));
        assert_eq!(unknown.effort.as_deref(), Some("medium"));

        // No override at all: pure inheritance, including a blank source that
        // falls back to the historical Claude default.
        let inherited =
            route_launch_with(&ctx("", "claude-opus-5", "high"), None, None, all_available)
                .unwrap();
        assert_eq!(inherited.agent_source, "claude-code");
        assert_eq!(inherited.model.as_deref(), Some("claude-opus-5"));
    }

    /// The 2026-09-28 mis-launch: a Codex session's `fleet mcp` saw no
    /// `FLEET_AGENT_SOURCE`, inherited `gpt-6-astra` from the transcript, and
    /// relayed to `claude --model gpt-6-astra`. A blank source must be inferred
    /// from the inherited model, not defaulted to Claude.
    #[test]
    fn blank_source_is_inferred_from_the_inherited_model() {
        let codex = route_launch_with(&ctx("", "gpt-6-astra", "high"), None, None, all_available)
            .unwrap();
        assert_eq!(codex.agent_source, "codex");
        assert_eq!(codex.model.as_deref(), Some("gpt-6-astra"));
        assert_eq!(codex.switched_from, None);

        let dsh = route_launch_with(
            &ctx("", "deepseek-official/deepseek-flash", "high"),
            None,
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(dsh.agent_source, "dsh");

        // An unrecognisable model still falls back to Claude.
        let unknown =
            route_launch_with(&ctx("", "my-finetune-v3", "high"), None, None, all_available)
                .unwrap();
        assert_eq!(unknown.agent_source, "claude-code");

        // An explicit source is never second-guessed by the model.
        let explicit = route_launch_with(
            &ctx("codex", "my-finetune-v3", "high"),
            None,
            None,
            all_available,
        )
        .unwrap();
        assert_eq!(explicit.agent_source, "codex");
    }

    /// Routing to a harness this machine cannot spawn must fail at registration
    /// with a readable reason, not spawn-time — a handoff that errors when the
    /// Stop hook fires leaves the work with no successor and nobody watching.
    #[test]
    fn routing_to_an_unavailable_harness_fails_loudly() {
        let err = route_launch_with(
            &ctx("claude-code", "claude-opus-5", "high"),
            Some("gpt-5.6-sol"),
            None,
            |tool| tool != "codex",
        )
        .unwrap_err();
        assert!(err.contains("codex"), "{err}");
        assert!(err.contains("gpt-5.6-sol"), "{err}");
    }

    /// A configurable mock for unit-testing code that accepts `dyn AgentSource`.
    pub struct MockAgentSource {
        pub name: &'static str,
        pub api_name: &'static str,
        pub uri_prefix: &'static str,
        pub available: bool,
        pub sessions: Vec<SessionInfo>,
        pub messages: Result<Vec<Value>, String>,
        pub account: Result<Value, String>,
        pub usage: Result<Value, String>,
        pub summary: Option<SourceUsageSummary>,
    }

    impl MockAgentSource {
        /// Create a minimal mock with sensible defaults.
        pub fn new(name: &'static str, api_name: &'static str, uri_prefix: &'static str) -> Self {
            Self {
                name,
                api_name,
                uri_prefix,
                available: true,
                sessions: vec![],
                messages: Ok(vec![]),
                account: Err("not configured".into()),
                usage: Err("not configured".into()),
                summary: None,
            }
        }

        pub fn with_account(mut self, val: Value) -> Self {
            self.account = Ok(val);
            self
        }

        pub fn with_usage(mut self, val: Value) -> Self {
            self.usage = Ok(val);
            self
        }

        pub fn with_summary(mut self, s: SourceUsageSummary) -> Self {
            self.summary = Some(s);
            self
        }

        pub fn unavailable(mut self) -> Self {
            self.available = false;
            self
        }
    }

    impl AgentSource for MockAgentSource {
        fn name(&self) -> &'static str {
            self.name
        }
        fn api_name(&self) -> &'static str {
            self.api_name
        }
        fn uri_prefix(&self) -> &'static str {
            self.uri_prefix
        }
        fn is_available(&self) -> bool {
            self.available
        }
        fn scan_sessions(&self) -> Vec<SessionInfo> {
            self.sessions.clone()
        }
        fn get_messages(&self, _path: &str) -> Result<Vec<Value>, String> {
            self.messages.clone()
        }
        fn watch_strategy(&self) -> WatchStrategy {
            WatchStrategy::Poll(Duration::from_secs(5))
        }
        fn fetch_account(&self) -> Result<Value, String> {
            self.account.clone()
        }
        fn fetch_usage(&self) -> Result<Value, String> {
            self.usage.clone()
        }
        fn usage_summary(&self) -> Option<SourceUsageSummary> {
            self.summary.clone()
        }
    }

    fn make_sources() -> Vec<Box<dyn AgentSource>> {
        vec![
            Box::new(
                MockAgentSource::new("claude-code", "claude", "")
                    .with_account(json!({"plan": "max"}))
                    .with_usage(json!({"plan": "max", "utilization": 0.5})),
            ),
            Box::new(
                MockAgentSource::new("codex", "codex", "codex://")
                    .with_account(json!({"email": "test@example.com"}))
                    .with_usage(json!({"planType": "plus"})),
            ),
        ]
    }

    #[test]
    fn find_source_by_api_name_returns_correct_source() {
        let sources = make_sources();

        let claude = find_source_by_api_name(&sources, "claude");
        assert!(claude.is_some());
        assert_eq!(claude.unwrap().name(), "claude-code");

        let codex = find_source_by_api_name(&sources, "codex");
        assert!(codex.is_some());
        assert_eq!(codex.unwrap().name(), "codex");

        assert!(find_source_by_api_name(&sources, "nonexistent").is_none());
    }

    #[test]
    fn find_source_for_path_matches_uri_prefix() {
        let sources = make_sources();

        // codex:// prefix should match codex source
        let codex = find_source_for_path(&sources, "codex://session1");
        assert!(codex.is_some());
        assert_eq!(codex.unwrap().name(), "codex");

        // bare path falls back to claude-code (empty prefix)
        let claude = find_source_for_path(&sources, "/home/user/.claude/projects/foo.jsonl");
        assert!(claude.is_some());
        assert_eq!(claude.unwrap().name(), "claude-code");
    }

    #[test]
    fn fetch_account_dispatches_via_trait() {
        let sources = make_sources();

        let claude = find_source_by_api_name(&sources, "claude").unwrap();
        let result = claude.fetch_account();
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["plan"], "max");

        let codex = find_source_by_api_name(&sources, "codex").unwrap();
        let result = codex.fetch_account();
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["email"], "test@example.com");
    }

    #[test]
    fn fetch_usage_dispatches_via_trait() {
        let sources = make_sources();

        let claude = find_source_by_api_name(&sources, "claude").unwrap();
        let result = claude.fetch_usage();
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["utilization"], 0.5);

        let codex = find_source_by_api_name(&sources, "codex").unwrap();
        let result = codex.fetch_usage();
        assert!(result.is_ok());
        assert_eq!(result.unwrap()["planType"], "plus");
    }

    #[test]
    fn usage_summary_filters_unavailable_sources() {
        let sources: Vec<Box<dyn AgentSource>> = vec![
            Box::new(MockAgentSource::new("source-a", "a", "a://").with_summary(
                SourceUsageSummary {
                    source: "a".into(),
                    plan: Some("pro".into()),
                    bars: vec![],
                    balances: vec![],
                    usage_source: None,
                    email: None,
                },
            )),
            Box::new(
                MockAgentSource::new("source-b", "b", "b://")
                    .unavailable()
                    .with_summary(SourceUsageSummary {
                        source: "b".into(),
                        plan: Some("free".into()),
                        bars: vec![],
                        balances: vec![],
                        usage_source: None,
                        email: None,
                    }),
            ),
            Box::new(
                MockAgentSource::new("source-c", "c", "c://"), // available but no summary
            ),
        ];

        let summaries: Vec<SourceUsageSummary> = sources
            .iter()
            .filter(|s| s.is_available())
            .filter_map(|s| s.usage_summary())
            .collect();

        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].source, "a");
    }

    #[test]
    fn api_name_defaults_to_name() {
        let mock = MockAgentSource {
            name: "test-source",
            api_name: "test-source", // same as name
            uri_prefix: "test://",
            available: true,
            sessions: vec![],
            messages: Ok(vec![]),
            account: Err("n/a".into()),
            usage: Err("n/a".into()),
            summary: None,
        };
        assert_eq!(mock.api_name(), mock.name());
    }

    #[test]
    fn api_name_can_differ_from_name() {
        let sources = make_sources();
        let claude = find_source_by_api_name(&sources, "claude").unwrap();
        assert_eq!(claude.name(), "claude-code");
        assert_eq!(claude.api_name(), "claude");
    }

    #[test]
    fn sources_config_missing_entry_defaults_enabled() {
        let config = SourcesConfig::default();
        assert!(config.is_enabled("claude-code"));
        assert!(config.is_enabled("nonexistent"));
    }

    #[test]
    fn sources_config_is_source_enabled_maps_claude() {
        let mut config = SourcesConfig::default();
        config
            .sources
            .insert("claude-code".into(), SourceEntry { enabled: false });

        // "claude" should map to "claude-code"
        assert!(!config.is_source_enabled("claude"));
        assert!(!config.is_source_enabled("claude-code"));

        // other names pass through
        assert!(config.is_source_enabled("codex"));
    }

    /// An unknown tool name must fail loudly in the dispatcher rather than
    /// silently launching Claude — the routing decision has to be explicit.
    /// (Uses a bogus tool so no real process is ever spawned.)
    #[test]
    fn spawn_session_rejects_unknown_tool() {
        let err = super::spawn_session("definitely-not-a-tool", &SpawnSpec::default()).unwrap_err();
        assert!(
            err.contains("not available") || err.contains("disabled"),
            "unexpected error: {err}"
        );
    }

    /// The resume dispatcher must reject an unknown tool loudly rather than
    /// silently falling back to Claude — same contract as `spawn_session`.
    /// (Bogus tool → no real process is ever spawned.)
    #[test]
    fn resume_session_rejects_unknown_tool() {
        let err = super::resume_session(
            "definitely-not-a-tool",
            &ResumeSpec::default(),
            crate::session_driver::Driver::manual("test"),
            Box::new(|_| {}),
        )
        .unwrap_err();
        assert!(
            err.contains("not available") || err.contains("disabled"),
            "unexpected error: {err}"
        );
    }

    fn drive_home() -> crate::paths::FleetHomeGuard {
        crate::paths::fleet_home_guard_with(|| {
            let d = std::env::temp_dir()
                .join(format!("fleet-dispatch-lease-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
            let _ = std::fs::create_dir_all(&d);
            d
        })
    }

    fn reserve(sid: &str, driver: crate::session_driver::Driver, yield_to_turn: bool) -> String {
        crate::session_driver::register_pending(
            sid,
            driver,
            crate::session_driver::PendingSpec {
                reason: "test".into(),
                not_before_ms: None,
                ttl_ms: 60_000,
                yield_to_turn,
            },
        )
        .unwrap()
    }

    #[test]
    fn dispatcher_refuses_automatic_resumes_of_a_retired_session() {
        // 2026-09-29: a25d624f was resumed next to the revive d1aca5fb that
        // had replaced it. Automatic drivers are now refused before any spawn;
        // the boss still may, after the front end's warning.
        use crate::session_driver::Driver;
        let _home = drive_home();
        let old = uuid::Uuid::new_v4().to_string();
        crate::session_driver::record_takeover(&old, "successor", "plan_revive");
        for d in [Driver::continue_("watch"), Driver::continue_("server_error_retry"), Driver::answer("turn_card")] {
            let err = super::resume_session(
                "claude",
                &ResumeSpec { session_id: old.clone(), ..Default::default() },
                d,
                Box::new(|_| {}),
            )
            .unwrap_err();
            assert!(err.starts_with(super::RETIRED_ERR_PREFIX) && err.contains("successor"), "{err}");
        }
        assert!(super::refuse_if_retired(&old, Driver::manual("desktop_resume")).is_ok());
        // The front ends' gate asks once, then lets the confirmed resend through.
        let asked = super::guard_manual_resume(&old, false).unwrap_err();
        assert!(asked.starts_with(super::RETIRED_ERR_PREFIX) && asked.ends_with("taken over by successor"), "{asked}");
        assert!(super::guard_manual_resume(&old, true).is_ok());
        assert!(super::refuse_if_retired("never-replaced", Driver::continue_("watch")).is_ok());
    }

    #[test]
    fn dispatcher_refuses_a_continue_while_an_answer_is_pending() {
        use crate::session_driver::Driver;
        let _home = drive_home();
        let sid = uuid::Uuid::new_v4().to_string();
        reserve(&sid, Driver::answer("parked_card"), false);
        let err = super::resume_session(
            "claude",
            &ResumeSpec { session_id: sid, ..Default::default() },
            Driver::continue_("server_error_retry"),
            Box::new(|_| {}),
        )
        .unwrap_err();
        assert!(err.starts_with("drive lease:"), "refused before any spawn: {err}");
    }

    #[test]
    fn spawn_takeover_is_refused_while_the_replaced_session_is_reserved() {
        use crate::session_driver::Driver;
        let _home = drive_home();
        let sid = uuid::Uuid::new_v4().to_string();
        reserve(&sid, Driver::continue_("server_error_retry"), true);
        let err = super::spawn_takeover("claude", &SpawnSpec::default(), &sid, Driver::takeover("plan_revive"))
            .unwrap_err();
        assert!(err.starts_with("drive lease:"), "refused before any spawn: {err}");
    }

    #[test]
    fn manual_resume_revokes_a_pending_retry() {
        use crate::session_driver::Driver;
        let _home = drive_home();
        let sid = uuid::Uuid::new_v4().to_string();
        let token = reserve(&sid, Driver::continue_("server_error_retry"), true);
        // The lease the dispatcher takes for a manual resume; once released the
        // superseded retry stays revoked.
        let lease = crate::session_driver::acquire(&sid, Driver::manual("desktop_resume"), None).unwrap();
        assert!(!crate::session_driver::pending_held(&sid, &token));
        drop(lease);
        assert!(crate::session_driver::snapshot(&sid).running.is_none());
    }

    #[test]
    fn normalize_tool_maps_blank_and_claude_code_to_claude() {
        assert_eq!(super::normalize_tool(""), "claude");
        assert_eq!(super::normalize_tool("  "), "claude");
        assert_eq!(super::normalize_tool("claude-code"), "claude");
        assert_eq!(super::normalize_tool("claude"), "claude");
        assert_eq!(super::normalize_tool("codex"), "codex");
    }
}
