use super::*;

// ── Workspace command runner (file page) ─────────────────────────────────────

/// Which optional surfaces this host exposes — read once at boot by `App.tsx`.
///
/// Not routed through `LocalBackend`: the flags are a property of *this*
/// process's launch environment (`FLEET_TERMINAL`), not of a data store the
/// backend owns, and the browser build asks the same question of whichever
/// `fleet serve` served it (`GET /host_features`).
#[tauri::command(async)]
pub(crate) fn host_features() -> claw_fleet_core::feature_flags::HostFeatures {
    claw_fleet_core::feature_flags::host_features()
}

/// On the blocking pool: `list_procs` reaps exited children and takes the proc
/// registry's lock, and the file page polls it — 5 copies were parked on async
/// workers during the 2026-09-10 cold start.
#[tauri::command]
pub(crate) async fn list_workspace_procs(
    since: Option<u64>,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::proc_runner::ProcListing, String> {
    let backend = state.backend.clone();
    super::blocking::run_blocking(move || backend.list_procs_since(since)).await
}

#[tauri::command(async)]
pub(crate) fn run_workspace_proc(
    workspace_path: String,
    command: String,
    cols: u16,
    rows: u16,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::proc_runner::ProcRecord, String> {
    state
        .backend
        .spawn_proc(workspace_path, command, cols, rows)
}

#[tauri::command(async)]
pub(crate) fn kill_workspace_proc(
    id: String,
    force: bool,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.kill_proc(id, force)
}

/// One proc/job record without its output (the job card's status poll).
#[tauri::command(async)]
pub(crate) fn get_workspace_proc(
    id: String,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::proc_runner::ProcRecord, String> {
    state.backend.proc_get(id)
}

#[tauri::command(async)]
pub(crate) fn read_workspace_proc_output(
    id: String,
    offset: Option<u64>,
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::proc_runner::ProcOutputChunk, String> {
    state.backend.proc_output(id, offset)
}

#[tauri::command(async)]
pub(crate) fn write_workspace_proc_input(
    id: String,
    data_b64: String,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.proc_input(id, data_b64)
}

#[tauri::command(async)]
pub(crate) fn resize_workspace_proc(
    id: String,
    cols: u16,
    rows: u16,
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.proc_resize(id, cols, rows)
}

#[tauri::command(async)]
pub(crate) fn clear_workspace_procs(
    id: Option<String>,
    workspace_path: Option<String>,
    state: tauri::State<'_, AppState>,
) -> Result<u32, String> {
    state.backend.clear_procs(id, workspace_path)
}
