//! Image generation and conversational revision via Antigravity CLI (`agy`).
//!
//! `agy` ships a built-in `image-generator` subagent that writes generated
//! raster images directly into `<agy_home>/brain/<conversation_id>/`. This
//! module drives `agy -p ... --output-format json --dangerously-skip-permissions`
//! (and `--conversation <id>` for follow-up edits) so Fleet's `fleet__image` /
//! `fleet__image_edit` tools can use `agy` either explicitly (`backend: "agy"`
//! or `FLEET_IMAGE_BACKEND=agy`) or as an automatic fallback when no OpenAI /
//! Codex credentials are configured.
//!
//! **Why we locate output by conversation id rather than parsing prose.**
//! Like [`crate::codex_image`], the JSON output carries a structured
//! `conversation_id` while the file paths appear only in the agent's prose.
//! Scanning `<agy_home>/brain/<conversation_id>/` for image files avoids
//! brittle text parsing.
//!
//! **Handle shape.** Results carry `thread_id = format!("agy-{conv_id}")`.
//! [`crate::codex_image::thread_images_dir`] routes `agy-` handles here, so
//! `fleet-genimage://`, `fleet serve`, and the desktop/mobile thumbnail views
//! work unchanged.

use std::collections::HashMap;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant, SystemTime};

use serde_json::Value;

use crate::codex_image::{GenerateImageResult, GeneratedImage, TurnEvent};

/// Handle prefix distinguishing an `agy` image conversation from a native
/// `img-` handle or a bare Codex UUID.
pub const HANDLE_PREFIX: &str = "agy-";

/// Default hard timeout for one `agy` image generation / edit turn.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(300);

/// Optional generation knobs forwarded from `fleet__image` / `fleet__image_edit`.
///
/// `agy` does not natively support these parameters as structured flags; they
/// are folded into prompt guidance on a best-effort basis and reported in the
/// result provenance so callers know what was not natively honoured.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AgyImageOptions {
    pub size: Option<String>,
    pub quality: Option<String>,
    pub background: Option<String>,
    pub output_format: Option<String>,
    pub n: Option<u8>,
    pub model: Option<String>,
}

// ── Handle & directory helpers ──────────────────────────────────────────────

/// Guard against a conversation id escaping its directory.
fn id_is_safe(id: &str) -> bool {
    !id.is_empty()
        && !id.contains('/')
        && !id.contains('\\')
        && !id.contains("..")
        && !Path::new(id).is_absolute()
}

/// Whether `handle` is an `agy-<conversation_id>` handle.
pub fn is_agy_handle(handle: &str) -> bool {
    conversation_id(handle).is_some()
}

/// Extract the bare `<conversation_id>` from an `agy-<conversation_id>` handle.
pub fn conversation_id(handle: &str) -> Option<&str> {
    let rest = handle.trim().strip_prefix(HANDLE_PREFIX)?;
    id_is_safe(rest).then_some(rest)
}

/// Directory where `agy` writes images for `conv_id`:
/// `<agy_home>/brain/<conv_id>`.
pub fn conv_images_dir(conv_id: &str) -> Option<PathBuf> {
    let id = conv_id.trim();
    if !id_is_safe(id) {
        return None;
    }
    crate::agy_source::agy_home().map(|h| h.join("brain").join(id))
}

/// Directory where images live for an `agy-<conv_id>` handle.
pub fn handle_dir(handle: &str) -> Option<PathBuf> {
    conversation_id(handle).and_then(conv_images_dir)
}

/// Whether the local `agy` executable is available for image generation.
pub fn is_available() -> bool {
    crate::agy_source::find_agy_binary().is_some()
}

// ── Internal-conversation marking ───────────────────────────────────────────
//
// An `agy -p` image generation turn creates a real conversation under
// `~/.gemini/antigravity-cli/`, which `agy_source::scan_sessions` would
// otherwise surface in the regular agy session list. Mirroring
// `codex_image::mark_internal_thread`, we drop an empty marker file under
// `~/.fleet/agy-internal-conversations/<conv_id>` and filter marked ids out in
// `agy_source`.

fn internal_conv_dir() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join("agy-internal-conversations"))
}

fn internal_conv_path(conv_id: &str) -> Option<PathBuf> {
    let id = conv_id.trim();
    if !id_is_safe(id) {
        return None;
    }
    internal_conv_dir().map(|d| d.join(id))
}

/// Record that `conv_id` was created internally by Fleet's image tool and
/// should not appear in regular `agy` session listings. Best-effort.
pub fn mark_internal_conversation(conv_id: &str) {
    let Some(path) = internal_conv_path(conv_id) else {
        return;
    };
    if let Some(parent) = path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            crate::log_debug(&format!("agy_image: create internal-conv dir: {e}"));
            return;
        }
    }
    if let Err(e) = std::fs::write(&path, b"") {
        crate::log_debug(&format!(
            "agy_image: mark internal conversation {conv_id}: {e}"
        ));
    }
}

/// Every marked conversation id. The listing is kept while the directory's
/// mtime stands (and is old enough to trust), so a scan pays one `stat`
/// rather than one per session.
pub fn internal_conversations() -> std::sync::Arc<std::collections::HashSet<String>> {
    use std::collections::HashSet;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, SystemTime};
    type Listing = (PathBuf, SystemTime, Arc<HashSet<String>>);
    static KEPT: Mutex<Option<Listing>> = Mutex::new(None);

    let Some(dir) = internal_conv_dir() else {
        return Arc::default();
    };
    let Ok(mtime) = std::fs::metadata(&dir).and_then(|m| m.modified()) else {
        return Arc::default();
    };
    let mut kept = KEPT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((d, t, ids)) = kept.as_ref() {
        if *d == dir && *t == mtime {
            return ids.clone();
        }
    }
    let ids: Arc<HashSet<String>> = Arc::new(
        std::fs::read_dir(&dir)
            .into_iter()
            .flatten()
            .flatten()
            .filter_map(|e| e.file_name().into_string().ok())
            .collect(),
    );
    // A second marker inside one timestamp tick would not move the mtime.
    let settled = mtime.elapsed().is_ok_and(|age| age > Duration::from_secs(2));
    *kept = settled.then(|| (dir, mtime, ids.clone()));
    ids
}

/// Whether `conv_id` is an internal image-generation conversation.
pub fn is_internal_conversation(conv_id: &str) -> bool {
    internal_conv_path(conv_id).is_some_and(|p| p.exists())
}

// ── Prompt building & parameter degradation ─────────────────────────────────

const PROMPT_RULES: &str = "Generate a real raster image using your built-in image generation \
    capability (the image-generator subagent). Do not substitute SVG, HTML/CSS, or any \
    code-native stand-in, and do not move or copy the generated image out of your default \
    conversation artifact directory — leave it there and briefly report what you made.";

fn gcd(mut a: u32, mut b: u32) -> u32 {
    while b != 0 {
        let t = a % b;
        a = b;
        b = t;
    }
    a.max(1)
}

/// Turn `WIDTHxHEIGHT` into a human-readable aspect/orientation hint.
fn describe_size_hint(size: &str) -> String {
    let trimmed = size.trim();
    if let Some((w_s, h_s)) = trimmed.split_once('x') {
        if let (Ok(w), Ok(h)) = (w_s.parse::<u32>(), h_s.parse::<u32>()) {
            if w > 0 && h > 0 {
                let d = gcd(w, h);
                let rw = w / d;
                let rh = h / d;
                let orientation = if w > h {
                    "landscape"
                } else if h > w {
                    "portrait"
                } else {
                    "square"
                };
                return format!(
                    "Target dimensions / aspect ratio: {trimmed} ({rw}:{rh} {orientation})."
                );
            }
        }
    }
    format!("Target dimensions / aspect ratio: {trimmed}.")
}

fn options_guidance(opts: &AgyImageOptions) -> Vec<String> {
    let mut hints = Vec::new();
    if let Some(size) = opts.size.as_deref().map(str::trim).filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto")) {
        hints.push(describe_size_hint(size));
    }
    if let Some(bg) = opts.background.as_deref().map(str::trim).filter(|b| !b.is_empty() && !b.eq_ignore_ascii_case("auto")) {
        if bg.eq_ignore_ascii_case("transparent") {
            hints.push(
                "Background: transparent background if possible, otherwise isolate the subject cleanly on a plain solid background suitable for cutout."
                    .to_string(),
            );
        } else if bg.eq_ignore_ascii_case("opaque") {
            hints.push("Background: opaque, fully filled backdrop.".to_string());
        }
    }
    if let Some(q) = opts.quality.as_deref().map(str::trim).filter(|q| !q.is_empty() && !q.eq_ignore_ascii_case("auto")) {
        match q.to_ascii_lowercase().as_str() {
            "low" => hints.push("Detail level: a quick draft-level render is fine.".to_string()),
            "medium" => hints.push("Detail level: clean, balanced detail.".to_string()),
            "high" | "xhigh" | "max" => {
                hints.push("Detail level: high detail, sharp and polished final-asset finish.".to_string())
            }
            _ => {}
        }
    }
    if let Some(n) = opts.n.filter(|&n| n > 1) {
        hints.push(format!("Generate {n} distinct variations if possible."));
    }
    if let Some(fmt) = opts.output_format.as_deref().map(str::trim).filter(|f| !f.is_empty()) {
        hints.push(format!("Preferred image format: {fmt}."));
    }
    hints
}

fn reference_images_guidance(images: &[String], is_edit: bool) -> Option<String> {
    let paths: Vec<&str> = images
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    if paths.is_empty() {
        return None;
    }
    let header = if is_edit {
        "Additional reference image(s) on disk for this revision:"
    } else {
        "Reference image(s) on disk (use them to inform style, composition, or subject — generate a new image rather than returning them verbatim):"
    };
    let list = paths
        .iter()
        .map(|p| format!("- {p}"))
        .collect::<Vec<_>>()
        .join("\n");
    Some(format!("{header}\n{list}"))
}

/// Build the prompt sent to `agy -p` for a fresh generation.
pub fn build_generate_prompt(
    description: &str,
    images: &[String],
    opts: &AgyImageOptions,
) -> String {
    let mut parts = vec![PROMPT_RULES.to_string()];
    if let Some(refs) = reference_images_guidance(images, false) {
        parts.push(refs);
    }
    let hints = options_guidance(opts);
    if !hints.is_empty() {
        parts.push(format!("Best-effort preferences:\n- {}", hints.join("\n- ")));
    }
    parts.push(format!("Image description:\n{}", description.trim()));
    parts.join("\n\n")
}

/// Build the prompt sent to `agy -p ... --conversation <id>` for a revision.
pub fn build_edit_prompt(
    instruction: &str,
    images: &[String],
    opts: &AgyImageOptions,
) -> String {
    let mut parts = vec![format!(
        "Revise the image you generated earlier in this conversation. Change only what the \
         instruction below asks for and keep everything else unchanged. {PROMPT_RULES}"
    )];
    if let Some(refs) = reference_images_guidance(images, true) {
        parts.push(refs);
    }
    let hints = options_guidance(opts);
    if !hints.is_empty() {
        parts.push(format!("Best-effort preferences:\n- {}", hints.join("\n- ")));
    }
    parts.push(format!("Revision instruction:\n{}", instruction.trim()));
    parts.join("\n\n")
}

/// Parameters supplied by the caller that `agy` does not natively support.
pub fn unsupported_params(opts: &AgyImageOptions) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(m) = opts.model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        out.push(format!("model={m}"));
    }
    if let Some(s) = opts
        .size
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        out.push(format!("size={s}"));
    }
    if let Some(q) = opts
        .quality
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        out.push(format!("quality={q}"));
    }
    if let Some(b) = opts
        .background
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("auto"))
    {
        out.push(format!("background={b}"));
    }
    if let Some(f) = opts
        .output_format
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        out.push(format!("output_format={f}"));
    }
    if let Some(n) = opts.n.filter(|&n| n > 1) {
        out.push(format!("n={n}"));
    }
    out
}

/// Honest one-line provenance surfaced in `GenerateImageResult.timeline`.
pub fn provenance(opts: &AgyImageOptions) -> String {
    let unsupported = unsupported_params(opts);
    if unsupported.is_empty() {
        "generated via agy".to_string()
    } else {
        format!(
            "generated via agy — not natively supported by agy (folded into prompt as best-effort guidance): {}",
            unsupported.join(", ")
        )
    }
}

// ── CLI invocation & JSON parsing ───────────────────────────────────────────

/// CLI args for a fresh generation turn.
pub fn build_generate_args(prompt: &str) -> Vec<String> {
    vec![
        "-p".to_string(),
        prompt.to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--dangerously-skip-permissions".to_string(),
    ]
}

/// CLI args for a follow-up edit turn on an existing `agy` conversation.
pub fn build_edit_args(conv_id: &str, prompt: &str) -> Vec<String> {
    vec![
        "-p".to_string(),
        prompt.to_string(),
        "--conversation".to_string(),
        conv_id.to_string(),
        "--output-format".to_string(),
        "json".to_string(),
        "--dangerously-skip-permissions".to_string(),
    ]
}

/// Parsed fields from `agy --output-format json` stdout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgyTurnOutput {
    pub conversation_id: String,
    pub response: String,
}

/// Parse the JSON payload printed by `agy -p ... --output-format json`.
///
/// Accepts either a single JSON document on stdout or a JSON object on the
/// last `{`-prefixed line (matching `agy_usage::command_data` in case boot
/// messages appear before the JSON).
pub fn parse_json_output(stdout: &str) -> Result<AgyTurnOutput, String> {
    let trimmed = stdout.trim();
    if trimmed.is_empty() {
        return Err("agy printed no output".to_string());
    }
    let v: Value = serde_json::from_str(trimmed)
        .or_else(|_| {
            let line = trimmed
                .lines()
                .rev()
                .find(|l| l.trim_start().starts_with('{'))
                .ok_or_else(|| format!("agy printed no JSON; output: {}", tail(trimmed)))?;
            serde_json::from_str(line.trim())
                .map_err(|e| format!("agy printed unparseable JSON: {e}"))
        })?;

    let status = v.get("status").and_then(Value::as_str).unwrap_or("");
    let error = v
        .get("error")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|e| !e.is_empty());
    if status.eq_ignore_ascii_case("ERROR") {
        let conv = v
            .get("conversation_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|c| !c.is_empty());
        if let Some(id) = conv {
            // Even a failed turn leaves a conversation row in agy's DB; mark it
            // internal before returning the error so it does not pollute lists.
            mark_internal_conversation(id);
        }
        return Err(format!(
            "agy turn failed: {}",
            error.unwrap_or("unknown error")
        ));
    }

    let conversation_id = v
        .get("conversation_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or("")
        .to_string();
    let response = v
        .get("response")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();

    Ok(AgyTurnOutput {
        conversation_id,
        response,
    })
}

fn tail(s: &str) -> String {
    let s = s.trim();
    const MAX: usize = 400;
    if s.chars().count() <= MAX {
        return s.to_string();
    }
    let skip = s.chars().count() - MAX;
    format!("…{}", s.chars().skip(skip).collect::<String>())
}

fn validate_images(images: &[String]) -> Result<(), String> {
    for path in images.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !Path::new(path).is_file() {
            return Err(format!("attachment not found: {path}"));
        }
    }
    Ok(())
}

/// Snapshot of image files in a directory before an edit turn: path → (bytes, mtime).
fn snapshot_images(dir: &Path) -> HashMap<String, (u64, Option<SystemTime>)> {
    crate::codex_image::collect_images_in(dir)
        .into_iter()
        .map(|img| {
            let mtime = std::fs::metadata(&img.path)
                .ok()
                .and_then(|m| m.modified().ok());
            (img.path, (img.bytes, mtime))
        })
        .collect()
}

/// Images in `after` that are new since `before` (or modified in-place if no
/// brand-new filename appeared).
fn diff_images(
    before: &HashMap<String, (u64, Option<SystemTime>)>,
    after: Vec<GeneratedImage>,
) -> Vec<GeneratedImage> {
    let brand_new: Vec<GeneratedImage> = after
        .iter()
        .filter(|img| !before.contains_key(&img.path))
        .cloned()
        .collect();
    if !brand_new.is_empty() {
        return brand_new;
    }
    // Fallback: if the subagent overwrote an existing filename, detect by size or mtime change.
    after
        .into_iter()
        .filter(|img| {
            let Some((old_bytes, old_mtime)) = before.get(&img.path) else {
                return true;
            };
            if img.bytes != *old_bytes {
                return true;
            }
            let new_mtime = std::fs::metadata(&img.path)
                .ok()
                .and_then(|m| m.modified().ok());
            new_mtime != *old_mtime
        })
        .collect()
}

/// Spawn `agy` with Fleet's clean subprocess environment and a hard timeout.
fn run_agy(
    bin: &Path,
    args: &[String],
    workspace_path: &str,
    timeout: Duration,
) -> Result<String, String> {
    let mut cmd = crate::process_util::command(bin);
    cmd.args(args)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env_remove("FLEET_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let ws = workspace_path.trim();
    if !ws.is_empty() && Path::new(ws).is_dir() {
        cmd.current_dir(ws);
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("spawn {}: {e}", bin.display()))?;

    let mut stdout_pipe = child.stdout.take().ok_or("agy stdout unavailable")?;
    let mut stderr_pipe = child.stderr.take();
    let stdout_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout_pipe.read_to_end(&mut buf);
        buf
    });
    let stderr_reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(pipe) = stderr_pipe.as_mut() {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    });

    let started = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if started.elapsed() > timeout => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = stdout_reader.join();
                let _ = stderr_reader.join();
                return Err(format!(
                    "agy image generation timed out after {}s",
                    timeout.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("wait agy: {e}")),
        }
    };

    let stdout = String::from_utf8_lossy(&stdout_reader.join().unwrap_or_default()).into_owned();
    let stderr = String::from_utf8_lossy(&stderr_reader.join().unwrap_or_default()).into_owned();

    if !status.success() && stdout.trim().is_empty() {
        return Err(format!(
            "agy exited {:?}: {}",
            status.code(),
            tail(&stderr)
        ));
    }

    Ok(stdout)
}

fn resolve_agy() -> Result<PathBuf, String> {
    crate::agy_source::find_agy_binary().ok_or_else(|| {
        "Antigravity CLI (`agy`) not found (checked /opt/homebrew/bin/agy, /usr/local/bin/agy, ~/.local/bin/agy, and PATH)".to_string()
    })
}

// ── Public entry points ─────────────────────────────────────────────────────

/// Generate a new image through `agy -p`.
pub fn generate_image(
    workspace_path: &str,
    description: &str,
    images: &[String],
    opts: &AgyImageOptions,
) -> Result<GenerateImageResult, String> {
    let description = description.trim();
    if description.is_empty() {
        return Err("description is required".to_string());
    }
    validate_images(images)?;
    let bin = resolve_agy()?;

    let prompt = build_generate_prompt(description, images, opts);
    let args = build_generate_args(&prompt);
    let stdout = run_agy(&bin, &args, workspace_path, DEFAULT_TIMEOUT)?;
    let turn = parse_json_output(&stdout)?;

    if turn.conversation_id.is_empty() {
        return Err(format!(
            "agy did not return a conversation_id; response: {}",
            tail(&turn.response)
        ));
    }

    mark_internal_conversation(&turn.conversation_id);

    let dir = conv_images_dir(&turn.conversation_id)
        .ok_or_else(|| format!("cannot determine agy brain dir for {}", turn.conversation_id))?;
    let found = crate::codex_image::collect_images_in(&dir);
    if found.is_empty() {
        return Err(format!(
            "agy produced no image in {}. Agent said: {}",
            dir.display(),
            if turn.response.trim().is_empty() {
                "(nothing)"
            } else {
                turn.response.trim()
            }
        ));
    }

    Ok(GenerateImageResult {
        thread_id: format!("{HANDLE_PREFIX}{}", turn.conversation_id),
        images: found,
        agent_message: turn.response,
        timeline: vec![TurnEvent {
            kind: "image".to_string(),
            text: provenance(opts),
        }],
    })
}

/// Revise an image from an earlier `agy-<conversation_id>` handle via
/// `agy -p <instruction> --conversation <conv_id>`.
pub fn edit_image(
    workspace_path: &str,
    handle: &str,
    instruction: &str,
    images: &[String],
    opts: &AgyImageOptions,
) -> Result<GenerateImageResult, String> {
    let conv_id = conversation_id(handle)
        .ok_or_else(|| format!("invalid agy image handle '{handle}'"))?;
    let instruction = instruction.trim();
    if instruction.is_empty() {
        return Err("instruction is required".to_string());
    }
    validate_images(images)?;
    let bin = resolve_agy()?;

    let dir = conv_images_dir(conv_id)
        .ok_or_else(|| format!("cannot determine agy brain dir for {conv_id}"))?;
    let before = snapshot_images(&dir);

    mark_internal_conversation(conv_id);

    let prompt = build_edit_prompt(instruction, images, opts);
    let args = build_edit_args(conv_id, &prompt);
    let stdout = run_agy(&bin, &args, workspace_path, DEFAULT_TIMEOUT)?;
    let turn = parse_json_output(&stdout)?;

    let effective_conv_id = if turn.conversation_id.is_empty() {
        conv_id.to_string()
    } else {
        turn.conversation_id
    };
    mark_internal_conversation(&effective_conv_id);

    let after_dir = conv_images_dir(&effective_conv_id).unwrap_or(dir);
    let after = crate::codex_image::collect_images_in(&after_dir);
    let found = diff_images(&before, after);

    if found.is_empty() {
        return Err(format!(
            "agy produced no new image in {}. Agent said: {}",
            after_dir.display(),
            if turn.response.trim().is_empty() {
                "(nothing)"
            } else {
                turn.response.trim()
            }
        ));
    }

    Ok(GenerateImageResult {
        thread_id: format!("{HANDLE_PREFIX}{effective_conv_id}"),
        images: found,
        agent_message: turn.response,
        timeline: vec![TurnEvent {
            kind: "image".to_string(),
            text: provenance(opts),
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handle_parsing_accepts_valid_and_rejects_traversal() {
        assert!(is_agy_handle("agy-abc-123"));
        assert_eq!(conversation_id("agy-abc-123"), Some("abc-123"));
        assert_eq!(conversation_id("  agy-abc-123  "), Some("abc-123"));

        for bad in [
            "",
            "agy-",
            "img-abc",
            "abc-123",
            "agy-../secret",
            "agy-a/b",
            "agy-a\\b",
        ] {
            assert!(!is_agy_handle(bad), "must reject {bad:?}");
            assert!(conversation_id(bad).is_none());
            assert!(handle_dir(bad).is_none());
        }
    }

    #[test]
    fn handle_dir_points_into_agy_brain_dir() {
        let dir = handle_dir("agy-conv-42").expect("agy home resolvable in test env");
        let s = dir.to_string_lossy();
        assert!(s.contains(".gemini"), "got {s}");
        assert!(s.contains("antigravity-cli"), "got {s}");
        assert!(s.ends_with("brain/conv-42") || s.ends_with("brain\\conv-42"), "got {s}");
    }

    #[test]
    fn build_args_match_verified_agy_cli_flags() {
        let gen = build_generate_args("draw a cat");
        assert_eq!(
            gen,
            vec![
                "-p",
                "draw a cat",
                "--output-format",
                "json",
                "--dangerously-skip-permissions",
            ]
        );

        let edit = build_edit_args("conv-99", "make it blue");
        assert_eq!(
            edit,
            vec![
                "-p",
                "make it blue",
                "--conversation",
                "conv-99",
                "--output-format",
                "json",
                "--dangerously-skip-permissions",
            ]
        );
    }

    #[test]
    fn parse_json_output_reads_conversation_id_and_response() {
        let raw = r#"{"conversation_id":"b5c8c69e-f84a-4a1b-9920-bae71af19484","status":"SUCCESS","response":"Generated cat.png","duration_seconds":12.3,"num_turns":2}"#;
        let out = parse_json_output(raw).unwrap();
        assert_eq!(out.conversation_id, "b5c8c69e-f84a-4a1b-9920-bae71af19484");
        assert_eq!(out.response, "Generated cat.png");
    }

    #[test]
    fn parse_json_output_handles_leading_log_lines() {
        let raw = "booting server...\n{\"conversation_id\":\"c-1\",\"status\":\"SUCCESS\",\"response\":\"ok\"}\n";
        let out = parse_json_output(raw).unwrap();
        assert_eq!(out.conversation_id, "c-1");
        assert_eq!(out.response, "ok");
    }

    #[test]
    fn parse_json_output_surfaces_error_status() {
        let raw = r#"{"conversation_id":"","status":"ERROR","error":"quota exceeded"}"#;
        let err = parse_json_output(raw).unwrap_err();
        assert!(err.contains("quota exceeded"), "{err}");
    }

    #[test]
    fn prompt_folds_unsupported_params_and_provenance_discloses_them() {
        let opts = AgyImageOptions {
            size: Some("1536x1024".into()),
            quality: Some("high".into()),
            background: Some("transparent".into()),
            output_format: Some("webp".into()),
            n: Some(2),
            model: Some("gpt-image-2.5-sunburst".into()),
        };
        let prompt = build_generate_prompt("a shiba inu", &["/tmp/ref.png".into()], &opts);
        assert!(prompt.contains("a shiba inu"), "{prompt}");
        assert!(prompt.contains("/tmp/ref.png"), "{prompt}");
        assert!(prompt.contains("1536x1024"), "{prompt}");
        assert!(prompt.contains("3:2 landscape"), "{prompt}");
        assert!(prompt.contains("transparent"), "{prompt}");
        assert!(prompt.contains("high detail"), "{prompt}");
        assert!(prompt.contains("2 distinct variations"), "{prompt}");
        assert!(prompt.contains("webp"), "{prompt}");

        let prov = provenance(&opts);
        assert!(prov.contains("generated via agy"), "{prov}");
        assert!(prov.contains("size=1536x1024"), "{prov}");
        assert!(prov.contains("quality=high"), "{prov}");
        assert!(prov.contains("background=transparent"), "{prov}");
        assert!(prov.contains("output_format=webp"), "{prov}");
        assert!(prov.contains("n=2"), "{prov}");
        assert!(prov.contains("model=gpt-image-2.5-sunburst"), "{prov}");
    }

    #[test]
    fn provenance_is_clean_when_only_defaults_or_auto_are_set() {
        let opts = AgyImageOptions {
            size: Some("auto".into()),
            quality: Some("auto".into()),
            background: Some("auto".into()),
            output_format: None,
            n: Some(1),
            model: None,
        };
        assert_eq!(provenance(&opts), "generated via agy");
    }

    #[test]
    fn internal_conversation_marker_roundtrips_under_fleet_home() {
        let home = crate::paths::fleet_home_guard_with(|| {
            let dir = std::env::temp_dir().join(format!(
                "fleet-agy-img-marker-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        });
        assert!(!is_internal_conversation("conv-internal-1"));
        mark_internal_conversation("conv-internal-1");
        assert!(is_internal_conversation("conv-internal-1"));
        assert!(!is_internal_conversation("../escape"));
        assert!(internal_conversations().contains("conv-internal-1"));
        mark_internal_conversation("conv-internal-2");
        assert_eq!(internal_conversations().len(), 2, "a new marker shows at once");
        let _ = std::fs::remove_dir_all(home.home());
    }

    #[test]
    fn diff_images_returns_only_new_files_for_follow_up_edit() {
        let td = tempfile::tempdir().unwrap();
        let first = td.path().join("first.png");
        std::fs::write(&first, vec![1u8; 50]).unwrap();
        let before = snapshot_images(td.path());

        let second = td.path().join("second.png");
        std::fs::write(&second, vec![2u8; 80]).unwrap();
        let after = crate::codex_image::collect_images_in(td.path());
        let diff = diff_images(&before, after);
        assert_eq!(diff.len(), 1);
        assert!(diff[0].path.ends_with("second.png"));
    }

    #[cfg(unix)]
    #[test]
    fn run_agy_strips_fleet_session_env_and_enforces_timeout() {
        use std::os::unix::fs::PermissionsExt as _;

        let td = tempfile::tempdir().unwrap();
        let script = td.path().join("fake-agy.sh");
        std::fs::write(
            &script,
            "#!/bin/sh\nprintf '{\"conversation_id\":\"c-env\",\"status\":\"SUCCESS\",\"response\":\"fleet=%s claude=%s update=%s\"}\\n' \"$FLEET_SESSION_ID\" \"$CLAUDE_CODE_SESSION_ID\" \"$AGY_CLI_DISABLE_AUTO_UPDATE\"\n",
        )
        .unwrap();
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();

        let stdout = run_agy(
            &script,
            &[],
            td.path().to_str().unwrap(),
            Duration::from_secs(10),
        )
        .unwrap();
        let out = parse_json_output(&stdout).unwrap();
        assert_eq!(out.conversation_id, "c-env");
        assert_eq!(out.response, "fleet= claude= update=true");

        let slow = td.path().join("slow-agy.sh");
        std::fs::write(&slow, "#!/bin/sh\nsleep 5\n").unwrap();
        let mut perms = std::fs::metadata(&slow).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&slow, perms).unwrap();

        let err = run_agy(
            &slow,
            &[],
            td.path().to_str().unwrap(),
            Duration::from_millis(200),
        )
        .unwrap_err();
        assert!(err.contains("timed out"), "{err}");
    }
}
