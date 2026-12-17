//! Launch a brand-new headless Claude Code session in a workspace.
//!
//! This hosts the generic "spawn a detached `claude` process with stderr
//! logging + a reaper thread" machinery. `auto_resume::spawn_resume` delegates
//! here for its `claude --resume <id> -p continue` shape; the sessions page's
//! "new session" button uses [`spawn_new_session`] for the
//! `claude -p "<initial prompt>"` shape. Launch identity is carried by the
//! `CLAUDE_CODE_ENTRYPOINT` env var ([`NEW_SESSION_ENTRYPOINT`]): the CLI
//! persists it into every `user` record of the session's JSONL, so the
//! scanner can classify Fleet-launched sessions from the transcript alone —
//! no registry bookkeeping (same mechanism the VS Code extension uses with
//! `claude-vscode`; verified against CLI 2.1.201).

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// Build an augmented PATH that includes common Node.js installation directories,
/// with `front` dirs placed ahead of everything — used by
/// [`spawn_claude_detached_with_envs`] to lead with `~/.fleet/bin`.
///
/// GUI apps (like Tauri) launched by launchd carry a minimal PATH
/// (`/usr/bin:/bin:/usr/sbin:/sbin`); a spawned `claude` child inheriting it
/// can't find user-installed binaries (fleet, cws, node) from its Bash tool.
/// Prepend the common Node/global install dirs so those tools resolve; the
/// existing PATH stays at the tail so nothing is lost.
///
/// The entries are joined with [`std::env::join_paths`], which uses the
/// platform's PATH separator. The old body joined with a hardcoded `":"`, which
/// on Windows (separator `;`) handed every spawned agent an unparseable PATH —
/// so its Bash tool, and every `git`/`node`/`fleet` it shelled out to, saw a
/// single garbage entry. The existing PATH is split via `split_paths` first;
/// feeding it in whole would make `join_paths` reject it (an element may not
/// contain the separator).
pub(crate) fn augmented_path_with_front(front: &[PathBuf]) -> String {
    let mut dirs: Vec<PathBuf> = front.to_vec();
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    if let Some(home) = crate::session::real_home_dir() {
        // nvm
        if let Ok(nvm_dir) = std::env::var("NVM_DIR") {
            // Try to find the default node version
            let default_path = PathBuf::from(&nvm_dir).join("alias/default");
            if let Ok(version) = std::fs::read_to_string(&default_path) {
                let version = version.trim();
                let nvm_bin = PathBuf::from(&nvm_dir)
                    .join("versions/node")
                    .join(format!("v{version}"))
                    .join("bin");
                if nvm_bin.is_dir() {
                    dirs.push(nvm_bin);
                }
            }
            // Also try current symlink
            let current = PathBuf::from(&nvm_dir).join("current/bin");
            if current.is_dir() {
                dirs.push(current);
            }
        }
        // fnm
        dirs.push(home.join("Library/Application Support/fnm/aliases/default/bin"));
        dirs.push(home.join(".local/share/fnm/aliases/default/bin"));
        // volta
        dirs.push(home.join(".volta/bin"));
        // Common global install paths
        dirs.push(home.join(".local/bin"));
        dirs.push(home.join(".npm-global/bin"));
        dirs.push(home.join(".cargo/bin"));
        // Node.js bootstrapped by the environment wizard (dsh's runtime);
        // Windows archives keep node.exe/npm.cmd at the dir root, unix under bin/.
        dirs.push(home.join(".fleet/node/bin"));
        #[cfg(windows)]
        dirs.push(home.join(".fleet/node"));
    }
    // Append the existing PATH so we don't lose anything.
    if let Some(existing) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&existing));
    }
    std::env::join_paths(&dirs)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_else(|_| {
            // An element contained the separator — should not happen for the
            // dirs above, but fall back to a manual join rather than losing PATH.
            let sep = if cfg!(windows) { ";" } else { ":" };
            dirs.iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
                .join(sep)
        })
}

/// PATH for a detached `fleet {watch,schedule,loop} fire` timer: the parent's
/// PATH unchanged and in order, followed by `~/.fleet/bin` and the common
/// install dirs it lacks.
///
/// The timer runs the user's `until` / `progress` / `capture` gates through
/// `sh -c`. When the desktop app (launched by launchd, PATH
/// `/usr/bin:/bin:/usr/sbin:/sbin`) re-arms a stranded timer, the gate used to
/// inherit that minimal PATH: on 2026-12-17 watch b2bf6bba, registered from an
/// MCP process where `gh` resolved, was re-armed by the desktop's reconcile and
/// then polled `gh: command not found` until its expect-by check-in. Appending
/// rather than prepending keeps a timer armed from a full shell resolving
/// binaries exactly as the agent's own shell did.
pub(crate) fn timer_path() -> String {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|p| std::env::split_paths(&p).collect())
        .unwrap_or_default();
    let front: Vec<PathBuf> = crate::fleet_cli::fleet_bin_dir().into_iter().collect();
    for dir in std::env::split_paths(&augmented_path_with_front(&front)) {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    std::env::join_paths(&dirs)
        .map(|os| os.to_string_lossy().into_owned())
        .unwrap_or_else(|_| augmented_path_with_front(&front))
}

/// The same directory list [`augmented_path_with_front`] builds, unjoined.
///
/// Split out because two callers want to *search* those dirs rather than hand
/// them to a child: [`find_in_augmented_path`] below, and
/// [`crate::dsh_server::discover`]'s scan for an installed `dsh`.
pub(crate) fn augmented_path_dirs() -> Vec<PathBuf> {
    std::env::split_paths(&augmented_path_with_front(&[])).collect()
}

/// First existing file named one of `names` across the augmented PATH.
///
/// A GUI app's own PATH is only the system dirs, so a plain `which` misses
/// every homebrew / nvm / fnm / volta / `~/.fleet/node` install — which is
/// exactly where an `npm i -g` binary lands. Both the wizard's installer
/// (locating `npm`) and dsh discovery go through here so the two never
/// disagree about whether a harness is installed.
pub(crate) fn find_in_augmented_path(names: &[&str]) -> Option<PathBuf> {
    find_in_dirs(&augmented_path_dirs(), names)
}

/// First existing file named one of `names` under `dirs`, searched in order.
pub(crate) fn find_in_dirs(dirs: &[PathBuf], names: &[&str]) -> Option<PathBuf> {
    for dir in dirs {
        for name in names {
            let candidate = dir.join(name);
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

/// Request body for the remote `/spawn_session` endpoint.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SpawnSessionRequest {
    pub workspace_path: String,
    pub prompt: String,
    /// Optional `--model` override; `None`/empty = the CLI's configured default.
    #[serde(default)]
    pub model: Option<String>,
    /// Optional `--effort` level (low / medium / high / xhigh / max);
    /// `None`/empty = the CLI's configured default.
    #[serde(default)]
    pub effort: Option<String>,
    /// Optional `--permission-mode` (see [`PERMISSION_MODES`]);
    /// `None`/empty = the CLI's own default mode. Headless `-p` sessions in
    /// default mode can't approve file edits, so the launcher usually passes
    /// `acceptEdits`.
    #[serde(default)]
    pub permission_mode: Option<String>,
    /// Optional caller-pre-assigned session id (a UUID). When present and valid
    /// it is threaded straight into `--session-id`, so a caller that lost the
    /// reply frame (e.g. the mobile relay over a flaky WS) can still recognise
    /// the spawned session by this exact id in a later `sessions` snapshot —
    /// the JSONL stem the scanner discovers equals this id. `None`/empty mints a
    /// fresh id server-side (the pre-idempotent behaviour).
    #[serde(default)]
    pub session_id: Option<String>,
    /// Which agent tool to launch: `"claude"` (default) or `"codex"`. Routed by
    /// [`crate::agent_source::spawn_session`] to the matching source's launcher.
    /// Older callers omit it → `"claude"`, preserving prior behaviour.
    #[serde(default)]
    pub tool: Option<String>,
    /// Start the session incognito ([`crate::incognito`]). Claude only; any
    /// other `tool` is refused. Older callers omit it → a regular session.
    #[serde(default)]
    pub incognito: bool,
}

/// Bring a caller-supplied workspace path into the shape the spawn gate
/// (`Path::is_dir`) can actually check: trimmed, `~` expanded, bare-relative
/// resolved against the home directory.
///
/// The mobile client lets the user type a workspace path by hand, and the two
/// most natural things to type on a phone — `~/workspace/foo` and
/// `workspace/foo` — both fail `is_dir()` verbatim, because `~` is a shell
/// convention the kernel knows nothing about and a relative path would resolve
/// against the *desktop process's* cwd, which the phone can't see or reason
/// about. Anchoring relatives at `$HOME` is what the user means.
///
/// Deliberately does NOT canonicalize: that would resolve symlinks, so a
/// workspace reached through one would spawn under a path that no longer
/// matches the `workspacePath` the desktop's own picker (Tauri's native dialog,
/// which hands back the un-resolved path) records for the same directory —
/// splitting one workspace into two entries in every recents list.
pub fn normalize_workspace_path(input: &str) -> Result<String, String> {
    normalize_workspace_path_with_home(input, crate::session::real_home_dir().as_deref())
}

/// Home-injectable core of [`normalize_workspace_path`], so the expansion rules
/// are testable without touching `$HOME` / `FLEET_HOME` process-wide.
fn normalize_workspace_path_with_home(input: &str, home: Option<&Path>) -> Result<String, String> {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return Err("workspace path is required".to_string());
    }
    let needs_home =
        trimmed == "~" || trimmed.starts_with("~/") || !Path::new(trimmed).is_absolute();
    if !needs_home {
        return Ok(trimmed.to_string());
    }
    let home = home.ok_or_else(|| format!("cannot resolve '{trimmed}': home directory unknown"))?;
    let resolved = if trimmed == "~" {
        home.to_path_buf()
    } else if let Some(rest) = trimmed.strip_prefix("~/") {
        home.join(rest)
    } else {
        home.join(trimmed)
    };
    Ok(resolved.to_string_lossy().into_owned())
}

/// Resolve where a spawn-flavoured command should land: a caller-supplied
/// workspace override if there is one, else `default_path` (the creating
/// session's own workspace, or the process cwd).
///
/// Shared by the CLI's `--workspace` and the MCP tools' `workspace` argument so
/// both accept exactly the same paths and reject the same ones. An override is
/// normalised (`~`, bare-relative → `$HOME`) and must already exist: a typo
/// would otherwise produce a session whose cwd does not exist, failing far from
/// the mistake.
pub fn resolve_workspace_override(
    override_path: Option<&str>,
    default_path: &str,
) -> Result<String, String> {
    let Some(raw) = override_path.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(default_path.to_string());
    };
    let path = normalize_workspace_path(raw)?;
    if !Path::new(&path).is_dir() {
        return Err(format!("workspace {path} is not a directory"));
    }
    Ok(path)
}

/// `CLAUDE_CODE_ENTRYPOINT` value stamped on sessions launched by the "New Session"
/// button. The CLI writes it verbatim into each `user` record's `entrypoint`
/// field, which is what the history panel filters on.
pub const NEW_SESSION_ENTRYPOINT: &str = "claw-fleet-newsession";

/// True for the sessions Fleet spawned itself, headless (`-p`): the "New Session"
/// button, the handoff relay, and a fired schedule / loop iteration. Mirrors
/// `isFleetOwnedEntrypoint` in the desktop's `types.ts`.
///
/// Load-bearing for interrupts. SIGINT only means "abort the tool call" for a
/// headless CLI; an interactive one, attached to a pty, reads Ctrl-C as a
/// keystroke, so a real SIGINT makes it quit and abandon its tool child. Only
/// these sessions may be offered an interrupt. Schedule/loop fires are spawned
/// headless `-p` exactly like the "New Session" button, so they qualify on both counts
/// (interrupt-eligible, and listed on the task page).
pub fn is_fleet_owned_entrypoint(entrypoint: Option<&str>) -> bool {
    matches!(
        entrypoint,
        Some(e) if e == NEW_SESSION_ENTRYPOINT
            || e == crate::handoff::HANDOFF_ENTRYPOINT
            || e == crate::schedule::SCHEDULE_ENTRYPOINT
            || e == crate::agent_loop::LOOP_ENTRYPOINT
            // Codex has no `CLAUDE_CODE_ENTRYPOINT`; the Codex scanner surfaces the
            // rollout `originator` in this same field, and Fleet-launched Codex
            // sessions carry `originator == "fleet"` (see `codex_launch`).
            || e == crate::codex_launch::CODEX_FLEET_ORIGINATOR
    )
}

/// `claude --permission-mode` values accepted by the CLI (verified against
/// `claude --help`, CLI 2.1.181).
pub const PERMISSION_MODES: &[&str] = &[
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "default",
    "dontAsk",
    "plan",
];

/// Response body for the remote `/spawn_session` endpoint (also the return
/// shape of [`spawn_new_session`] and the Tauri command wrapping it).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct SpawnSessionResponse {
    pub pid: u32,
    /// Session id pre-assigned via `--session-id`, so the caller can correlate
    /// the spawned process with its transcript without novelty guessing, and
    /// the scanner can pin the pid to exactly this session. `None` only when
    /// the response came from an older `fleet serve` probe.
    #[serde(default)]
    pub session_id: Option<String>,
}

/// Fully-qualified MCP tool name of Fleet's permission-prompt bridge, as the
/// Claude CLI resolves it: `mcp__<server key>__<tool name>` with server key
/// `fleet` and tool `fleet__permission_prompt`.
pub const PERMISSION_PROMPT_TOOL: &str = "mcp__fleet__fleet__permission_prompt";

/// Args that turn a headless spawn's stdout into the live-thinking stream:
/// emit the streaming JSON payload (incremental `thinking_delta` events) so it
/// can be teed to a sidecar (see [`crate::live_thinking`]). This only changes
/// stdout, which Fleet otherwise discards; the JSONL transcript the scanner
/// reads is unaffected. `--verbose` is required for stream-json in `--print`
/// mode; `--include-partial-messages` adds the token-level deltas.
pub(crate) fn live_thinking_stream_args() -> Vec<String> {
    vec![
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--verbose".to_string(),
        "--include-partial-messages".to_string(),
        // Claude 5-family / Opus 4.8 default `thinking.display` to "omitted",
        // which turns every thinking_delta (and the persisted JSONL thinking
        // block) into empty text. Explicitly request the summarized display so
        // headless sessions stream readable thinking again. Hidden CLI flag
        // (not in --help), present since 2.1.206; models whose summarizer is
        // unavailable (opus-4-8 as of 2026-07-11) still return empty text, and
        // models that never had a display distinction ignore it — the flag is
        // additive-only either way.
        "--thinking-display".to_string(),
        "summarized".to_string(),
    ]
}

/// Spawn `claude <args>` detached in `workspace_path`, with stderr redirected
/// to `stderr_log` and a background thread that reaps the child and records
/// its exit status — so failures are not silent and we don't accumulate
/// zombies.
///
/// `label` tags the log lines (e.g. `auto_resume`, `new_session`); `detail`
/// carries per-spawn context (e.g. `session=<id>`). `on_exit(success)` fires
/// from the reaper thread when the child exits.
///
/// Returns the child pid.
pub fn spawn_claude_detached(
    claude_path: &str,
    args: &[String],
    workspace_path: &str,
    stderr_log: &Path,
    label: &str,
    detail: &str,
    on_exit: impl FnOnce(bool) + Send + 'static,
) -> Result<u32, String> {
    spawn_claude_detached_with_envs(
        claude_path,
        args,
        workspace_path,
        stderr_log,
        label,
        detail,
        &[],
        false,
        on_exit,
    )
}

/// [`spawn_claude_detached`] plus extra environment variables for the child —
/// e.g. `CLAUDE_CODE_ENTRYPOINT` so the CLI stamps the launch identity into
/// the session's JSONL.
/// Strip codex/Fleet-origin session-identity vars from a Claude child's
/// environment. Claude Code injects the authoritative `CLAUDE_CODE_SESSION_ID`
/// itself; a `FLEET_SESSION_ID` / `FLEET_AGENT_SOURCE` / `FLEET_CODEX_LAUNCH_TOKEN`
/// on a Claude process could only have leaked in from a codex ancestor's env,
/// and would then shadow the real id in
/// [`crate::codex_launch::resolve_fleet_session_id_from_env`] (mis-attributing
/// the session's decision cards / `fleet plan` / `fleet handoff`) or mis-tag the
/// agent source. Mirror of the codex side's env-stripping in
/// [`crate::codex_launch::apply_codex_launch_env`].
pub(crate) fn strip_inherited_agent_env(cmd: &mut std::process::Command) {
    cmd.env_remove("FLEET_SESSION_ID");
    cmd.env_remove("FLEET_AGENT_SOURCE");
    cmd.env_remove(crate::codex_launch::FLEET_CODEX_LAUNCH_TOKEN_ENV);
}

/// The `HOME` to pin on a spawned agent.
///
/// Deliberately [`agent_home_dir`](crate::session::agent_home_dir) rather than
/// `real_home_dir()`: the agent's credentials are not Fleet's state, so
/// `FLEET_HOME` alone must not relocate them. Defaults to the same value, so
/// this changes nothing until `FLEET_AGENT_HOME` is set.
pub(crate) fn spawn_home_dir() -> Option<std::path::PathBuf> {
    crate::session::agent_home_dir()
}

/// The session id a launch names in its own argv: `--session-id <uuid>` on a
/// first run, `--resume <uuid>` on a follow-up. `None` when neither is present
/// (an interactive-shaped launch that lets the CLI mint its own id).
///
/// Read from `args` rather than threaded down from the caller because this
/// chokepoint is reached by every spawn path (new session, auto-resume, handoff,
/// loop, chat relaunch) and only some of them carry the id in a parameter — the
/// argv is the one place all of them agree.
fn session_id_from_args(args: &[String]) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == "--session-id" || w[0] == "--resume")
        .map(|w| w[1].clone())
}

/// The session a launch is *resuming*, i.e. `--resume <uuid>` only. Narrower
/// than [`session_id_from_args`] on purpose: a first run's `--session-id` names
/// a transcript that does not exist yet.
fn resume_target_from_args(args: &[String]) -> Option<String> {
    args.windows(2)
        .find(|w| w[0] == "--resume")
        .map(|w| w[1].clone())
}

/// Heal a broken `parentUuid` chain before the CLI reads the transcript.
///
/// Claude Code rebuilds a resumed session's history by walking `parentUuid`
/// back from the tail, so one link pointing at a row that was never persisted
/// silently truncates the history to nothing — the resumed agent keeps writing
/// to the same JSONL but starts from a blank slate. See
/// [`crate::transcript_chain`] for the 2026-09-17 case that produced this.
///
/// Best-effort by design: a failed repair must never block the spawn, so
/// everything here lands in the stderr log and nothing propagates.
fn repair_transcript_chain_before_resume(args: &[String], stderr_log: &Path) {
    let session_id = match resume_target_from_args(args) {
        Some(id) => id,
        None => return,
    };
    let note = match crate::transcript_chain::repair_session(&session_id) {
        Ok(None) => return,
        Ok(Some(r)) => format!(
            "transcript chain repaired: {} dangling parentUuid(s) relinked{}",
            r.repaired,
            match &r.backup {
                Some(b) => format!(", original saved to {}", b.display()),
                None => String::new(),
            }
        ),
        Err(e) => format!("transcript chain repair skipped: {e}"),
    };
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(stderr_log)
    {
        let _ = writeln!(
            f,
            "[{}] {} {}",
            chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            session_id,
            note
        );
    }
    eprintln!("[fleet] {session_id} {note}");
}

pub fn spawn_claude_detached_with_envs(
    claude_path: &str,
    args: &[String],
    workspace_path: &str,
    stderr_log: &Path,
    label: &str,
    detail: &str,
    extra_envs: &[(&str, &str)],
    // When true, the child's stdout (the `--output-format stream-json` payload
    // the caller must request via `args`) is teed to a live-thinking sidecar
    // under `~/.fleet/live-thinking/` instead of being discarded. See
    // [`crate::live_thinking`].
    live_thinking: bool,
    on_exit: impl FnOnce(bool) + Send + 'static,
) -> Result<u32, String> {
    // Registered remote workspace? Rewrite the launch through rca — program
    // swap + verbatim argv + `--code` — and create the identity-mapped local
    // mirror dir (which is why this runs before the is_dir gate). Doing it at
    // this chokepoint covers every claude spawn path: new session, auto-resume,
    // handoff, loop, chat relaunch.
    let rca_wrap = crate::remote_workspace::wrap_launch(workspace_path, claude_path, args)
        .map_err(|e| format!("remote workspace {workspace_path}: {e}"))?;
    // Incognito: resolved from the argv before the rca rewrite, at this
    // chokepoint so every resume path re-reads the current OAuth token.
    let incognito_env = crate::incognito::launch_env(args)?;
    let incognito_launch = incognito_env.is_some();
    // Its stderr and this thread's log lines stay out of the shared logs.
    let private_stderr = crate::incognito::private_stderr_log(args);
    let stderr_log = private_stderr.as_deref().unwrap_or(stderr_log);
    let _log_scope = crate::incognito::launch_session(args)
        .map(|sid| crate::incognito::redact_logs_for(&sid));
    if incognito_env.is_some() && rca_wrap.is_some() {
        return Err(format!(
            "incognito sessions cannot run in a remote (rca) workspace: {workspace_path}"
        ));
    }
    let (claude_path, args): (&str, &[String]) = match &rca_wrap {
        Some(w) => (&w.program, &w.args),
        None => (claude_path, args),
    };
    if !Path::new(workspace_path).is_dir() {
        return Err(format!("Workspace directory not found: {}", workspace_path));
    }
    if let Some(parent) = stderr_log.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create stderr log dir {}: {}", parent.display(), e))?;
    }

    {
        let mut header = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(stderr_log)
            .map_err(|e| format!("open stderr log {}: {}", stderr_log.display(), e))?;
        let _ = writeln!(
            header,
            "[{}] {} spawn {} cwd={}",
            chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f"),
            label,
            detail,
            workspace_path
        );
    }

    // Before the CLI opens the transcript, not after: a resume reads the whole
    // parentUuid chain at startup, so a repair that lands late is a repair that
    // did nothing. Runs at this chokepoint so every resume path (auto-resume,
    // the sessions page's follow-up, handoff, loop) is covered.
    repair_transcript_chain_before_resume(args, stderr_log);

    // A local agent's stderr goes straight to the log file — nothing reads it
    // live. An rca-wrapped one is piped instead, because rca announces a dead
    // ssh tunnel on its own stderr and that announcement is the only warning
    // anyone gets before the agent starts working against the empty local
    // mirror (see `remote_disconnect`). The monitor thread below tees every
    // line into this same log, so the file's content is unchanged either way.
    let watch_stderr = rca_wrap.is_some();
    let stderr_stdio = if watch_stderr {
        std::process::Stdio::piped()
    } else {
        let stderr_file = std::fs::OpenOptions::new()
            .append(true)
            .open(stderr_log)
            .map_err(|e| format!("reopen stderr log {}: {}", stderr_log.display(), e))?;
        std::process::Stdio::from(stderr_file)
    };

    // Live-thinking sidecar: open a uniquely-named temp file now (PID isn't
    // known until after spawn), point the child's stdout at it, then rename to
    // the pid-keyed name once we have the pid. Renaming an open file is safe on
    // Unix — the child keeps writing to the same inode via its held fd. Best
    // effort: if the sidecar can't be created we fall back to discarding stdout
    // so a filesystem hiccup never blocks session launch.
    let open_sidecar = || -> (Option<PathBuf>, std::process::Stdio) {
        if !live_thinking {
            return (None, std::process::Stdio::null());
        }
        let opened = crate::live_thinking::ensure_sidecar_dir()
            .ok()
            .and_then(|dir| {
                let nanos = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_nanos())
                    .unwrap_or(0);
                let tmp = dir.join(format!("spawn-{}-{}.jsonl", std::process::id(), nanos));
                std::fs::File::create(&tmp).ok().map(|f| (tmp, f))
            });
        match opened {
            Some((tmp, file)) => (Some(tmp), std::process::Stdio::from(file)),
            None => (None, std::process::Stdio::null()),
        }
    };

    // Stdin holder (see `claude_host`): a local live-thinking launch goes
    // through a per-turn host so a mid-turn user follow-up can be written to
    // the CLI's stdin. Not for rca: its stderr monitor needs this process to
    // own the pipe.
    let host_plan = if live_thinking && rca_wrap.is_none() {
        crate::claude_host::plan(claude_path, args, workspace_path, session_id_from_args(args))
    } else {
        None
    };

    let mut cmd = crate::process_util::command(claude_path);
    cmd.args(args)
        .current_dir(workspace_path)
        .stdin(std::process::Stdio::null())
        .stderr(stderr_stdio);
    // Own process group: a terminal Ctrl-C / group signal at the spawner must
    // not interrupt the agent's in-flight turn (see process_util docs).
    crate::process_util::detach_process_group(&mut cmd);
    // Pin the child's HOME to the real home dir. Origin: the desktop app
    // used to ship sandboxed (macOS App Sandbox), where its own $HOME
    // pointed at the container (~/Library/Containers/.../Data) and an
    // inheriting claude child would write its session JSONL there —
    // invisible to the scanner, which reads the real ~/.claude/projects.
    // The sandbox is gone (entitlements.plist, 2026-07); the pin stays as
    // a cheap defence against any polluted/overridden $HOME.
    if let Some(home) = spawn_home_dir() {
        cmd.env("HOME", home);
    }
    // A GUI app launched by launchd carries a minimal PATH
    // (/usr/bin:/bin:/usr/sbin:/sbin); a child inheriting it can't find
    // user-installed binaries (fleet, cws, node) from its Bash tool.
    // Prepend ~/.fleet/bin (populated by fleet_cli::ensure_fleet_cli_link)
    // and the common install dirs; the parent's PATH stays at the tail.
    let front: Vec<PathBuf> = crate::fleet_cli::fleet_bin_dir().into_iter().collect();
    cmd.env("PATH", augmented_path_with_front(&front));
    // Fleet sessions are headless `claude -p`: after the final result the CLI
    // waits for still-running background subagents/workflows, but by default
    // only up to CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS (10 min, CC v2.1.182+) —
    // past the ceiling they are killed mid-flight and their report is lost.
    // Lift the ceiling so long-running background subagents always complete
    // (bg_guard stopped blocking on them for the same reason; see its module
    // docs for the isolation experiment). `extra_envs` below can still override.
    cmd.env("CLAUDE_CODE_PRINT_BG_WAIT_CEILING_MS", "0");
    // Environment-wizard login fallback: inject the long-lived token captured
    // by `claude setup-token` (see `harness_login`) when the claude that will
    // actually run has no credential of its own:
    // - local spawn → gated on the local keychain read failing, so a proper
    //   `/login` always wins;
    // - rca-wrapped spawn → always injected when a token is stored, because
    //   rca forwards this process's env verbatim to the remote child
    //   (SpawnRequest.Env, remote-adapter executor/exec.go) while the remote
    //   host has no access to the local keychain.
    // Set before `extra_envs` so an explicit caller override still wins.
    let claude_runs_remotely = rca_wrap.is_some();
    if claude_runs_remotely || crate::account::read_keychain_credentials().is_err() {
        if let Some(token) = crate::harness_login::stored_claude_token() {
            cmd.env("CLAUDE_CODE_OAUTH_TOKEN", token);
        }
    }
    // A Fleet-launched Claude session must never inherit a codex/Fleet session
    // id from the spawner's environment (mirror of the codex side's
    // apply_codex_launch_env). Done before the extra_envs loop so an explicit
    // caller override still wins.
    strip_inherited_agent_env(&mut cmd);
    // rca run-mode env (RCC_LOCAL_BINS): set before extra_envs so an explicit
    // caller override still wins.
    if let Some(w) = &rca_wrap {
        for (k, v) in &w.envs {
            cmd.env(k, v);
        }
    }
    for (k, v) in extra_envs {
        cmd.env(k, v);
    }
    // Last, so nothing can point an incognito session back at the real config
    // dir; a regular session never inherits the incognito flag.
    match incognito_env {
        Some(env) => {
            for (k, v) in env {
                cmd.env(k, v);
            }
        }
        None => {
            cmd.env_remove(crate::incognito::ENV);
        }
    }
    let hosted = match &host_plan {
        Some((exe, spec)) => match crate::claude_host::spawn(exe, spec, &cmd, stderr_log)? {
            crate::claude_host::Spawned::Host { host, claude_pid } => Some((host, claude_pid)),
            crate::claude_host::Spawned::Fallback(why) => {
                if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(stderr_log) {
                    let _ = writeln!(f, "[fleet] claude host unavailable, launching directly: {why}");
                }
                None
            }
        },
        None => None,
    };
    // `child` is whatever must be reaped: the host when there is one (it
    // exits with claude's code), else claude itself. `pid` is always claude's
    // — launch notes, kill and SIGINT all address the CLI.
    let (mut child, pid, sidecar_tmp) = match hosted {
        Some((host, claude_pid)) => (host, claude_pid, None),
        None => {
            let (tmp, stdout_stdio) = open_sidecar();
            cmd.stdout(stdout_stdio);
            let child = cmd
                .spawn()
                .map_err(|e| format!("spawn claude failed: {e}"))?;
            let pid = child.id();
            (child, pid, tmp)
        }
    };
    // Counted until the reaper below sees the child exit; see `agent_slots`.
    let slot = crate::agent_slots::track();

    // rca-wrapped launch: drain the piped stderr on its own thread, teeing it to
    // the log and watching for the transport-failure markers. Must be spawned
    // before the reaper below — an unread pipe fills up and blocks the child.
    //
    // Without a session id there is nowhere to file the verdict, so the monitor
    // still tees and still stops the agent (stopping is the part that prevents
    // damage) but the card can't be labelled. In practice every Fleet spawn
    // names its session: `--session-id` on a first run, `--resume` on a
    // follow-up.
    if let Some(stderr) = child.stderr.take() {
        let log_path = stderr_log.to_path_buf();
        let ws = workspace_path.to_string();
        let session_id = session_id_from_args(args).unwrap_or_default();
        std::thread::spawn(move || {
            crate::remote_disconnect::watch_stderr(
                stderr,
                &log_path,
                &session_id,
                &ws,
                move || {
                    // Force-kill: the agent is mid-turn against a directory that
                    // just became a lie, and a SIGTERM it might catch and "handle"
                    // buys nothing. The tree, not the root — the agent's own tool
                    // children (a build, a test run) would otherwise survive it.
                    crate::session::kill_pid_tree(pid, true).is_ok()
                },
            );
        });
    }

    // Now that we have the pid, give the sidecar its stable pid-keyed name.
    // The child's held fd is unaffected by the rename.
    let mut sidecar_final: Option<PathBuf> = None;
    if let Some(tmp) = sidecar_tmp {
        if let Some(final_path) = crate::live_thinking::sidecar_path_for_pid(pid) {
            if std::fs::rename(&tmp, &final_path).is_ok() {
                sidecar_final = Some(final_path);
            }
        }
    }
    // An incognito turn's sidecar goes when its process does. The Stop hook
    // removes it on a normal turn end; this covers a killed or crashed turn.
    let incognito_sidecar = sidecar_final.filter(|_| incognito_launch);

    let label_owned = label.to_string();
    let detail_owned = detail.to_string();
    let log_path_owned = stderr_log.to_path_buf();
    // Only rca-wrapped launches have a mirror to check; a local workspace's
    // directory is supposed to have files in it. `None` skips the check.
    let mirror_check = rca_wrap
        .is_some()
        .then(|| session_id_from_args(args).map(|id| (id, workspace_path.to_string())))
        .flatten();
    std::thread::spawn(move || {
        let result = child.wait();
        drop(slot);
        if let Some(p) = &incognito_sidecar {
            let _ = std::fs::remove_file(p);
        }
        let success = matches!(&result, Ok(status) if status.success());
        // After the child is gone, so nothing can still be writing: anything in
        // the local mirror is output that was meant for the remote host.
        if let Some((session_id, ws)) = mirror_check {
            crate::mirror_guard::check_after_exit(&session_id, &ws);
        }
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&log_path_owned)
        {
            match result {
                Ok(status) => {
                    let _ = writeln!(
                        f,
                        "[{}] {} exit {} code={:?} success={}",
                        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f"),
                        label_owned,
                        detail_owned,
                        status.code(),
                        status.success(),
                    );
                }
                Err(e) => {
                    let _ = writeln!(
                        f,
                        "[{}] {} wait_err {} err={}",
                        chrono::Utc::now().format("%Y-%m-%d %H:%M:%S%.3f"),
                        label_owned,
                        detail_owned,
                        e
                    );
                }
            }
        }
        // Notify the caller the child exited (and whether it succeeded).
        on_exit(success);
    });

    Ok(pid)
}

/// Validate and append the per-session override flags (`--model`, `--effort`,
/// `--permission-mode`) to `args`; blank/whitespace values are dropped. Shared
/// by the new-session spawn and the history panel's resume so both accept the
/// same overrides.
pub fn push_session_override_args(
    args: &mut Vec<String>,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
) -> Result<(), String> {
    let permission_mode = permission_mode.map(str::trim).filter(|m| !m.is_empty());
    if let Some(m) = permission_mode {
        if !PERMISSION_MODES.contains(&m) {
            return Err(format!(
                "invalid permission mode '{}' (expected one of: {})",
                m,
                PERMISSION_MODES.join(", ")
            ));
        }
    }
    if let Some(m) = model.map(str::trim).filter(|m| !m.is_empty()) {
        args.push("--model".to_string());
        args.push(m.to_string());
    }
    if let Some(e) = effort.map(str::trim).filter(|e| !e.is_empty()) {
        args.push("--effort".to_string());
        args.push(e.to_string());
    }
    if let Some(m) = permission_mode {
        args.push("--permission-mode".to_string());
        args.push(m.to_string());
    }
    Ok(())
}

/// Start a brand-new headless Claude Code session: spawns
/// `claude -p "<prompt>" --session-id <uuid> [--model <m>] [--effort <e>]`
/// detached in `workspace_path`. Returns as soon as the child is spawned; the
/// session's JSONL will be created by the claude process itself and discovered
/// by the scanner. The pid lands in the session's launch note, which is how
/// the scanner tells it is alive (`launch_spec::LaunchSpec::live_pid`).
pub fn spawn_new_session(
    workspace_path: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
) -> Result<SpawnSessionResponse, String> {
    spawn_new_session_with_entrypoint(
        workspace_path,
        prompt,
        model,
        effort,
        permission_mode,
        NEW_SESSION_ENTRYPOINT,
    )
}

/// Resolve the `--session-id` for a new spawn: reuse a caller-provided UUID, or
/// mint a fresh one. A provided id is validated as a real UUID so a malformed or
/// injected value can never reach the process argv; empty/whitespace is treated
/// as absent. This is the seam that makes [`spawn_new_session_with_id`]
/// idempotent from the caller's point of view — the caller picks the id up front
/// and can correlate the running session by it even if the spawn reply is lost.
pub fn resolve_new_session_id(provided: Option<&str>) -> Result<String, String> {
    match provided.map(str::trim) {
        Some(s) if !s.is_empty() => {
            uuid::Uuid::parse_str(s).map_err(|_| format!("invalid session_id: {s}"))?;
            Ok(s.to_string())
        }
        _ => Ok(uuid::Uuid::new_v4().to_string()),
    }
}

/// [`spawn_new_session`] but with a caller-pre-assigned `session_id` (a UUID).
/// Used by the mobile relay's `spawn_session` for end-to-end idempotent
/// confirmation: the phone generates the id, so even when the WS reply frame is
/// dropped it can still confirm success by finding this exact id in a later
/// `sessions` snapshot. `session_id == None`/empty mints one server-side.
pub fn spawn_new_session_with_id(
    workspace_path: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
    session_id: Option<&str>,
) -> Result<SpawnSessionResponse, String> {
    spawn_new_session_impl(
        workspace_path,
        prompt,
        model,
        effort,
        permission_mode,
        session_id,
        NEW_SESSION_ENTRYPOINT,
    )
}

/// [`spawn_new_session`] with an explicit `CLAUDE_CODE_ENTRYPOINT` stamp, so
/// programmatic launchers (e.g. the handoff relay) stay distinguishable from
/// the "New Session" button in transcripts and the history panel.
pub fn spawn_new_session_with_entrypoint(
    workspace_path: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
    entrypoint: &str,
) -> Result<SpawnSessionResponse, String> {
    spawn_new_session_impl(
        workspace_path,
        prompt,
        model,
        effort,
        permission_mode,
        None,
        entrypoint,
    )
}

pub(crate) fn spawn_new_session_impl(
    workspace_path: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
    session_id: Option<&str>,
    entrypoint: &str,
) -> Result<SpawnSessionResponse, String> {
    let prompt = prompt.trim();
    if prompt.is_empty() {
        return Err("prompt is required".to_string());
    }
    // The mobile composer accepts a hand-typed workspace path, so `~/...` and
    // bare relatives arrive here as-is and would die at the `is_dir` gate.
    // Normalise before the chat-workspace check so a typed `~/.fleet/chat` is
    // still recognised as the chat workspace.
    let workspace_path = &normalize_workspace_path(workspace_path)?;
    // Validate overrides (permission mode) before any CLI/filesystem checks so
    // the frontend gets a stable error regardless of the host environment.
    let mut override_args = Vec::new();
    push_session_override_args(&mut override_args, model, effort, permission_mode)?;
    // Resolve the session id before any CLI/filesystem work so a malformed
    // caller-provided id fails fast and identically on every host.
    let session_id = resolve_new_session_id(session_id)?;
    let _log_scope = crate::incognito::redact_logs_for(&session_id);
    let (found, claude_path) = crate::check_cli_installed();
    if !found {
        return Err("Claude CLI not found on PATH".to_string());
    }
    let claude = claude_path.unwrap_or_else(|| "claude".to_string());
    let stderr_log = crate::session::get_fleet_dir()
        .map(|d| d.join("new_session_stderr.log"))
        .ok_or_else(|| "no fleet dir".to_string())?;
    let mut args = vec![
        "-p".to_string(),
        prompt.to_string(),
        "--session-id".to_string(),
        session_id.clone(),
    ];
    args.extend(live_thinking_stream_args());
    args.extend(override_args);
    // The pure-chat workspace is Fleet-owned and may not exist yet — create it
    // before the `is_dir` gate below rejects the spawn. What makes it a chat
    // (no global CLAUDE.md, no guidance) is rendered by `claude_launch`.
    if crate::chat_workspace::is_chat_workspace(workspace_path) {
        crate::chat_workspace::ensure_chat_workspace()?;
    }
    // Last, so it sees the caller's `--model`.
    let launch = crate::claude_launch::fleet_launch_args_for(&args, workspace_path);
    args.extend(launch);
    crate::log_debug(&format!(
        "new_session: claude {} <prompt {} chars> (cwd={}, stderr_log={})",
        args[2..].join(" "),
        prompt.len(),
        workspace_path,
        stderr_log.display()
    ));
    // Write down what we launched it with. Reconstructing this from the transcript
    // later is lossy (the CLI records a resolved id and drops `[1m]`-style
    // suffixes), and Fleet has no reason to guess at a flag it chose itself —
    // `resolve_session_model_spec` reads this back for handoff / parked / resume.
    crate::launch_spec::record(&session_id, model, effort);
    let pid = spawn_claude_detached_with_envs(
        &claude,
        &args,
        workspace_path,
        &stderr_log,
        "new_session",
        "",
        &[("CLAUDE_CODE_ENTRYPOINT", entrypoint)],
        true, // tee stdout to a live-thinking sidecar
        |_success| {},
    )?;
    crate::launch_spec::note_spawn(
        &session_id,
        crate::launch_spec::Spawn {
            source: "claude",
            kind: crate::launch_spec::SpawnKind::New,
            workspace: workspace_path,
            pid: Some(pid),
            parent: None,
            transcript: None,
        },
    );
    crate::log_debug(&format!(
        "new_session: spawned pid {} session {} in {}",
        pid, session_id, workspace_path
    ));
    crate::fresh_spawns::note_spawned(crate::fresh_spawns::provisional_claude_row(
        &session_id,
        workspace_path,
        pid,
        entrypoint,
        prompt,
    ));
    Ok(SpawnSessionResponse {
        pid,
        session_id: Some(session_id),
    })
}

#[cfg(test)]
mod tests {
    use super::normalize_workspace_path_with_home;
    use std::path::Path;

    /// Regression: a Fleet-launched Claude session must NOT inherit a codex /
    /// Fleet session-identity var from the spawner's environment. If it did,
    /// `resolve_fleet_session_id_from_env` would resolve the Claude session's
    /// decision cards / `fleet plan` / `fleet handoff` to the leaked (codex) id —
    /// the card meta showing a different session than the question came from.
    /// Simulates inheritance by setting the vars explicitly on the Command before
    /// the strip, then runs a child echoing them: a clean child prints EMPTY for
    /// all three. (No global env mutation, so this is parallel-safe.)
    #[cfg(unix)]
    #[test]
    fn claude_spawn_strips_inherited_agent_env() {
        let mut cmd = crate::process_util::command(Path::new("/bin/sh"));
        cmd.arg("-c").arg(
            "printf '%s|%s|%s' \
             \"${FLEET_SESSION_ID:-EMPTY}\" \
             \"${FLEET_AGENT_SOURCE:-EMPTY}\" \
             \"${FLEET_CODEX_LAUNCH_TOKEN:-EMPTY}\"",
        );
        // Simulate the leaked, inherited ids a codex ancestor's process tree
        // carries (FLEET_AGENT_SOURCE=codex is the smoking gun of a whole-block
        // leak, e.g. a `claude` launched inside a codex session).
        cmd.env("FLEET_SESSION_ID", "leaked-019f7047");
        cmd.env("FLEET_AGENT_SOURCE", "codex");
        cmd.env("FLEET_CODEX_LAUNCH_TOKEN", "leaked-token");
        super::strip_inherited_agent_env(&mut cmd);
        let out = cmd.output().expect("run /bin/sh");
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert_eq!(
            stdout, "EMPTY|EMPTY|EMPTY",
            "Claude spawn leaked an inherited agent-identity var to the child: {stdout}"
        );
    }

    /// The spawned agent CLI must live in its own process group. When it
    /// inherits the spawner's group, any group-wide signal aimed at the Fleet
    /// process — Ctrl-C in the terminal running a dev build being the shipping
    /// case — lands on every in-flight agent too, and a Codex turn dies with
    /// `turn_aborted reason='interrupted'` (observed on thread 019f6aba…,
    /// 2026-07-16: three aborts, none matching any Fleet interrupt log).
    /// `/bin/sleep` stands in for the claude binary; the helper doesn't care.
    #[cfg(unix)]
    #[test]
    fn spawned_agent_gets_its_own_process_group() {
        let dir = std::env::temp_dir();
        let stderr_log = dir.join(format!("fleet-pgroup-test-{}.log", std::process::id()));
        let pid = super::spawn_claude_detached_with_envs(
            "/bin/sleep",
            &["30".to_string()],
            dir.to_str().unwrap(),
            &stderr_log,
            "pgroup-test",
            "sleep 30",
            &[],
            false,
            |_| {},
        )
        .expect("spawn sleep");

        let child_pgid = unsafe { libc::getpgid(pid as libc::pid_t) };
        let own_pgid = unsafe { libc::getpgid(0) };
        // Clean up before asserting so a failure doesn't leak the sleeper.
        unsafe { libc::kill(pid as libc::pid_t, libc::SIGKILL) };
        let _ = std::fs::remove_file(&stderr_log);

        assert!(child_pgid >= 0, "getpgid failed for child {pid}");
        assert_ne!(
            child_pgid, own_pgid,
            "agent child {pid} shares the spawner's process group {own_pgid}; \
             a terminal Ctrl-C at the spawner would interrupt the agent's turn"
        );
    }

    /// The mobile composer's "Custom Path" box is a bare text input, so the two
    /// shapes a phone user actually types (`~/...` and a bare relative) reach
    /// the spawn gate verbatim. `Path::is_dir()` knows nothing about `~`, and a
    /// relative path would be resolved against the desktop process's cwd, so
    /// both used to die at `spawn_claude_detached_with_envs`'s `is_dir` check
    /// with "Workspace directory not found".
    #[test]
    fn normalize_expands_tilde_and_anchors_relatives_at_home() {
        let home = Path::new("/Users/tester");
        let cases = [
            ("~/workspace/foo", "/Users/tester/workspace/foo"),
            ("~", "/Users/tester"),
            ("workspace/foo", "/Users/tester/workspace/foo"),
            ("  ~/workspace/foo  ", "/Users/tester/workspace/foo"),
            // Absolute paths are already what the gate wants — pass through,
            // only trimmed. No canonicalize: resolving symlinks here would make
            // the spawned session's workspacePath disagree with the one the
            // desktop's native picker records for the same directory.
            ("/abs/ws", "/abs/ws"),
            ("  /abs/ws  ", "/abs/ws"),
        ];
        for (input, want) in cases {
            assert_eq!(
                normalize_workspace_path_with_home(input, Some(home)).as_deref(),
                Ok(want),
                "input {input:?}"
            );
        }
    }

    #[test]
    fn normalize_rejects_blank_and_reports_missing_home() {
        assert!(
            normalize_workspace_path_with_home("   ", Some(Path::new("/Users/tester"))).is_err()
        );
        assert!(normalize_workspace_path_with_home("", None).is_err());
        // A home-relative path with no home to anchor it must fail loudly
        // rather than silently spawning in the desktop process's cwd.
        assert!(normalize_workspace_path_with_home("~/ws", None).is_err());
        assert!(normalize_workspace_path_with_home("ws", None).is_err());
        // ...but an absolute path never needs the home, so it still resolves.
        assert_eq!(
            normalize_workspace_path_with_home("/abs/ws", None).as_deref(),
            Ok("/abs/ws")
        );
    }

    #[test]
    fn live_thinking_stream_args_request_summarized_thinking() {
        // Claude 5-family and Opus 4.8 default `thinking.display` to "omitted",
        // so a headless `-p` spawn gets thinking_delta events (and JSONL
        // thinking blocks) with empty text — the live-thinking sidecar renders
        // nothing. The spawn must explicitly request "summarized" to get
        // content back (verified against CLI 2.1.206 / fable-5, 2026-07-11).
        let args = super::live_thinking_stream_args();
        let idx = args.iter().position(|a| a == "--thinking-display");
        assert!(
            idx.is_some(),
            "headless spawns must pass --thinking-display, got: {args:?}"
        );
        assert_eq!(
            args.get(idx.unwrap() + 1).map(String::as_str),
            Some("summarized")
        );
    }

    #[test]
    fn spawn_new_session_rejects_empty_prompt() {
        // Prompt validation must fire before any CLI/filesystem checks so the
        // frontend gets a stable error regardless of the host environment.
        let err = super::spawn_new_session("/", "   ", None, None, None).unwrap_err();
        assert_eq!(err, "prompt is required");
    }

    #[test]
    fn spawn_new_session_rejects_unknown_permission_mode() {
        // Same host-independence contract as the prompt check: validate the
        // mode against PERMISSION_MODES before touching the CLI/filesystem.
        let err = super::spawn_new_session("/", "hi", None, None, Some("yolo")).unwrap_err();
        assert!(
            err.contains("invalid permission mode 'yolo'"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn resolve_new_session_id_reuses_valid_uuid() {
        // The caller-provided id (mobile idempotent confirm) must be threaded
        // through verbatim so the phone can match it in a later snapshot.
        let id = "3f8c1e2a-4b5d-6e7f-8a9b-0c1d2e3f4a5b";
        assert_eq!(super::resolve_new_session_id(Some(id)).unwrap(), id);
        // Surrounding whitespace is trimmed, not rejected.
        let padded = format!("  {id}  ");
        assert_eq!(super::resolve_new_session_id(Some(&padded)).unwrap(), id);
    }

    #[test]
    fn resolve_new_session_id_mints_when_absent() {
        // None or empty/whitespace → a fresh, valid UUID (pre-idempotent path).
        for provided in [None, Some(""), Some("   ")] {
            let id = super::resolve_new_session_id(provided).unwrap();
            assert!(
                uuid::Uuid::parse_str(&id).is_ok(),
                "minted id is not a uuid: {id}"
            );
        }
    }

    #[test]
    fn resolve_new_session_id_rejects_malformed() {
        // A non-uuid must never reach the process argv (`--session-id <x>`).
        let err = super::resolve_new_session_id(Some("not-a-uuid; rm -rf /")).unwrap_err();
        assert!(
            err.contains("invalid session_id"),
            "unexpected error: {err}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn agent_home_keeps_spawning_and_scanning_in_agreement() {
        // FLEET_HOME means "put Fleet's state elsewhere". On its own it also
        // relocates the agent's home, so `claude` looks for
        // $FLEET_HOME/.claude.json, finds nothing, and answers "Not logged in"
        // — which is exactly what blocked the ACP mobile acceptance run, where
        // isolating Fleet's state was not optional.
        //
        // FLEET_AGENT_HOME separates the two. The invariant that matters is
        // that it moves the spawn target and the scan target *together*:
        // moving only one would let the agent log in and then write its
        // transcript somewhere the scanner never looks.
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet_test_agent_home_{}", std::process::id()));
        let fleet_state = tmp.join("fleet-state");
        let agent_home = tmp.join("agent-home");
        std::fs::create_dir_all(&fleet_state).unwrap();
        std::fs::create_dir_all(&agent_home).unwrap();

        let prev_fleet = std::env::var_os("FLEET_HOME");
        let prev_agent = std::env::var_os("FLEET_AGENT_HOME");

        // Default: unset FLEET_AGENT_HOME changes nothing — the agent's home
        // still follows FLEET_HOME, exactly as before.
        std::env::set_var("FLEET_HOME", &fleet_state);
        std::env::remove_var("FLEET_AGENT_HOME");
        let default_spawn = super::spawn_home_dir();
        let default_claude = crate::session::get_claude_dir();
        assert_eq!(default_spawn.as_deref(), Some(fleet_state.as_path()));
        assert_eq!(default_claude, Some(fleet_state.join(".claude")));

        // Set: both the spawn target and the scan target move together.
        std::env::set_var("FLEET_AGENT_HOME", &agent_home);
        let spawn = super::spawn_home_dir();
        let claude_dir = crate::session::get_claude_dir();
        let fleet_dir = crate::session::real_home_dir();

        match prev_fleet {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
        match prev_agent {
            Some(v) => std::env::set_var("FLEET_AGENT_HOME", v),
            None => std::env::remove_var("FLEET_AGENT_HOME"),
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(
            spawn.as_deref(),
            Some(agent_home.as_path()),
            "spawn target moves"
        );
        assert_eq!(
            claude_dir,
            Some(agent_home.join(".claude")),
            "scan target moves with it, or the transcript lands where nobody looks"
        );
        assert_eq!(
            fleet_dir.as_deref(),
            Some(fleet_state.as_path()),
            "Fleet's own state stays isolated"
        );
    }

    #[test]
    fn spawn_claude_detached_overrides_polluted_home() {
        // A spawned claude must NOT inherit a polluted $HOME (historically:
        // the App-Sandbox container path ~/Library/Containers/.../Data,
        // before the sandbox was dropped in 2026-07) — it would read config
        // and write session JSONLs there, invisible to the scanner. The
        // child has to see real_home_dir() instead.
        //
        // FLEET_AGENT_HOME stands in for the real home here. It is the
        // override the agent-home lookup checks first; without it the assertion
        // would depend on how the fallback resolves — getpwuid on macOS
        // (immune to a polluted $HOME) vs dirs::home_dir() on Linux (which
        // reads the polluted $HOME and made this test fail on CI). It used to
        // use FLEET_HOME, which no longer reaches the spawned child's HOME.
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet_test_spawn_home_{}", std::process::id()));
        let fake_home = tmp.join("container-home");
        let real_home = tmp.join("real-home");
        std::fs::create_dir_all(&fake_home).unwrap();
        std::fs::create_dir_all(&real_home).unwrap();
        let out = tmp.join("observed-home.txt");
        let _ = std::fs::remove_file(&out);
        let log = tmp.join("stderr.log");

        let prev_home = std::env::var_os("HOME");
        let prev_fleet_home = std::env::var_os("FLEET_AGENT_HOME");
        std::env::set_var("HOME", &fake_home);
        std::env::set_var("FLEET_AGENT_HOME", &real_home);
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn_result = super::spawn_claude_detached(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("printf %s \"$HOME\" > '{}'", out.display()),
            ],
            tmp.to_str().unwrap(),
            &log,
            "test",
            "",
            move |ok| {
                let _ = tx.send(ok);
            },
        );
        match prev_home {
            Some(v) => std::env::set_var("HOME", v),
            None => std::env::remove_var("HOME"),
        }
        match prev_fleet_home {
            Some(v) => std::env::set_var("FLEET_AGENT_HOME", v),
            None => std::env::remove_var("FLEET_AGENT_HOME"),
        }
        spawn_result.unwrap();
        let exited_ok = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("child did not exit in time");
        assert!(exited_ok, "child exited nonzero");

        let observed = std::fs::read_to_string(&out).unwrap();
        assert_eq!(
            observed,
            real_home.display().to_string(),
            "spawned child must see the real home, not the parent's polluted $HOME"
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_claude_detached_augments_minimal_gui_path() {
        // A GUI app launched by launchd carries a minimal PATH
        // (/usr/bin:/bin:/usr/sbin:/sbin). A spawned claude inherits it, so
        // the agent's Bash can't find user-installed binaries (fleet, cws,
        // claude itself in ~/.local/bin). The child must instead see a PATH
        // covering the common install dirs plus ~/.fleet/bin, with
        // the parent's PATH preserved at the tail.
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet_test_spawn_path_{}", std::process::id()));
        let real_home = tmp.join("real-home");
        std::fs::create_dir_all(&real_home).unwrap();
        let out = tmp.join("observed-path.txt");
        let _ = std::fs::remove_file(&out);
        let log = tmp.join("stderr.log");

        const MINIMAL_PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin";
        let prev_path = std::env::var_os("PATH");
        let prev_fleet_home = std::env::var_os("FLEET_HOME");
        std::env::set_var("PATH", MINIMAL_PATH);
        std::env::set_var("FLEET_HOME", &real_home);
        let (tx, rx) = std::sync::mpsc::channel();
        let spawn_result = super::spawn_claude_detached(
            "/bin/sh",
            &[
                "-c".to_string(),
                format!("printf %s \"$PATH\" > '{}'", out.display()),
            ],
            tmp.to_str().unwrap(),
            &log,
            "test",
            "",
            move |ok| {
                let _ = tx.send(ok);
            },
        );
        match prev_path {
            Some(v) => std::env::set_var("PATH", v),
            None => std::env::remove_var("PATH"),
        }
        match prev_fleet_home {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
        spawn_result.unwrap();
        let exited_ok = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("child did not exit in time");
        assert!(exited_ok, "child exited nonzero");

        let observed = std::fs::read_to_string(&out).unwrap();
        let fleet_bin = real_home.join(".fleet").join("bin");
        let local_bin = real_home.join(".local").join("bin");
        assert!(
            observed.contains(&fleet_bin.display().to_string()),
            "child PATH must include ~/.fleet/bin, got: {observed}"
        );
        assert!(
            observed.contains(&local_bin.display().to_string()),
            "child PATH must include ~/.local/bin, got: {observed}"
        );
        assert!(
            observed.ends_with(MINIMAL_PATH),
            "parent PATH must be preserved at the tail, got: {observed}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn spawn_claude_detached_rejects_missing_workspace() {
        let log = std::env::temp_dir().join(format!(
            "fleet_test_spawn_detached_{}.log",
            std::process::id()
        ));
        let err = super::spawn_claude_detached(
            "/bin/sh",
            &["-c".to_string(), "true".to_string()],
            "/nonexistent/fleet/workspace/dir",
            &log,
            "test",
            "",
            |_| {},
        )
        .unwrap_err();
        assert!(
            err.contains("Workspace directory not found"),
            "unexpected error: {err}"
        );
    }
}

#[cfg(test)]
mod fleet_owned_tests {
    use super::*;

    #[test]
    fn only_fleet_spawned_headless_sessions_are_interruptible() {
        assert!(is_fleet_owned_entrypoint(Some(NEW_SESSION_ENTRYPOINT)));
        assert!(is_fleet_owned_entrypoint(Some(
            crate::handoff::HANDOFF_ENTRYPOINT
        )));
        // A fired schedule / loop iteration is spawned headless `-p` just like
        // the "New Session" button, so it is Fleet-owned too (task-page + interrupt).
        assert!(is_fleet_owned_entrypoint(Some(
            crate::schedule::SCHEDULE_ENTRYPOINT
        )));
        assert!(is_fleet_owned_entrypoint(Some(
            crate::agent_loop::LOOP_ENTRYPOINT
        )));

        // Interactive / foreign launches must never be offered an interrupt:
        // SIGINT makes those quit and orphan their tool child.
        assert!(!is_fleet_owned_entrypoint(Some("cli")));
        assert!(!is_fleet_owned_entrypoint(Some("claude-vscode")));
        assert!(!is_fleet_owned_entrypoint(Some("sdk-py")));
        assert!(!is_fleet_owned_entrypoint(None));
    }

    #[test]
    fn codex_fleet_originator_is_fleet_owned() {
        // Fleet-launched Codex carries `originator == "fleet"` on the entrypoint
        // field (the Codex scanner surfaces the rollout originator there).
        assert!(is_fleet_owned_entrypoint(Some(
            crate::codex_launch::CODEX_FLEET_ORIGINATOR
        )));
        // Foreign Codex origins (bare exec, the VS Code extension) must not be
        // treated as Fleet-owned.
        assert!(!is_fleet_owned_entrypoint(Some("codex_exec")));
        assert!(!is_fleet_owned_entrypoint(Some("codex_vscode")));
    }
}

#[cfg(test)]
mod path_tests {
    use super::*;

    /// The joined PATH must split back into the same entries via
    /// `std::env::split_paths`. This is the invariant a hardcoded `":"` join
    /// broke on Windows (separator `;`): the whole string collapsed into one
    /// unparseable entry. The test can't run on Windows in CI, but it locks the
    /// join against regressing to manual `:`-concatenation on any platform.
    #[test]
    fn timer_path_keeps_parent_order_and_appends_missing_install_dirs() {
        let parent: Vec<PathBuf> = std::env::var_os("PATH")
            .map(|p| std::env::split_paths(&p).collect())
            .unwrap_or_default();
        let got: Vec<PathBuf> = std::env::split_paths(&timer_path()).collect();
        assert_eq!(&got[..parent.len()], &parent[..], "parent PATH must stay first, in order");
        #[cfg(unix)]
        assert!(got.contains(&PathBuf::from("/opt/homebrew/bin")), "install dirs must be appended: {got:?}");
        let tail = &got[parent.len()..];
        assert!(tail.iter().all(|d| !parent.contains(d)), "appended dirs must not repeat parent entries");
    }

    #[test]
    fn augmented_path_front_dir_leads_and_stays_a_separate_entry() {
        let _guard = crate::session::fleet_home_lock();
        let front = vec![PathBuf::from("/xyzzy-front/bin")];
        let joined = augmented_path_with_front(&front);
        let entries: Vec<PathBuf> = std::env::split_paths(&joined).collect();
        assert_eq!(
            entries.first(),
            Some(&PathBuf::from("/xyzzy-front/bin")),
            "front dir must be the first PATH entry, got {joined:?}"
        );
        // /usr/local/bin is always injected; it must survive as its own entry,
        // not glued onto a neighbour by a wrong separator.
        assert!(
            entries
                .iter()
                .any(|p| p == &PathBuf::from("/usr/local/bin")),
            "injected dirs must each be a separate entry, got {joined:?}"
        );
    }
}

#[cfg(test)]
mod remote_workspace_spawn_tests {
    use std::path::PathBuf;

    /// End-to-end through the chokepoint: a spawn whose workspace is registered
    /// remote must exec the rca binary — with the claude path as its first arg,
    /// the original argv verbatim, `--code` appended — and carry
    /// `RCC_LOCAL_BINS` so the fleet MCP binary stays local. This is the wiring
    /// every claude path (new session, auto-resume, handoff, loop) rides on.
    #[cfg(unix)]
    #[test]
    fn remote_workspace_spawn_runs_through_rca() {
        use std::os::unix::fs::PermissionsExt;

        let lock = crate::session::fleet_home_lock();
        let home = std::env::temp_dir().join(format!(
            "fleet-rcaspawn-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialized on the process-wide FLEET_HOME lock.
        unsafe { std::env::set_var("FLEET_HOME", &home) };

        let ws = home.join("remote-repo");
        let argv_out = home.join("argv.txt");
        let env_out = home.join("env.txt");
        let fake_rca = home.join("fake-rca");
        std::fs::write(
            &fake_rca,
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$@\" > {}\nprintf '%s' \"${{RCC_LOCAL_BINS:-EMPTY}}\" > {}\n",
                argv_out.display(),
                env_out.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&fake_rca, std::fs::Permissions::from_mode(0o755)).unwrap();

        crate::remote_workspace::upsert(crate::remote_workspace::RemoteWorkspace {
            path: ws.to_string_lossy().into_owned(),
            pairing_code: Some("rca1.TESTCODE".to_string()),
            rca_path: Some(fake_rca.to_string_lossy().into_owned()),
            ..Default::default()
        })
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let stderr_log = home.join("stderr.log");
        super::spawn_claude_detached_with_envs(
            "/fake/claude",
            &[
                "-p".to_string(),
                "hi".to_string(),
                "--session-id".to_string(),
                "s1".to_string(),
            ],
            ws.to_str().unwrap(),
            &stderr_log,
            "rca-test",
            "session=s1",
            &[],
            false,
            move |ok| {
                let _ = tx.send(ok);
            },
        )
        .expect("spawn through rca wrapper");
        let ok = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("fake rca must exit");
        assert!(ok, "fake rca exited non-zero; stderr: {stderr_log:?}");

        let argv = std::fs::read_to_string(&argv_out).unwrap();
        assert_eq!(
            argv.lines().collect::<Vec<_>>(),
            vec![
                "/fake/claude",
                "-p",
                "hi",
                "--session-id",
                "s1",
                "--code",
                "rca1.TESTCODE"
            ],
        );
        let local_bins = std::fs::read_to_string(&env_out).unwrap();
        assert!(
            local_bins.contains("MacOS/fleet"),
            "RCC_LOCAL_BINS must pin the fleet MCP binary local, got: {local_bins}"
        );
        // The mirror dir was created by the wrapper (it did not exist before).
        assert!(ws.is_dir());

        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        drop(lock);
        let _ = std::fs::remove_dir_all(&home);
        let _ = PathBuf::new(); // keep the unused-import lint honest if imports shrink
    }

    #[test]
    fn session_id_comes_off_either_flag() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            super::session_id_from_args(&a(&["-p", "hi", "--session-id", "u1"])),
            Some("u1".to_string())
        );
        assert_eq!(
            super::session_id_from_args(&a(&["--resume", "u2", "-p", "continue"])),
            Some("u2".to_string())
        );
        assert_eq!(super::session_id_from_args(&a(&["-p", "hi"])), None);
        // A trailing flag with no value must not panic or mis-read.
        assert_eq!(
            super::session_id_from_args(&a(&["-p", "--session-id"])),
            None
        );
    }

    /// The chain repair must fire on a resume and stay away from a first run —
    /// a `--session-id` launch names a transcript that does not exist yet.
    #[test]
    fn only_a_resume_names_a_transcript_to_repair() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            super::resume_target_from_args(&a(&["--resume", "u2", "-p", "continue"])),
            Some("u2".to_string())
        );
        assert_eq!(
            super::resume_target_from_args(&a(&["-p", "hi", "--session-id", "u1"])),
            None
        );
        assert_eq!(super::resume_target_from_args(&a(&["--resume"])), None);
    }

    /// The stop-loss, end to end through the real spawn path: an rca that
    /// announces a dead tunnel on stderr and then keeps running (exactly what
    /// was measured — the agent does NOT die on its own) must be killed by
    /// Fleet, and the reason must land in the side-channel record the session
    /// card reads.
    ///
    /// Without this the agent survives and starts seeing the empty local mirror
    /// as a deleted repository.
    #[cfg(unix)]
    #[test]
    fn rca_transport_failure_stops_the_agent_and_records_why() {
        use std::os::unix::fs::PermissionsExt;

        let lock = crate::session::fleet_home_lock();
        let home = std::env::temp_dir().join(format!(
            "fleet-rcadrop-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&home).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialized on the process-wide FLEET_HOME lock.
        unsafe { std::env::set_var("FLEET_HOME", &home) };

        let ws = home.join("remote-repo");
        let fake_rca = home.join("fake-rca");
        // Prints one benign line, then the transport failure, then hangs — the
        // measured behaviour. If Fleet does not kill it, `recv_timeout` below
        // expires and the test fails.
        std::fs::write(
            &fake_rca,
            "#!/bin/sh\n\
             echo 'rca serve [fs] PREAD handle=2 off=0 len=6 -> 6' >&2\n\
             echo 'rca remote recv failed: stream reset: connection closed: EOF' >&2\n\
             sleep 120\n",
        )
        .unwrap();
        std::fs::set_permissions(&fake_rca, std::fs::Permissions::from_mode(0o755)).unwrap();

        crate::remote_workspace::upsert(crate::remote_workspace::RemoteWorkspace {
            path: ws.to_string_lossy().into_owned(),
            pairing_code: Some("rca1.TESTCODE".to_string()),
            rca_path: Some(fake_rca.to_string_lossy().into_owned()),
            label: Some("test-host".to_string()),
            ..Default::default()
        })
        .unwrap();

        let (tx, rx) = std::sync::mpsc::channel();
        let stderr_log = home.join("stderr.log");
        super::spawn_claude_detached_with_envs(
            "/fake/claude",
            &[
                "-p".to_string(),
                "hi".to_string(),
                "--session-id".to_string(),
                "drop-1".to_string(),
            ],
            ws.to_str().unwrap(),
            &stderr_log,
            "rca-drop-test",
            "session=drop-1",
            &[],
            false,
            move |_| {
                let _ = tx.send(());
            },
        )
        .expect("spawn through rca wrapper");

        rx.recv_timeout(std::time::Duration::from_secs(15))
            .expect("Fleet must kill the agent after rca reports a dead transport");

        // The monitor stops the agent BEFORE filing the record (damage first,
        // paperwork second), and the reaper's `on_exit` above fires the moment
        // the child dies — so the record can still be a beat behind. Poll for
        // it rather than racing it.
        let rec = (0..100)
            .find_map(|_| {
                crate::remote_disconnect::read("drop-1").or_else(|| {
                    std::thread::sleep(std::time::Duration::from_millis(20));
                    None
                })
            })
            .expect("the disconnect must be recorded against the session id");
        assert_eq!(rec.code, crate::remote_workspace::codes::TRANSPORT_LOST);
        assert!(
            rec.detail.contains("stream reset"),
            "got detail: {}",
            rec.detail
        );
        assert_eq!(rec.host_label.as_deref(), Some("test-host"));
        assert!(rec.agent_stopped);

        // Piping stderr must not cost the log its content.
        let logged = std::fs::read_to_string(&stderr_log).unwrap();
        assert!(
            logged.contains("PREAD handle=2"),
            "stderr log lost lines:\n{logged}"
        );
        assert!(
            logged.contains("remote recv failed"),
            "stderr log lost lines:\n{logged}"
        );

        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        drop(lock);
        let _ = std::fs::remove_dir_all(&home);
    }
}
