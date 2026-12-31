use super::*;

// ── Elicitation (AskUserQuestion interception) ──────────────────────────────

#[tauri::command(async)]
pub(crate) fn apply_elicitation_hook(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.apply_elicitation_hook()
}

#[tauri::command(async)]
pub(crate) fn remove_elicitation_hook(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_elicitation_hook()
}

#[tauri::command(async)]
pub(crate) fn apply_interaction_mode(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let title = state.user_title.lock().unwrap().clone();
    let locale = state.locale.lock().unwrap().clone();
    state.backend.apply_interaction_mode(&title, &locale)
}

#[tauri::command(async)]
pub(crate) fn remove_interaction_mode(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_interaction_mode()
}

#[tauri::command(async)]
pub(crate) fn apply_wiki_guidance(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let locale = state.locale.lock().unwrap().clone();
    state.backend.apply_wiki_guidance(&locale)
}

#[tauri::command(async)]
pub(crate) fn remove_wiki_guidance(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_wiki_guidance()
}

#[tauri::command(async)]
pub(crate) fn apply_model_guidance(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let locale = state.locale.lock().unwrap().clone();
    state.backend.apply_model_guidance(&locale)
}

#[tauri::command(async)]
pub(crate) fn remove_model_guidance(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_model_guidance()
}

#[tauri::command(async)]
pub(crate) fn apply_session_title_guidance(
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    let title = state.user_title.lock().unwrap().clone();
    let locale = state.locale.lock().unwrap().clone();
    state.backend.apply_session_title_guidance(&title, &locale)
}

#[tauri::command(async)]
pub(crate) fn remove_session_title_guidance(
    state: tauri::State<'_, AppState>,
) -> Result<(), String> {
    state.backend.remove_session_title_guidance()
}

#[tauri::command(async)]
pub(crate) fn get_interaction_diagnostics(
    state: tauri::State<'_, AppState>,
) -> Vec<claw_fleet_core::interaction_mode_diagnostics::DiagnosticCheck> {
    state.backend.interaction_diagnostics()
}

#[tauri::command]
pub(crate) fn test_decision_frontend_only(
    app: tauri::AppHandle,
) -> Result<claw_fleet_core::interaction_mode_test::TestRunResult, String> {
    use tauri::Emitter;
    let req = claw_fleet_core::interaction_mode_test::build_test_request();
    app.emit("elicitation-request", &req)
        .map_err(|e| format!("emit elicitation-request: {e}"))?;
    Ok(claw_fleet_core::interaction_mode_test::TestRunResult {
        kind: "frontend_only".into(),
        request_id: Some(req.id),
        message: "Synthetic event emitted directly to the Tauri listener — no file or SSE involved"
            .into(),
        claude_output: None,
    })
}

#[tauri::command]
pub(crate) async fn test_decision_end_to_end(
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::interaction_mode_test::TestRunResult, String> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.test_decision_end_to_end())
        .await
        .map_err(|e| format!("task join error: {e}"))?
}

#[tauri::command]
pub(crate) async fn test_decision_via_claude_cli(
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::interaction_mode_test::TestRunResult, String> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.test_decision_via_claude_cli())
        .await
        .map_err(|e| format!("task join error: {e}"))?
}

#[tauri::command]
pub(crate) async fn test_fleet_ask_end_to_end(
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::interaction_mode_test::TestRunResult, String> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.test_fleet_ask_end_to_end())
        .await
        .map_err(|e| format!("task join error: {e}"))?
}

#[tauri::command]
pub(crate) async fn test_fleet_ask_via_claude_cli(
    state: tauri::State<'_, AppState>,
) -> Result<claw_fleet_core::interaction_mode_test::TestRunResult, String> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.test_fleet_ask_via_claude_cli())
        .await
        .map_err(|e| format!("task join error: {e}"))?
}

#[tauri::command(async)]
pub(crate) fn apply_prd_mode(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let title = state.user_title.lock().unwrap().clone();
    let locale = state.locale.lock().unwrap().clone();
    state.backend.apply_prd_mode(&title, &locale)
}

#[tauri::command(async)]
pub(crate) fn apply_recent_sessions(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.apply_recent_sessions()
}

#[tauri::command]
pub(crate) fn remove_recent_sessions(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_recent_sessions()
}

#[tauri::command(async)]
pub(crate) fn apply_notes_hint(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.apply_notes_hint()
}

#[tauri::command]
pub(crate) fn remove_notes_hint(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_notes_hint()
}

#[tauri::command(async)]
pub(crate) fn apply_lessons(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.apply_lessons()
}

#[tauri::command]
pub(crate) fn remove_lessons(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_lessons()
}

#[tauri::command]
pub(crate) fn remove_prd_mode(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.backend.remove_prd_mode()
}

/// Mirror the Claude concept toggles onto codex's AGENTS.md. Called by the
/// desktop after any concept toggle (interaction / PRD / wiki / model) and on
/// startup, so codex's per-concept blocks always match the Claude sentinels.
#[tauri::command(async)]
pub(crate) fn reconcile_codex_guidance(state: tauri::State<'_, AppState>) -> Result<(), String> {
    let title = state.user_title.lock().unwrap().clone();
    let locale = state.locale.lock().unwrap().clone();
    state.backend.reconcile_codex_guidance(&title, &locale)
}

#[tauri::command(async)]
pub(crate) fn respond_to_elicitation(
    state: tauri::State<'_, AppState>,
    id: String,
    declined: bool,
    answers: std::collections::HashMap<String, String>,
    task_outcome: Option<claw_fleet_core::task_outcome::TaskOutcome>,
) -> Result<(), String> {
    state
        .backend
        .respond_to_elicitation(&id, declined, answers, task_outcome)
}

#[tauri::command(async)]
pub(crate) fn respond_to_fleet_ask(
    state: tauri::State<'_, AppState>,
    id: String,
    cancelled: bool,
    answers: std::collections::BTreeMap<String, String>,
    task_outcome: Option<claw_fleet_core::task_outcome::TaskOutcome>,
) -> Result<(), String> {
    state
        .backend
        .respond_to_fleet_ask(&id, cancelled, answers, task_outcome)
}

#[tauri::command(async)]
pub(crate) fn respond_to_permission_prompt(
    state: tauri::State<'_, AppState>,
    id: String,
    allow: bool,
    always_allow: Option<bool>,
    always_allow_server: Option<bool>,
    reason: Option<String>,
) -> Result<(), String> {
    state
        .backend
        .respond_to_permission_prompt(
            &id,
            allow,
            always_allow.unwrap_or(false),
            always_allow_server.unwrap_or(false),
            reason,
        )
}

#[tauri::command(async)]
pub(crate) fn list_permission_grants(
    state: tauri::State<'_, AppState>,
) -> Vec<claw_fleet_core::permission_grants::PermissionGrant> {
    state.backend.list_permission_grants()
}

#[tauri::command(async)]
pub(crate) fn remove_permission_grant(
    state: tauri::State<'_, AppState>,
    tool_name: String,
) -> Result<(), String> {
    state.backend.remove_permission_grant(&tool_name)
}

#[tauri::command(async)]
pub(crate) fn respond_to_a2ui_render(
    state: tauri::State<'_, AppState>,
    id: String,
    cancelled: bool,
    action_name: Option<String>,
    action_context: std::collections::BTreeMap<String, String>,
) -> Result<(), String> {
    state
        .backend
        .respond_to_a2ui_render(&id, cancelled, action_name, action_context)
}

#[tauri::command(async)]
pub(crate) fn upload_elicitation_attachment(
    state: tauri::State<'_, AppState>,
    source_path: String,
    from_clipboard: bool,
) -> Result<String, String> {
    state
        .backend
        .upload_attachment(std::path::Path::new(&source_path), from_clipboard)
}

/// Writes clipboard/drag-drop bytes to the OS temp dir and returns the absolute
/// path so the caller can feed it to `upload_elicitation_attachment`.
///
/// The bytes arrive base64-encoded rather than as a JSON array of integers:
/// Tauri's IPC is JSON, and `[137,80,78,71,…]` costs ~3.6 bytes of text per byte
/// of image — a 3 MB screenshot printed as 10.7 MB of JSON for the webview to
/// serialize and serde to parse. Base64 is 1.33x, and both ends encode it in
/// native code (`FileReader.readAsDataURL` / the `base64` crate).
// Threadpool: writes up to `MAX_ATTACHMENT_BYTES` to disk. The filename carries
// nanos + pid, so concurrent pastes cannot collide on a destination path.
#[tauri::command(async)]
pub(crate) fn stage_pasted_attachment(
    bytes_b64: String,
    extension: String,
) -> Result<String, String> {
    use base64::Engine as _;
    use std::time::{SystemTime, UNIX_EPOCH};
    // Checked before decoding too: base64 never shrinks, so an over-budget
    // payload can be refused without materializing it.
    if (bytes_b64.len() as u64) > claw_fleet_core::ui_types::MAX_ATTACHMENT_BYTES * 2 {
        return Err("attachment too large".to_string());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(bytes_b64.as_bytes())
        .map_err(|e| format!("pasted attachment was not valid base64: {e}"))?;
    if (bytes.len() as u64) > claw_fleet_core::ui_types::MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "attachment too large: {} bytes (max {})",
            bytes.len(),
            claw_fleet_core::ui_types::MAX_ATTACHMENT_BYTES
        ));
    }
    let dir = std::env::temp_dir().join("fleet-pasted");
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let ext = extension.trim_start_matches('.');
    let filename = if ext.is_empty() {
        format!("paste-{nanos}-{pid}.bin")
    } else {
        format!("paste-{nanos}-{pid}.{ext}")
    };
    let dest = dir.join(&filename);
    std::fs::write(&dest, &bytes).map_err(|e| e.to_string())?;
    Ok(dest.to_string_lossy().into_owned())
}

/// Reads the contents of an arbitrary local file path so the renderer can
/// turn a `plugin-dialog` selection into the same `bytes` payload that the
/// existing paste / drag-drop path produces.
// Threadpool: reads a whole picked file into memory before the size check can
// reject it, so a large or network-mounted path is a multi-second blocking read.
#[tauri::command(async)]
pub(crate) fn read_local_file_bytes(path: String) -> Result<Vec<u8>, String> {
    let bytes = std::fs::read(&path).map_err(|e| e.to_string())?;
    if (bytes.len() as u64) > claw_fleet_core::ui_types::MAX_ATTACHMENT_BYTES {
        return Err(format!(
            "file too large: {} bytes (max {})",
            bytes.len(),
            claw_fleet_core::ui_types::MAX_ATTACHMENT_BYTES
        ));
    }
    Ok(bytes)
}
