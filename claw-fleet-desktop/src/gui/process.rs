use super::*;

// ── Process kill ──────────────────────────────────────────────────────────────

/// Graceful stop: abort the in-flight tool call, keep the transcript resumable.
/// Only ever called with a `pidPrecise` session — SIGINT aimed at the wrong
/// sibling would abort someone else's turn.
#[tauri::command(async)]
pub(crate) fn interrupt_session(pid: u32, state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.interrupt_pid(pid)
}

/// Graceful stop for a source with no per-session process: route the stop to the
/// agent source that owns `path` instead of signalling a pid.
///
/// dsh needs this — the pid on a dsh `SessionInfo` is the shared `dsh web`
/// server's, so `interrupt_session` would stop every dsh session at once.
#[tauri::command(async)]
pub(crate) fn interrupt_agent_session(
    path: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.interrupt_agent_session(path)
}

#[tauri::command(async)]
pub(crate) fn kill_session(pid: u32, state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.kill_pid(pid)
}

#[tauri::command(async)]
pub(crate) fn resume_rate_limited_session(
    session_id: String,
    workspace_path: String,
    prompt: Option<String>,
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
    agent_source: Option<String>,
    allow_retired: Option<bool>,
    rewind_from_refusal: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    // Taken over by another session: the app asks the boss first and resends
    // with `allowRetired`.
    claw_fleet_core::agent_source::guard_manual_resume(&session_id, allow_retired.unwrap_or(false))?;
    state.backend.resume_session(
        session_id,
        workspace_path,
        prompt,
        model,
        effort,
        permission_mode,
        agent_source.unwrap_or_default(),
        rewind_from_refusal,
    )
}

/// Send a follow-up message to a session that is still mid-turn. It is written
/// straight into the running turn when that session's socket is reachable, and
/// otherwise queued for delivery via `claude --resume` once the turn ends. The
/// returned [`Delivery`](claw_fleet_core::pending_message::Delivery) tells the
/// composer which of the two happened.
#[tauri::command(async)]
pub(crate) fn enqueue_session_message(
    session_id: String,
    workspace_path: String,
    text: String,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::pending_message::Delivery, String> {
    state
        .backend
        .enqueue_message(session_id, workspace_path, text)
}

/// Cancel one queued follow-up by chip position (`index` 0-based). Backs the "×"
/// on a queued-message chip. A stale index is a no-op success on the core side.
#[tauri::command(async)]
pub(crate) fn cancel_session_pending_message(
    session_id: String,
    index: usize,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.cancel_pending_message(session_id, index)
}

/// Async so the spawn never blocks the UI thread. The codex path
/// (`spawn_new_codex_session`) synchronously waits up to 30s for the child's
/// `thread.started` line to learn its thread id before returning — on the main
/// thread that froze the whole window. `spawn_blocking` moves that wait onto a
/// tokio worker; the claude path returns immediately regardless, so both stay
/// responsive.
#[tauri::command]
pub(crate) async fn spawn_new_claude_session(
    workspace_path: String,
    prompt: String,
    model: Option<String>,
    effort: Option<String>,
    permission_mode: Option<String>,
    // Which agent tool to launch: "claude" (or omitted) / "codex".
    tool: Option<String>,
    // Start the session incognito (Claude only); omitted → a regular one.
    incognito: Option<bool>,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::session_launch::SpawnSessionResponse, String> {
    let backend = state.backend.clone();
    let incognito = incognito.unwrap_or(false);
    tokio::task::spawn_blocking(move || {
        backend.spawn_new_session(workspace_path, prompt, model, effort, permission_mode, tool, incognito)
    })
    .await
    .map_err(|e| format!("join: {e}"))?
}

/// Absolute path of the pure-chat workspace. The launcher
/// pins it as a fixed entry — it has no prior sessions to be discovered from.
#[tauri::command(async)]
pub(crate) fn chat_workspace(state: tauri::State<'_, AppState>) -> Result<String, String> {
    state.backend.chat_workspace()
}

/// One level of directories under `path` (`None` = home), for the launcher's
/// workspace picker.
///
/// Exists alongside Tauri's native dialog plugin because the browser build has
/// no native dialog at all — a tab can only be served a listing.
#[tauri::command(async)]
pub(crate) fn browse_dir(
    state: tauri::State<'_, AppState>,
    path: Option<String>,
) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
    state.backend.browse_dir(path)
}

/// Make one directory under `path` and answer with the new directory's listing
/// — the picker's "new folder", for `browse_dir`'s reason.
#[tauri::command(async)]
pub(crate) fn create_dir(
    state: tauri::State<'_, AppState>,
    path: Option<String>,
    name: String,
) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
    state.backend.create_dir(path, name)
}

/// List directories on an rca executor host — the picker one ssh hop past
/// [`browse_dir`]. The ssh originates from this machine, which owns the keys
/// and the ssh-config aliases.
#[tauri::command(async)]
pub(crate) fn remote_browse_dir(
    state: tauri::State<'_, AppState>,
    ssh_target: String,
    path: Option<String>,
) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
    state.backend.remote_browse_dir(ssh_target, path)
}

/// Probe one rca executor host (reachable / rca installed / speaks `--stdio`).
/// Never fails: an unreachable host comes back as a status with a reason, which
/// is what a badge needs.
#[tauri::command(async)]
pub(crate) fn remote_host_health(
    state: tauri::State<'_, AppState>,
    ssh_target: String,
) -> claw_fleet_core::remote_host::HostHealth {
    state.backend.remote_host_health(ssh_target)
}

/// Make one directory on an rca executor host and answer with its listing.
#[tauri::command(async)]
pub(crate) fn remote_create_dir(
    state: tauri::State<'_, AppState>,
    ssh_target: String,
    path: Option<String>,
    name: String,
) -> Result<claw_fleet_core::workspace_browse::BrowseDirResponse, String> {
    state.backend.remote_create_dir(ssh_target, path, name)
}

/// The ssh host book — list / upsert / remove. These are the machines this
/// desktop can ssh into as rca executors, which is what a workspace's `hostId`
/// is resolved against when a session spawns.
#[tauri::command(async)]
pub(crate) fn list_ssh_hosts(
    state: tauri::State<'_, AppState>,
) -> Vec<claw_fleet_core::remote_host::SshHost> {
    state.backend.list_ssh_hosts()
}

#[tauri::command(async)]
pub(crate) fn upsert_ssh_host(
    state: tauri::State<'_, AppState>,
    host: claw_fleet_core::remote_host::SshHost,
) -> Result<Vec<claw_fleet_core::remote_host::SshHost>, String> {
    state.backend.upsert_ssh_host(host)
}

#[tauri::command(async)]
pub(crate) fn remove_ssh_host(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<Vec<claw_fleet_core::remote_host::SshHost>, String> {
    state.backend.remove_ssh_host(id)
}

/// Remote-workspace registry (rca-routed workspaces) — list / upsert / remove.
#[tauri::command(async)]
pub(crate) fn list_remote_workspaces(
    state: tauri::State<'_, AppState>,
) -> claw_fleet_core::remote_workspace::RemoteWorkspacesConfig {
    state.backend.list_remote_workspaces()
}

#[tauri::command(async)]
pub(crate) fn upsert_remote_workspace(
    state: tauri::State<'_, AppState>,
    entry: claw_fleet_core::remote_workspace::RemoteWorkspace,
) -> Result<claw_fleet_core::remote_workspace::RemoteWorkspacesConfig, String> {
    state.backend.upsert_remote_workspace(entry)
}

#[tauri::command(async)]
pub(crate) fn remove_remote_workspace(
    state: tauri::State<'_, AppState>,
    path: String,
) -> Result<claw_fleet_core::remote_workspace::RemoteWorkspacesConfig, String> {
    state.backend.remove_remote_workspace(path)
}

#[tauri::command(async)]
pub(crate) fn get_auto_resume_config(
    state: tauri::State<'_, AppState>,
) -> claw_fleet_core::auto_resume::AutoResumeConfig {
    state.backend.get_auto_resume_config()
}

#[tauri::command(async)]
pub(crate) fn set_auto_resume_config(
    config: claw_fleet_core::auto_resume::AutoResumeConfig,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.set_auto_resume_config(config)
}

#[tauri::command(async)]
pub(crate) fn get_plan_revive_config(
    state: tauri::State<'_, AppState>,
) -> claw_fleet_core::plan_revive::PlanReviveConfig {
    state.backend.get_plan_revive_config()
}

#[tauri::command(async)]
pub(crate) fn set_plan_revive_config(
    config: claw_fleet_core::plan_revive::PlanReviveConfig,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.set_plan_revive_config(config)
}

#[tauri::command(async)]
pub(crate) fn get_resume_triggers_config(
    state: tauri::State<'_, AppState>,
) -> claw_fleet_core::resume_triggers::ResumeTriggersConfig {
    state.backend.get_resume_triggers_config()
}

#[tauri::command(async)]
pub(crate) fn set_resume_triggers_config(
    config: claw_fleet_core::resume_triggers::ResumeTriggersConfig,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.set_resume_triggers_config(config)
}

/// Accept tasks from the task list (验收 / 全部验收): each named session's task
/// is marked completed across its relay chain. Returns how many tasks were
/// stamped. `(async)`: it re-enriches and re-emits the whole session list.
#[tauri::command(async)]
pub(crate) fn accept_tasks(
    session_ids: Vec<String>,
    state: tauri::State<'_, AppState>,
) -> Result<usize, String> {
    Ok(state.backend.accept_tasks(&session_ids))
}

/// The profile (type + goal) of the task a session belongs to.
#[tauri::command]
pub(crate) fn get_task_profile(
    session_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::task_profile::TaskProfile, String> {
    Ok(state.backend.get_task_profile(&session_id))
}

/// The boss rewriting a task's type and/or goal from the task view. A goal
/// change needs `goal_reason`. `(async)`: it re-emits the whole session list.
#[tauri::command(async)]
pub(crate) fn set_task_profile(
    session_id: String,
    task_type: Option<claw_fleet_core::task_profile::TaskType>,
    goal: Option<String>,
    goal_reason: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::task_profile::TaskProfile, String> {
    state
        .backend
        .set_task_profile(&claw_fleet_core::task_profile::SetTaskProfileRequest {
            session_id,
            task_type,
            goal,
            goal_reason,
        })
}

/// A task coordinator's sub-tasks classified for recovery. Probes every
/// sub-task's transcript tail, so it runs on the blocking pool.
#[tauri::command]
pub(crate) async fn list_subtask_recovery(
    session_id: String,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<claw_fleet_core::subtask_recovery::SubtaskStatus>, String> {
    let backend = state.backend.clone();
    crate::gui::blocking::run_blocking(move || backend.list_subtask_recovery(&session_id)).await
}

/// Resume the chosen sub-tasks (恢复中断的子任务). Answers one outcome per id;
/// refusals ride in the outcome, not as an error.
#[tauri::command]
pub(crate) async fn resume_subtasks(
    session_ids: Vec<String>,
    prompt: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<Vec<claw_fleet_core::subtask_recovery::ResumeOutcome>, String> {
    let backend = state.backend.clone();
    crate::gui::blocking::run_blocking(move || {
        backend.resume_subtasks(&session_ids, prompt.as_deref())
    })
    .await
}

/// Reopen tasks (改回进行中 / 撤销验收): clear the outcome across each named
/// task's relay chain without relaunching it. Returns how many tasks.
#[tauri::command(async)]
pub(crate) fn reopen_tasks(
    session_ids: Vec<String>,
    state: tauri::State<'_, AppState>,
) -> Result<usize, String> {
    Ok(state.backend.reopen_tasks(&session_ids))
}

/// Set (or clear, when `mark` is null) the human's manual review mark for a
/// session. Written to the local side-channel file.
#[tauri::command(async)]
pub(crate) fn set_session_mark(
    session_id: String,
    workspace_path: String,
    mark: Option<claw_fleet_core::session_mark::SessionMark>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state
        .backend
        .set_session_mark(session_id, workspace_path, mark)
}

/// Set (or clear, when `title` is null/empty) the human's manual title override
/// for a session. Written to the local side-channel file.
///
/// `(async)`: the write itself is one small per-session file, but it is
/// followed by `restamp_marks_and_emit`, which re-enriches the whole session
/// list (four passes, each reading files) and then emits the entire
/// `Vec<SessionInfo>`. That is far too much to run inlined on the event loop —
/// this command was simply missed by the 2026-07-16 sweep that moved every
/// other `state.backend` delegate off it. Each title lives in its own file, so
/// there is no shared read-modify-write to lose the main thread's serialization
/// over.
#[tauri::command(async)]
pub(crate) fn set_session_title(
    session_id: String,
    workspace_path: String,
    title: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state
        .backend
        .set_session_title(session_id, workspace_path, title)
}

// ── Keep-awake (caffeinate -i equivalent) ────────────────────────────────────
// Desktop-local power state, a plain command rather than a `LocalBackend`
// method: the assertion controls the desktop process itself (like app_nap /
// tray). See keep_awake.rs.

#[tauri::command]
pub(crate) fn keep_awake_supported() -> bool {
    crate::keep_awake::is_supported()
}

#[tauri::command]
pub(crate) fn get_keep_awake() -> bool {
    crate::keep_awake::is_enabled()
}

#[tauri::command]
pub(crate) fn set_keep_awake(app: tauri::AppHandle, enabled: bool) -> Result<bool, String> {
    let state = crate::keep_awake::set_enabled(enabled)?;
    // Keep the main-window toolbar button and the standalone settings window
    // in sync — both listen for this event.
    let _ = app.emit("keep-awake-changed", state);
    Ok(state)
}
