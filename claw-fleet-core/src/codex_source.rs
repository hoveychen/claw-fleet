//! Codex agent source — scans ~/.codex/ for session data.
//!
//! Primary path: read thread metadata from `~/.codex/state_5.sqlite` (fast).
//! Fallback: scan `~/.codex/sessions/YYYY/MM/DD/` for rollout JSONL files.
//!
//! For active sessions (recently updated), the rollout file is still read
//! to determine fine-grained status (streaming, thinking, executing, etc.)
//! and to compute token speed.
//!
//! Codex stores sessions under `~/.codex/sessions/YYYY/MM/DD/`:
//!   - `rollout-<timestamp>-<thread-id>.jsonl.zst` (zstd-compressed JSONL)
//!   - Each line is `{"timestamp":"...","type":"<variant>","payload":{...}}`
//!
//! Rollout line types:
//!   - `session_meta`   — first line: thread id, cwd, model_provider, source, etc.
//!   - `turn_context`   — emitted per turn: model name, policies, etc.
//!   - `response_item`  — conversation items: message, local_shell_call, reasoning, etc.
//!   - `event_msg`      — events: user_message, agent_message, turn_complete, token_count, etc.
//!   - `compacted`      — context compaction marker.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::{json, Value};

use crate::agent_source::{AgentSource, WatchStrategy};
use crate::session::{compute_context_percent, SessionInfo, SessionStatus};
use crate::ui_types::SourceUsageSummary;

/// URI prefix for Codex session identifiers.
const CODEX_URI_PREFIX: &str = "codex://";

/// How many trailing normalized messages `tail_incremental` re-sends on each
/// growth of a Codex rollout. Kept at/below the clients' dedup window (mobile
/// `appendUnique` checks the last 50 held messages) so the re-sent overlap is
/// always deduped rather than duplicated. A single poll rarely appends more
/// than a handful of messages, so this window comfortably covers a burst; a
/// pathological >N-message gap self-heals on the next full `tail` (reopen).
const CODEX_TAIL_FOLLOW_WINDOW: usize = 40;

pub struct CodexSource {}

/// A running Codex process with its PID, working directory, and optional thread ID.
#[derive(Clone)]
struct CodexProcess {
    pid: u32,
    /// Thread ID extracted from `--thread <id>` or `--resume <id>` command-line args.
    thread_id: Option<String>,
}

/// Thread metadata read from SQLite.
struct SqliteThread {
    id: String,
    rollout_path: String,
    created_at: i64,
    updated_at: i64,
    source: String,
    cwd: String,
    title: String,
    model: Option<String>,
    /// The thread's reasoning-effort dial, as codex itself recorded it
    /// (`threads.reasoning_effort`). Written at every turn boundary, so it is
    /// free ground truth for an idle session whose rollout we deliberately do
    /// not read.
    reasoning_effort: Option<String>,
    tokens_used: i64,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
    #[allow(dead_code)]
    archived: bool,
    first_user_message: String,
}

impl CodexSource {
    pub fn new() -> Self {
        Self {
        }
    }
}

// ── Helpers ──────────────────────────────────────────────────────────────────

fn get_codex_dir() -> Option<PathBuf> {
    if let Ok(codex_home) = std::env::var("CODEX_HOME") {
        return Some(PathBuf::from(codex_home));
    }
    crate::session::real_home_dir().map(|h| h.join(".codex"))
}

fn get_sessions_dir() -> Option<PathBuf> {
    get_codex_dir().map(|d| d.join("sessions"))
}

fn get_sqlite_path() -> Option<PathBuf> {
    get_codex_dir().map(|d| d.join("state_5.sqlite"))
}

/// Resolve a `codex://` URI to the actual rollout file path.
/// Format: `codex://<relative-path-under-sessions-dir>`
fn resolve_uri(uri: &str) -> Option<PathBuf> {
    let stripped = uri.strip_prefix(CODEX_URI_PREFIX)?;
    // If the stored path is absolute (from SQLite rollout_path), use it directly.
    let path = PathBuf::from(stripped);
    if path.is_absolute() {
        return Some(path);
    }
    let sessions_dir = get_sessions_dir()?;
    Some(sessions_dir.join(stripped))
}

/// Build a codex:// URI from a rollout file path.
fn build_uri(path: &Path) -> Option<String> {
    let sessions_dir = get_sessions_dir()?;
    if let Ok(rel) = path.strip_prefix(&sessions_dir) {
        Some(format!("{}{}", CODEX_URI_PREFIX, rel.to_string_lossy()))
    } else {
        // Absolute path not under sessions dir — store absolute.
        Some(format!("{}{}", CODEX_URI_PREFIX, path.to_string_lossy()))
    }
}

/// Read and decompress a .jsonl.zst file.
fn read_zst_file(path: &Path) -> Result<String, String> {
    let file = fs::File::open(path).map_err(|e| format!("Cannot open {}: {e}", path.display()))?;
    let mut decoder = zstd::Decoder::new(file).map_err(|e| format!("zstd decode error: {e}"))?;
    let mut content = String::new();
    decoder
        .read_to_string(&mut content)
        .map_err(|e| format!("zstd read error: {e}"))?;
    Ok(content)
}

/// Read a Codex session file (supports both .jsonl.zst and plain .jsonl).
pub(crate) fn read_session_content(path: &Path) -> Result<String, String> {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or_default();
    if name.ends_with(".jsonl.zst") {
        read_zst_file(path)
    } else {
        crate::bom::read_to_string_no_bom(path)
            .map_err(|e| format!("Cannot read {}: {e}", path.display()))
    }
}

/// Recursively find all rollout files under a directory.
fn find_rollout_files(dir: &Path) -> Vec<PathBuf> {
    let mut result = Vec::new();
    let Ok(entries) = fs::read_dir(dir) else {
        return result;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            // Skip "archived" directory.
            let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if name == "archived" {
                continue;
            }
            result.extend(find_rollout_files(&path));
        } else {
            let name = path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default();
            if name.ends_with(".jsonl.zst") || name.ends_with(".jsonl") {
                result.push(path);
            }
        }
    }
    result
}

/// Extract session_meta payload from parsed JSONL lines.
fn extract_session_meta(lines: &[Value]) -> Option<&Value> {
    lines
        .iter()
        .find(|v| v.get("type").and_then(|t| t.as_str()) == Some("session_meta"))
        .and_then(|v| v.get("payload"))
}

/// Read the rollout `originator` (`session_meta.payload.originator`) from a
/// rollout file, reading **only the first line** — `session_meta` is always
/// line 1, so this stays a few-hundred-byte read even for a huge transcript.
///
/// This is Codex's Fleet-ownership signal: Fleet stamps
/// [`crate::codex_launch::CODEX_FLEET_ORIGINATOR`] via
/// `CODEX_INTERNAL_ORIGINATOR_OVERRIDE`, and it lands here (the SQLite `source`
/// column does not carry it). Surfaced on [`SessionInfo::entrypoint`] so
/// [`crate::session_launch::is_fleet_owned_entrypoint`] classifies the session
/// uniformly with Claude. `None` when the file is unreadable or the line has no
/// originator (e.g. an older rollout format).
fn read_rollout_originator(rollout_path: &Path) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let file = fs::File::open(rollout_path).ok()?;
    let mut first_line = String::new();
    BufReader::new(file).read_line(&mut first_line).ok()?;
    let v: Value = serde_json::from_str(first_line.trim()).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
        return None;
    }
    v.get("payload")
        .and_then(|p| p.get("originator"))
        .and_then(|o| o.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Read a rollout's first `session_meta` payload (only line 1). Same read shape
/// as [`read_rollout_originator`], but returns the whole payload so callers can
/// pull `id` / `cwd` / `originator` together.
fn read_rollout_meta_payload(rollout_path: &Path) -> Option<Value> {
    use std::io::{BufRead, BufReader};
    let file = fs::File::open(rollout_path).ok()?;
    let mut first_line = String::new();
    BufReader::new(file).read_line(&mut first_line).ok()?;
    session_meta_payload(&first_line)
}

/// The `session_meta` payload carried by one raw rollout line, or `None` when
/// the line is not a `session_meta` (or not JSON at all).
fn session_meta_payload(line: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    if v.get("type").and_then(|t| t.as_str()) != Some("session_meta") {
        return None;
    }
    v.get("payload").cloned()
}

/// SQLite index lookup: a single thread's `(rollout_path, cwd)` by id. `None`
/// when there is no SQLite DB or no matching row.
fn lookup_thread_rollout_cwd(thread_id: &str) -> Option<(String, String)> {
    let db_path = get_sqlite_path()?;
    if !db_path.exists() {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let mut stmt = conn
        .prepare("SELECT rollout_path, cwd FROM threads WHERE id = ?1 LIMIT 1")
        .ok()?;
    stmt.query_row([thread_id], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })
    .ok()
}

/// Every thread in the SQLite index as `id → (rollout_path, cwd)`; empty when
/// there is no index. One query, for callers resolving many ids at once.
pub(crate) fn all_thread_rollout_cwds() -> std::collections::HashMap<String, (String, String)> {
    let mut out = std::collections::HashMap::new();
    let Some(db_path) = get_sqlite_path().filter(|p| p.exists()) else {
        return out;
    };
    let Ok(conn) = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    ) else {
        return out;
    };
    let Ok(mut stmt) = conn.prepare("SELECT id, rollout_path, cwd FROM threads") else {
        return out;
    };
    let rows = stmt.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            (row.get::<_, String>(1)?, row.get::<_, String>(2)?),
        ))
    });
    if let Ok(rows) = rows {
        out.extend(rows.flatten());
    }
    out
}

/// Locate a Codex thread's rollout file by thread id: the SQLite `threads`
/// table first (authoritative, O(1)), then a filename scan of the sessions dir
/// (`rollout-<timestamp>-<thread id>.jsonl[.zst]`) for threads the index has
/// not caught up with. `None` when neither knows the thread.
///
/// Codex's counterpart of `session::find_session_jsonl`, for callers that only
/// hold a session id (`session_history`, the `fleet__history` tool).
pub(crate) fn find_codex_rollout(thread_id: &str) -> Option<PathBuf> {
    if let Some((path, _cwd)) = lookup_thread_rollout_cwd(thread_id) {
        let p = PathBuf::from(path);
        if p.is_file() {
            return Some(p);
        }
    }
    find_rollout_in(&get_sessions_dir()?, thread_id)
}

/// Drop the threads codex_image drove as an internal tool invocation.
///
/// Both scan paths (SQLite and filesystem) funnel through here, because the
/// point is not "hide these from a list" — it is that a thread Fleet ran as a
/// *tool call* must not be a `SessionInfo` at all. Everything downstream keys
/// off that type: the turn-completion card, auto-resume, pending-message drain.
/// Filtering at the one place they are minted is what makes the exclusion hold
/// for all of them instead of needing a guard in each.
///
/// See [`crate::codex_image::is_internal_thread`] for how a thread is
/// recognised, and the internal-thread section of that module for the live
/// 2026-09-15 case this fixes.
fn drop_internal_threads(sessions: Vec<SessionInfo>) -> Vec<SessionInfo> {
    sessions
        .into_iter()
        .filter(|s| !crate::codex_image::is_internal_thread(&s.id))
        .collect()
}

/// Pure filename scan behind [`find_codex_rollout`]: the rollout whose name ends
/// in `-<thread_id>.jsonl` or `-<thread_id>.jsonl.zst` under `sessions_dir`.
pub(crate) fn find_rollout_in(sessions_dir: &Path, thread_id: &str) -> Option<PathBuf> {
    // Thread ids are full uuids (36 chars). The suffix match below is anchored
    // on `-`, but a uuid's own last group is also preceded by `-`, so a partial
    // id such as `04889a84f941` would match every thread ending in it. Refuse
    // anything shorter than a hyphenless uuid rather than guess.
    if thread_id.len() < 32 {
        return None;
    }
    let plain = format!("-{thread_id}.jsonl");
    let zst = format!("-{thread_id}.jsonl.zst");
    find_rollout_files(sessions_dir).into_iter().find(|p| {
        p.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.ends_with(&plain) || n.ends_with(&zst))
    })
}

/// For a Fleet-owned Codex session identified by `thread_id`, the workspace it
/// was launched in; `None` if the thread is unknown or not Fleet-owned.
///
/// Codex's analogue of `session_entrypoint` + `resolve_session_cwd` folded into
/// one: those read a `~/.claude` transcript and return `None` for every Codex
/// thread, so the enqueue gate (`pending_message`) and drain belt-and-braces
/// would reject Codex sessions outright (M5 P15). Ownership is the rollout
/// `originator == "fleet"` marker ([`crate::codex_launch::CODEX_FLEET_ORIGINATOR`]);
/// cwd comes from the SQLite row, or the rollout's own `session_meta` when SQLite
/// is unavailable.
pub fn codex_fleet_owned_cwd(thread_id: &str) -> Option<String> {
    let thread_id = thread_id.trim();
    if thread_id.is_empty() {
        return None;
    }
    // Preferred: SQLite maps thread id → rollout path + cwd directly.
    if let Some((rollout_path, cwd)) = lookup_thread_rollout_cwd(thread_id) {
        let originator = read_rollout_originator(Path::new(&rollout_path));
        if crate::session_launch::is_fleet_owned_entrypoint(originator.as_deref()) {
            let cwd = cwd.trim();
            if !cwd.is_empty() {
                return Some(cwd.to_string());
            }
        }
        return None;
    }
    // Fallback (no SQLite): find the rollout whose session_meta id matches and
    // read ownership + cwd from its first line.
    let sessions_dir = get_sessions_dir()?;
    if !sessions_dir.is_dir() {
        return None;
    }
    for path in find_rollout_files(&sessions_dir) {
        let Some(payload) = read_rollout_meta_payload(&path) else {
            continue;
        };
        if payload.get("id").and_then(|v| v.as_str()) != Some(thread_id) {
            continue;
        }
        let originator = payload.get("originator").and_then(|v| v.as_str());
        if !crate::session_launch::is_fleet_owned_entrypoint(originator) {
            return None;
        }
        return payload
            .get("cwd")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(str::to_string);
    }
    None
}

/// Extract the model name from turn_context lines.
pub(crate) fn extract_model(lines: &[Value]) -> Option<String> {
    for line in lines.iter().rev() {
        if line.get("type").and_then(|t| t.as_str()) == Some("turn_context") {
            if let Some(model) = line
                .get("payload")
                .and_then(|p| p.get("model"))
                .and_then(|m| m.as_str())
            {
                if !model.is_empty() {
                    return Some(model.to_string());
                }
            }
        }
    }
    None
}

/// Extract the reasoning-effort dial from turn_context lines.
///
/// Codex writes it twice on every turn: `payload.effort` and
/// `payload.collaboration_mode.settings.reasoning_effort`. Both were present —
/// and in agreement — on all 279 rollouts on this machine carrying a
/// turn_context, but the nested one is the older shape, so read the top-level
/// first and fall back. Scans from the tail so a mid-session `/effort` change
/// is what the header shows.
pub(crate) fn extract_effort(lines: &[Value]) -> Option<String> {
    for line in lines.iter().rev() {
        if line.get("type").and_then(|t| t.as_str()) != Some("turn_context") {
            continue;
        }
        let Some(payload) = line.get("payload") else {
            continue;
        };
        let nested = payload
            .get("collaboration_mode")
            .and_then(|c| c.get("settings"))
            .and_then(|s| s.get("reasoning_effort"));
        let found = payload
            .get("effort")
            .and_then(|e| e.as_str())
            .or_else(|| nested.and_then(|e| e.as_str()))
            .map(str::trim)
            .filter(|e| !e.is_empty());
        if let Some(effort) = found {
            return Some(effort.to_string());
        }
    }
    None
}

/// Strip a leading Fleet-injected `<system-reminder>…</system-reminder>` block
/// from a codex user message's text.
///
/// Unlike Claude — where the TASKS.md active-plans reminder rides in as a
/// separate `UserPromptSubmit`-hook additionalContext record and never touches
/// `message.content` — codex headless `exec` has no additional-context channel,
/// so `codex_launch::maybe_prepend_active_plans` prepends the reminder into the
/// prompt string itself (`format!("{reminder}\n\n{prompt}")`). That leaks the
/// whole plan dump into the transcript bubble, and — because codex's SQLite
/// `title`/`first_user_message` are just the raw first prompt — into the session
/// title and card preview too. Stripping it at the display layer keeps the
/// per-turn re-injection (which is intentional) while showing only the real
/// prompt.
///
/// Only strips when the text opens with the tag AND a matching close tag exists,
/// so a genuine prompt that merely mentions `<system-reminder>` mid-sentence, or
/// a malformed unterminated block, is returned untouched. When the message is
/// nothing but the reminder, returns `""` so callers can fold it as meta.
///
/// Shared with [`crate::dsh_messages`]: dsh has no additional-context channel
/// either, so `dsh_source::maybe_prepend_active_plans` prepends the same block
/// into the same place and needs the same peel at the display layer.
pub(crate) fn strip_leading_system_reminder(text: &str) -> &str {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let trimmed = text.trim_start();
    if !trimmed.starts_with(OPEN) {
        return text;
    }
    match trimmed.find(CLOSE) {
        Some(idx) => trimmed[idx + CLOSE.len()..].trim_start(),
        None => text,
    }
}

/// Peel Fleet's prompt prefixes in the order they actually appear on a new
/// Codex thread: recent sessions first, then the active-plans reminder.
fn strip_leading_fleet_context(text: &str) -> &str {
    let mut remaining = text;
    for (open, close) in [
        ("<fleet_recent_sessions>", "</fleet_recent_sessions>"),
        ("<system-reminder>", "</system-reminder>"),
    ] {
        let trimmed = remaining.trim_start();
        if trimmed.starts_with(open) {
            if let Some(end) = trimmed.find(close) {
                remaining = trimmed[end + close.len()..].trim_start();
            }
        }
    }
    remaining
}

/// Strip the composer's trailing attachment block from a prompt.
///
/// The desktop and mobile composers append attachments as a trailing block:
///
///   <prose>\n\nContext files:\n- /abs/one.png\n- /abs/two.pdf
///
/// codex has no semantic title, so it stores this whole first prompt — block
/// included — verbatim as its SQLite `title`, which Fleet then shows as the card
/// title. Peel the block back off so the title reads the authored prose, not a
/// wall of absolute paths. This mirrors the frontend `CONTEXT_FILES_RE`
/// (`userAttachments.ts`), which already does the same at the transcript layer.
///
/// The block's exact shape lives in [`crate::context_files`], shared with the
/// dsh source, which lifts the same paths into image content blocks.
fn strip_trailing_context_files(text: &str) -> &str {
    crate::context_files::split(text).0
}

/// Derive Fleet's display title from a raw Codex first prompt.
///
/// Codex has no semantic session title: its SQLite `title` is the complete
/// opening prompt. A Fleet handoff prompt contains the predecessor UUID and the
/// full relay note, which can be thousands of characters long. Recognise only
/// the exact template emitted by [`crate::handoff::compose_successor_prompt`]
/// and use the note's first sentence as the title. The independent `handoff`
/// metadata already renders the relay-chain n/N chip, so repeating that preamble in
/// the title adds noise rather than context.
///
/// Non-handoff prompts remain byte-for-byte unchanged after Fleet-context and
/// attachment cleanup. A partial or hand-authored lookalike
/// is deliberately left alone: both Fleet-owned delimiters must be present.
fn derive_codex_title(text: &str) -> Option<String> {
    const HANDOFF_PREFIX: &str = "你是一次接力开发的第 ";
    const NOTE_OPEN: &str = "\n\n上一棒留下的交接信息：\n\n---\n";
    const NOTE_CLOSE: &str = "\n---\n";
    const MAX_TITLE_CHARS: usize = 48;

    let without_refs = crate::session_refs::strip_block(text);
    let cleaned = crate::session_refs::strip_refs_list(strip_trailing_context_files(
        strip_leading_fleet_context(&without_refs),
    ));
    if cleaned.is_empty() {
        return None;
    }
    if !cleaned.starts_with(HANDOFF_PREFIX) {
        return Some(cleaned.to_string());
    }

    let Some(note_start) = cleaned.find(NOTE_OPEN).map(|i| i + NOTE_OPEN.len()) else {
        return Some(cleaned.to_string());
    };
    let note_tail = &cleaned[note_start..];
    let Some(note_end) = note_tail.find(NOTE_CLOSE) else {
        return Some(cleaned.to_string());
    };
    let normalized = note_tail[..note_end]
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    if normalized.is_empty() {
        return Some(cleaned.to_string());
    }

    let sentence_end = normalized.char_indices().find_map(|(idx, ch)| {
        matches!(ch, '。' | '！' | '？' | '.' | '!' | '?').then_some(idx + ch.len_utf8())
    });
    let sentence = sentence_end
        .map(|end| &normalized[..end])
        .unwrap_or(&normalized);
    let mut chars = sentence.chars();
    let prefix: String = chars.by_ref().take(MAX_TITLE_CHARS).collect();
    if chars.next().is_some() {
        let mut truncated: String = prefix.chars().take(MAX_TITLE_CHARS - 1).collect();
        truncated.push('…');
        Some(truncated)
    } else {
        Some(prefix)
    }
}

/// True when a codex message is runtime-injected boilerplate rather than an
/// authored user prompt: any `developer`-role message, or a `user`-role message
/// that is one of codex's own preamble blocks — `<recommended_plugins>`,
/// `<environment_context>`, `<user_instructions>`, `<turn_aborted>`,
/// `<subagent_notification>`, or the `# AGENTS.md instructions` blob newer CLI
/// builds emit. This is the same fold predicate `normalize_messages` applies to
/// tag such records `isMeta`; extracted here so title/preview fallbacks skip the
/// same noise. Each tag match requires the open tag at the start AND its close
/// tag, so a real prompt merely mentioning one of these is not misclassified.
fn is_injected_codex_context(role: &str, text: &str) -> bool {
    if role == "developer" {
        return true;
    }
    if role != "user" {
        return false;
    }
    let trimmed = text.trim_start();
    let wrapped_in =
        |tag: &str| trimmed.starts_with(&format!("<{tag}>")) && text.contains(&format!("</{tag}>"));
    let is_agents_md_instructions =
        trimmed.starts_with("# AGENTS.md instructions") && text.contains("<INSTRUCTIONS>");
    wrapped_in("recommended_plugins")
        || wrapped_in("environment_context")
        || wrapped_in("user_instructions")
        || wrapped_in("turn_aborted")
        || wrapped_in("subagent_notification")
        || is_agents_md_instructions
}

/// The opening *authored* user prompt from a codex rollout, with codex's
/// injected boilerplate skipped (see `is_injected_codex_context`) and Fleet's
/// leading Fleet context blocks stripped (see `strip_leading_fleet_context`).
///
/// Used as a title/preview fallback: codex only flushes its SQLite `title` /
/// `first_user_message` columns at turn boundaries, so during an in-flight first
/// turn those are empty and the card would read "(Untitled)". The rollout file, by
/// contrast, carries the prompt from the first turn's start — so reading it here
/// lets the card show the real prompt immediately instead of waiting for the
/// turn to complete. Returns `None` if no non-injected, non-empty user prompt is
/// present yet.
fn extract_first_user_prompt(lines: &[Value]) -> Option<String> {
    for line in lines {
        let Some(payload) = line.get("payload") else {
            continue;
        };
        let ptype = payload.get("type").and_then(|t| t.as_str()).unwrap_or("");
        let (role, text) = match ptype {
            // response_item mirror of the user turn (`role:"user"`, structured
            // `content[]` of `input_text`/`text` blocks).
            "message" => {
                let role = payload.get("role").and_then(|r| r.as_str()).unwrap_or("");
                let text = payload
                    .get("content")
                    .and_then(|c| c.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                            .collect::<Vec<_>>()
                            .join("")
                    })
                    .unwrap_or_default();
                (role, text)
            }
            // event_msg form (`message` is a plain string).
            "user_message" => (
                "user",
                payload
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or_default()
                    .to_string(),
            ),
            _ => continue,
        };
        if role != "user" || text.is_empty() || is_injected_codex_context(role, &text) {
            continue;
        }
        if let Some(title) = derive_codex_title(&text) {
            return Some(title);
        }
    }
    None
}

/// [`extract_first_user_prompt`] over the head of a rollout file: the first
/// `max_lines` lines, read without loading the whole rollout.
pub(crate) fn first_user_prompt_in_rollout(path: &Path, max_lines: usize) -> Option<String> {
    use std::io::{BufRead, BufReader};
    let file = std::fs::File::open(path).ok()?;
    let lines: Vec<Value> = BufReader::new(file)
        .lines()
        .take(max_lines)
        .map_while(Result::ok)
        .filter_map(|l| serde_json::from_str(&l).ok())
        .collect();
    extract_first_user_prompt(&lines)
}

/// Extract the last text content for preview from the session.
fn extract_last_text(lines: &[Value]) -> Option<String> {
    for line in lines.iter().rev() {
        let line_type = line.get("type").and_then(|t| t.as_str())?;
        let payload = line.get("payload")?;

        match line_type {
            // event_msg with agent_message type
            "event_msg" => {
                let msg_type = payload.get("type").and_then(|t| t.as_str());
                if msg_type == Some("agent_message") {
                    if let Some(text) = payload.get("message").and_then(|m| m.as_str()) {
                        let preview: String = text.chars().take(200).collect();
                        return Some(preview);
                    }
                }
            }
            // response_item with message type and assistant role
            "response_item" => {
                let item_type = payload.get("type").and_then(|t| t.as_str());
                let role = payload.get("role").and_then(|r| r.as_str());
                if item_type == Some("message") && role == Some("assistant") {
                    if let Some(content) = payload.get("content").and_then(|c| c.as_array()) {
                        for block in content.iter().rev() {
                            let block_type = block.get("type").and_then(|t| t.as_str());
                            if block_type == Some("output_text") {
                                if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                                    let preview: String = text.chars().take(200).collect();
                                    return Some(preview);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }
    None
}

/// Determine session status from the last JSONL lines and file age.
fn determine_status(last_lines: &[Value], file_age_secs: f64) -> SessionStatus {
    // Look for the last turn boundary or approval request event.
    let last_turn_event = last_lines.iter().rev().find(|v| {
        v.get("type").and_then(|t| t.as_str()) == Some("event_msg")
            && matches!(
                v.get("payload")
                    .and_then(|p| p.get("type"))
                    .and_then(|t| t.as_str()),
                Some("turn_complete")
                    | Some("task_complete")
                    | Some("task_started")
                    | Some("turn_started")
                    | Some("exec_approval_request")
                    | Some("apply_patch_approval_request")
                    | Some("mcp_approval_request")
            )
    });

    // If file is very fresh, it's likely actively streaming.
    if file_age_secs < 8.0 {
        // Check if the last event is a turn_complete — then it's waiting for input.
        if let Some(evt) = last_turn_event {
            let evt_type = evt
                .get("payload")
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str());
            if matches!(evt_type, Some("turn_complete") | Some("task_complete")) {
                return SessionStatus::WaitingInput;
            }
            // Approval requests mean the agent is waiting for user confirmation.
            if matches!(
                evt_type,
                Some("exec_approval_request")
                    | Some("apply_patch_approval_request")
                    | Some("mcp_approval_request")
            ) {
                return SessionStatus::WaitingInput;
            }
        }

        return streaming_substatus(last_lines);
    }

    // Check the most recent event.
    if let Some(evt) = last_turn_event {
        let evt_type = evt
            .get("payload")
            .and_then(|p| p.get("type"))
            .and_then(|t| t.as_str());
        match evt_type {
            // Approval requests — waiting for user regardless of file age.
            Some("exec_approval_request")
            | Some("apply_patch_approval_request")
            | Some("mcp_approval_request") => {
                if file_age_secs < 600.0 {
                    return SessionStatus::WaitingInput;
                }
            }
            Some("turn_complete") | Some("task_complete") if file_age_secs < 300.0 => {
                return SessionStatus::WaitingInput;
            }
            Some("turn_started") if file_age_secs < 120.0 => {
                return SessionStatus::Thinking;
            }
            _ => {}
        }
    }

    // Mid-turn silence. Codex writes NOTHING to its rollout for the whole
    // duration of a long tool call — real rollouts show 30–60s inter-line gaps
    // during function_call / MCP execution — so `file_age_secs` here says
    // nothing about whether work is still happening. And codex marks turn
    // boundaries with `task_started` / `task_complete`, never the
    // `turn_started` / `turn_complete` the block above keys on, so a genuinely
    // in-flight turn matched no `last_turn_event` and fell straight to the `Idle`
    // fallback below. The desktop then drops the session out of ACTIVE_STATUSES,
    // stops live-tailing the transcript, and the session looks frozen while codex
    // is still working (the "codex session stuck not updating" report). Recognise an in-flight
    // turn from the rollout content (a start with no following completion) and
    // report the working sub-status regardless of file age. A codex process that
    // actually died mid-turn is caught by `clamp_dead_session_status`, which
    // downgrades these in-flight statuses to WaitingInput when the process is
    // gone — so an abandoned turn never sticks as "working".
    if turn_in_flight(last_lines) {
        return streaming_substatus(last_lines);
    }

    if file_age_secs < 30.0 {
        SessionStatus::Active
    } else {
        SessionStatus::Idle
    }
}

/// The working sub-status for a rollout that is actively producing output:
/// a tool/command in progress → `Executing`, reasoning → `Thinking`, otherwise
/// `Streaming`. Shared by the fresh-file path and the silent-mid-turn path in
/// [`determine_status`] so both classify an in-flight turn identically.
///
/// Note the `status == "in_progress"` tool check and the
/// `exec_command_begin`/`patch_apply_begin` command check are effectively dead
/// for modern codex — verified against real rollouts, codex writes
/// `function_call` with NO status field and emits no `exec_command_*` events —
/// so codex tool work resolves to `Thinking` (when a reasoning item is nearby)
/// or `Streaming`. Both are ACTIVE_STATUSES on the desktop, which is all the
/// in-flight fix requires; the checks are retained for any codex build / other
/// source that does emit them.
fn streaming_substatus(last_lines: &[Value]) -> SessionStatus {
    // Check for shell call or patch apply in progress.
    let has_tool_in_progress = last_lines.iter().rev().take(10).any(|v| {
        let lt = v.get("type").and_then(|t| t.as_str());
        let payload = v.get("payload");
        let item_type = payload.and_then(|p| p.get("type")).and_then(|t| t.as_str());
        let status = payload
            .and_then(|p| p.get("status"))
            .and_then(|s| s.as_str());

        lt == Some("response_item")
            && matches!(
                item_type,
                Some("local_shell_call")
                    | Some("function_call")
                    | Some("web_search_call")
                    | Some("image_generation_call")
            )
            && status == Some("in_progress")
    });
    if has_tool_in_progress {
        return SessionStatus::Executing;
    }

    // Check for exec_command_begin without a matching exec_command_end.
    let has_command_running = {
        let mut running = false;
        for v in last_lines.iter().rev().take(20) {
            if v.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
                continue;
            }
            let msg_type = v
                .get("payload")
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str());
            match msg_type {
                Some("exec_command_begin") | Some("patch_apply_begin") => {
                    running = true;
                    break;
                }
                Some("exec_command_end") | Some("patch_apply_end") => {
                    break;
                }
                _ => {}
            }
        }
        running
    };
    if has_command_running {
        return SessionStatus::Executing;
    }

    // Check for reasoning.
    let has_reasoning = last_lines.iter().rev().take(10).any(|v| {
        v.get("type").and_then(|t| t.as_str()) == Some("response_item")
            && v.get("payload")
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str())
                == Some("reasoning")
    });
    if has_reasoning {
        return SessionStatus::Thinking;
    }

    SessionStatus::Streaming
}

/// Whether a codex turn is in flight: scanning the tail backward, the most
/// recent turn-boundary event is a *start* (`task_started` / `turn_started`)
/// rather than a *completion* (`task_complete` / `turn_complete`) or a stop
/// (`turn_aborted` / `error`).
///
/// Distinct from [`codex_last_turn_incomplete`] (used by the rate-limit resume
/// gate), which treats `turn_aborted` / `error` as "incomplete" too: for status
/// display an aborted/errored turn is NOT working, so those stop the scan as a
/// non-in-flight boundary. Approval requests are handled before this is
/// consulted (they mean the turn paused for the user), so they are not listed.
///
/// Callers must hand this the FULL parsed rollout, not a tail window: a single
/// turn can emit hundreds of lines, scrolling `task_started` out of any fixed
/// window and misreading an in-flight turn as not-in-flight (the "codex zombie"
/// report). The backward scan stops at the first boundary event, so the full
/// slice costs nothing extra in practice.
fn turn_in_flight(last_lines: &[Value]) -> bool {
    for v in last_lines.iter().rev() {
        if v.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
            continue;
        }
        match v
            .get("payload")
            .and_then(|p| p.get("type"))
            .and_then(|t| t.as_str())
        {
            Some("task_started") | Some("turn_started") => return true,
            Some("task_complete")
            | Some("turn_complete")
            | Some("turn_aborted")
            | Some("error") => return false,
            _ => {}
        }
    }
    false
}

/// A Codex session with no live process cannot be mid-turn: clamp any in-flight
/// *display* status down to `WaitingInput` when `proc_alive` is false.
///
/// Why: the desktop's resume/enqueue gate treats a session as "still running"
/// when `proc_alive || status ∈ {in-flight}` (see `canEnqueueSession` in
/// `types.ts`), but the pending-message *drain* gate keys purely on `!proc_alive`
/// (see `pending_message::is_drainable`). Codex frequently ends a turn without
/// writing a `turn_complete` event, so `determine_status`'s age fallback returns
/// `Active` for a turn that is already over and whose process has exited. That
/// left the composer stuck in "queue" mode — showing "Session running, queued" — even
/// though the turn was done and the backend would have happily resumed. Clamping
/// the in-flight statuses to `WaitingInput` when the process is gone realigns the
/// UI gate with the drain gate.
///
/// The clamped set is exactly the desktop's `IN_FLIGHT_STATUSES`. `RateLimited`,
/// `ServerErrored`, `Stuck`, `WaitingInput`, and `Idle` are left untouched:
/// auto-resume owns the first two, `Stuck` can only hold while a process is
/// alive, and the last two are already terminal display states.
fn clamp_dead_session_status(
    status: crate::session::SessionStatus,
    proc_alive: bool,
) -> crate::session::SessionStatus {
    use crate::session::SessionStatus as S;
    if proc_alive {
        return status;
    }
    match status {
        S::Thinking | S::Executing | S::Streaming | S::Delegating | S::Processing | S::Active => {
            S::WaitingInput
        }
        other => other,
    }
}

/// Whether this session's live rates (`token_speed`, `cost_speed_usd_per_min`)
/// must be dropped because it is demonstrably generating nothing.
///
/// [`clamp_dead_session_status`] already decided that a dead process means the
/// turn is over — but it only rewrites the *status*. Both rates are measured
/// over a 300-second window on the rollout's `token_count` events (see
/// [`compute_token_stats_at`]), so the burst emitted just before the process
/// died stays inside that window and keeps inflating the fleet-wide totals
/// after the turn ended. The desktop sums `tokenSpeed` and `costSpeedUsdPerMin`
/// across every session with no per-source filter (`store.ts`), so a handful of
/// killed Codex turns read as phantom tok/s and phantom $/min — the same ghost
/// `session::age_out_status` was written to kill for Claude's rate-limited
/// sessions.
///
/// Claude closes this twice: `claude_source::reconcile_claude_liveness` zeroes
/// the rates alongside its status downgrade, and `session::age_out_status`
/// zeroes them for aged-out states. Neither runs over a *freshly scanned* Codex
/// session (age-out is applied only to cache-retained ones, and the Claude
/// reconciler filters on `agent_source`), so the ghost survived on both Codex
/// build paths.
///
/// Two independent reasons a session contributes nothing:
///
/// 1. **Blocked by the API.** `RateLimited` / `ServerErrored` means the turn
///    ended against a wall with a burst still inside the window, and unlike an
///    idle session there is no age at which it resumes generating on its own —
///    so the rates go immediately, regardless of whether a process is still
///    around. The *status* is preserved either way: auto-resume keys on it.
///    This is verbatim the rule `session::age_out_status` applies to Claude
///    (whose comment records ~21 rate-limited agents contributing thousands of
///    ghost tok/s), and Codex needs it stated here because a freshly scanned
///    Codex session never reaches `age_out_status` — that runs only over
///    cache-retained ones. `ServerErrored` is included for symmetry even though
///    no Codex path currently produces it, so the rule holds if one ever does.
///
/// 2. **Process gone.** Asked of the status clamp itself — "would you rewrite
///    this status?" — rather than re-listing the in-flight set, so the two
///    can't drift apart. Wherever the clamp already fires, the rates now go
///    with it, and nowhere else, so this adds no new false-positive case.
fn dead_turn_silences_rates(status: &crate::session::SessionStatus, proc_alive: bool) -> bool {
    use crate::session::SessionStatus as S;
    if matches!(status, S::RateLimited | S::ServerErrored) {
        return true;
    }
    clamp_dead_session_status(status.clone(), proc_alive) != *status
}

/// Live rates and cumulative output counts for one Codex session.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
struct CodexTokenStats {
    /// Output tokens per second over the trailing 5-minute window.
    token_speed: f64,
    /// USD per minute over that same window. Codex sessions used to report a
    /// hard-coded `0.0` here, which silently excluded them from the fleet-wide
    /// cost-rate chart (`store.ts` sums `costSpeedUsdPerMin` across all
    /// sessions) — only Claude and dsh were ever in that total.
    cost_speed_usd_per_min: f64,
    total_output_tokens: u64,
    reasoning_output_tokens: u64,
}

/// Compute token/cost rates and cumulative output counts from parsed rollout
/// lines, measuring the window against `now_secs`.
///
/// `now_secs` is a parameter (rather than read from the clock inside) so the
/// window is testable without freezing the system clock — same reason
/// `session::stats::finish_at` takes one.
///
/// `model` prices the cost rate; see [`codex_event_incremental_cost`] for the
/// billing rules and the `"gpt"` fallback.
fn compute_token_stats_at(lines: &[Value], model: Option<&str>, now_secs: f64) -> CodexTokenStats {
    let mut total_output: u64 = 0;
    let mut total_reasoning: u64 = 0;
    // (timestamp, incremental output tokens, incremental USD)
    let mut timed_tokens: Vec<(f64, u64, f64)> = Vec::new();

    for line in lines {
        let line_type = line.get("type").and_then(|t| t.as_str()).unwrap_or("");

        // token_count events in event_msg
        if line_type == "event_msg" {
            let payload = line.get("payload");
            let msg_type = payload.and_then(|p| p.get("type")).and_then(|t| t.as_str());

            if msg_type == Some("token_count") {
                if let Some(info) = payload.and_then(|p| p.get("info")) {
                    let cumulative_output = info
                        .get("total_token_usage")
                        .and_then(|u| u.get("output_tokens"))
                        .and_then(|t| t.as_u64())
                        .or_else(|| info.get("output_tokens").and_then(|t| t.as_u64()))
                        .unwrap_or(0);
                    if cumulative_output > 0 {
                        total_output = cumulative_output; // token_count is cumulative
                    }
                    total_reasoning = info
                        .get("total_token_usage")
                        .and_then(|u| u.get("reasoning_output_tokens"))
                        .and_then(|t| t.as_u64())
                        .unwrap_or(total_reasoning);

                    let last_usage = info.get("last_token_usage");
                    let incremental_output = last_usage
                        .and_then(|u| u.get("output_tokens"))
                        .and_then(|t| t.as_u64())
                        .unwrap_or(0);
                    if incremental_output > 0 {
                        if let Some(ts_str) = line.get("timestamp").and_then(|t| t.as_str()) {
                            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) {
                                let cost = last_usage
                                    .and_then(|u| codex_event_incremental_cost(u, model))
                                    .unwrap_or(0.0);
                                timed_tokens.push((
                                    dt.timestamp() as f64,
                                    incremental_output,
                                    cost,
                                ));
                            }
                        }
                    }
                }
            }

            // Also check turn_complete for usage.
            if matches!(msg_type, Some("turn_complete") | Some("task_complete")) {
                if let Some(usage) = payload.and_then(|p| p.get("usage")) {
                    let output = usage
                        .get("output_tokens")
                        .and_then(|t| t.as_u64())
                        .unwrap_or(0);
                    total_output += output;

                    if let Some(ts_str) = line.get("timestamp").and_then(|t| t.as_str()) {
                        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(ts_str) {
                            let cost = codex_event_incremental_cost(usage, model).unwrap_or(0.0);
                            timed_tokens.push((dt.timestamp() as f64, output, cost));
                        }
                    }
                }
            }
        }
    }

    // Rates over the trailing 5-minute window.
    //
    // Divide by `now - first_ts`, not `last_ts - first_ts`. The inter-event gap
    // version makes a rate a step function that holds the old value until the
    // oldest sample slides out of the window — so a session that burned $2 in a
    // 20-second burst four minutes ago still reports that burst's rate, and it
    // lands in the source-agnostic fleet totals (`store.ts` sums both speeds
    // across every session). Measuring against "now" lets the rate decay
    // smoothly as the idle tail grows. This is verbatim the reasoning behind
    // `session::stats::finish_at`, which Claude sessions have used all along;
    // Codex was the odd one out until the cost rate forced the question.
    let (token_speed, cost_speed_usd_per_min) = if timed_tokens.len() >= 2 {
        let window_start = now_secs - 300.0;
        let recent: Vec<_> = timed_tokens
            .iter()
            .filter(|(ts, _, _)| *ts > window_start)
            .collect();
        if recent.len() >= 2 {
            let total_recent_tokens: u64 = recent.iter().map(|(_, t, _)| t).sum();
            let total_recent_cost: f64 = recent.iter().map(|(_, _, c)| c).sum();
            let first_ts = recent.first().map(|(ts, _, _)| *ts).unwrap_or(0.0);
            let duration = now_secs - first_ts;
            if duration > 0.0 {
                (
                    total_recent_tokens as f64 / duration,
                    total_recent_cost * 60.0 / duration,
                )
            } else {
                (0.0, 0.0)
            }
        } else {
            (0.0, 0.0)
        }
    } else {
        (0.0, 0.0)
    };

    CodexTokenStats {
        token_speed,
        cost_speed_usd_per_min,
        total_output_tokens: total_output,
        reasoning_output_tokens: total_reasoning,
    }
}

/// [`compute_token_stats_at`] against the wall clock.
fn compute_token_stats(lines: &[Value], model: Option<&str>) -> CodexTokenStats {
    compute_token_stats_at(
        lines,
        model,
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs_f64(),
    )
}

/// Compute USD cost and cumulative input tokens for a Codex session from its
/// rollout lines.
///
/// Cost is priced **per request**, summing the deltas between consecutive
/// cumulative `total_token_usage` snapshots ([`codex_token_deltas_from_lines`]):
/// OpenAI's long-context tier applies to a single request over 272K input
/// tokens, so pricing the session's cumulative total as one request would bill
/// every long session at the long rate. The deltas telescope to the final total
/// (bar the rare backwards snapshot, clamped to zero), so below the threshold
/// this is the same figure as pricing the total.
///
/// Codex's `output_tokens` already includes `reasoning_output_tokens` — verified
/// against real rollouts where `input_tokens + output_tokens == total_tokens` —
/// so reasoning is NOT added separately. `cached_input_tokens` is a subset of
/// `input_tokens`, so full-price input is `input - cached` and the cached portion
/// is billed at the model's cache-read (90%-off) rate.
///
/// Returns `(cost_usd, total_input_tokens)`, where the input is the last
/// cumulative snapshot's raw input, or `(0.0, 0)` when no `token_count` with a
/// `total_token_usage` block is present. `model` selects the price tier via
/// `model_cost::get_model_costs`; an absent model falls back to `"gpt"`, which
/// routes to the GPT Sol tier.
fn codex_cost_and_input(lines: &[Value], model: Option<&str>) -> (f64, u64) {
    let Some((input, _, _)) = latest_total_token_usage(lines) else {
        return (0.0, 0);
    };
    let model = model.unwrap_or("gpt");
    let chatgpt_billing = codex_chatgpt_billing();
    let cost = codex_token_deltas_from_lines(lines)
        .iter()
        .map(|d| {
            let turn = crate::model_cost::TurnUsage {
                input_tokens: d.input_tokens,
                output_tokens: d.output_tokens,
                cache_read_tokens: d.cached_input_tokens,
                // Codex rollouts report no cache writes at all, so there is no
                // TTL split to bill — both figures stay 0.
                cache_creation_tokens: 0,
                cache_creation_1h_tokens: 0,
                web_search_requests: 0,
            };
            crate::model_cost::codex_turn_cost_usd(model, &turn, chatgpt_billing)
        })
        .sum();
    (cost, input)
}

/// Whether Codex is billed through a ChatGPT login rather than an API key,
/// which decides whether a subscription long-context waiver applies (see
/// `model_cost::codex_turn_cost_usd`). Cached for a minute: the cost-rate path
/// prices every `token_count` event, and `auth.json` changes only on a login.
/// It is the login *now*, applied to every rollout — a rollout does not record
/// how its own requests were billed.
pub(crate) fn codex_chatgpt_billing() -> bool {
    use std::sync::Mutex;
    use std::time::{Duration, Instant};
    static CACHE: Mutex<Option<(Instant, bool)>> = Mutex::new(None);
    let mut guard = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some((at, v)) = *guard {
        if at.elapsed() < Duration::from_secs(60) {
            return v;
        }
    }
    let v = crate::codex_launch::codex_uses_chatgpt_auth();
    *guard = Some((Instant::now(), v));
    v
}

/// Price one `token_count` event's **incremental** usage — the `last_token_usage`
/// block, i.e. what that single turn cost, not the running total.
///
/// [`codex_cost_and_input`] answers "what has this session cost so far" over
/// the whole rollout. A cost *rate* needs per-event deltas it can sum over a
/// time window instead. Codex
/// already reports that delta itself (`last_token_usage`), so the rate needs no
/// differencing of cumulative counters — which matters because Codex resends
/// the whole prompt every turn, so the cumulative input counter climbs by the
/// entire context each time and a naive diff would be indistinguishable from
/// real new input.
///
/// The billing rules are deliberately identical to [`codex_cost_and_input`] so a
/// session's rate and its total can never disagree about what a token costs:
/// `cached_input_tokens` is a subset of `input_tokens` (so full-price input is
/// `input - cached`, clamped against underflow), Codex rollouts carry no cache
/// writes at all, and an absent model falls back to `"gpt"` → the GPT Sol tier.
///
/// Takes the usage block itself (not the enclosing event) so both incremental
/// shapes can share it: `token_count`'s `info.last_token_usage` and
/// `turn_complete` / `task_complete`'s `usage`.
///
/// Returns `None` when the block is all zeros — a usage report with nothing
/// billed is not a zero-cost data point, it is not a data point at all, and
/// letting it into the window would drag the measured rate toward zero.
fn codex_event_incremental_cost(usage: &Value, model: Option<&str>) -> Option<f64> {
    let input = usage
        .get("input_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    let cached = usage
        .get("cached_input_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0)
        .min(input);
    let output = usage
        .get("output_tokens")
        .and_then(|t| t.as_u64())
        .unwrap_or(0);
    if input == 0 && output == 0 {
        return None;
    }
    let turn = crate::model_cost::TurnUsage {
        input_tokens: input - cached,
        output_tokens: output,
        cache_read_tokens: cached,
        cache_creation_tokens: 0,
        cache_creation_1h_tokens: 0,
        web_search_requests: 0,
    };
    Some(crate::model_cost::codex_turn_cost_usd(
        model.unwrap_or("gpt"),
        &turn,
        codex_chatgpt_billing(),
    ))
}

/// Extract context utilization from the latest token_count event.
fn extract_context_percent(lines: &[Value], model: Option<&str>) -> Option<f64> {
    for line in lines.iter().rev() {
        if line.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
            continue;
        }
        let payload = line.get("payload")?;
        if payload.get("type").and_then(|t| t.as_str()) != Some("token_count") {
            continue;
        }
        let info = payload.get("info")?;
        // `last_token_usage` is the current context-window occupancy for the
        // most recent turn. `total_token_usage` is CUMULATIVE across every turn
        // (Codex resends the whole prompt each turn, so its input grows without
        // bound) and would pin any multi-turn session to ctx 100%. Prefer last,
        // falling back to total only when a rollout lacks the per-turn field.
        let usage = info
            .get("last_token_usage")
            .or_else(|| info.get("total_token_usage"));

        // For OpenAI/Codex models `input_tokens` already includes the cached
        // portion (`cached_input_tokens` is a subset detail, not a separate
        // bucket the way Anthropic reports cache_read), so it alone is the
        // window occupancy — adding cached would double-count.
        let total_input = usage
            .and_then(|u| u.get("input_tokens"))
            .and_then(|t| t.as_u64())
            .unwrap_or(0);

        if total_input == 0 {
            continue;
        }

        if let Some(window) = info.get("model_context_window").and_then(|w| w.as_u64()) {
            if window > 0 {
                return Some((total_input as f64 / window as f64).min(1.0));
            }
        }

        // Codex/GPT models — no 1M-Claude inference applies, pass 0.
        return compute_context_percent(total_input, model, 0);
    }

    None
}

/// Codex-native token breakdown for a single rollout, shown in the desktop
/// "Token" tab. Unlike Claude's `TaskTokenBreakdown` (which attributes input to
/// system-prompt / tools / CLAUDE.md / memory / MCP buckets — concepts a Codex
/// rollout has none of), this reports the raw `total_token_usage` split that
/// Codex actually records: full-price input, cached input, and output.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct CodexTokenBreakdown {
    /// Full-price input tokens (the cached portion is excluded here).
    pub input_tokens: u64,
    /// Cached input tokens, billed at the model's cache-read rate. A subset of
    /// the rollout's raw `input_tokens`, so `input_tokens + cached_input_tokens`
    /// equals that raw cumulative input.
    pub cached_input_tokens: u64,
    /// Output tokens. Codex's `output_tokens` already includes reasoning tokens.
    pub output_tokens: u64,
    /// `input_tokens + cached_input_tokens + output_tokens` — the three rows sum
    /// to this so the panel's total is internally consistent.
    pub total_tokens: u64,
    /// Estimated USD cost using the model's price tier (same math as the header).
    pub cost_usd: f64,
    /// Context-window utilization (0.0..=1.0) from the latest `token_count`, when
    /// a `model_context_window` is present; `None` otherwise.
    pub context_percent: Option<f64>,
    /// Model id used for pricing, when resolvable from the rollout.
    pub model: Option<String>,
}

/// Pull the latest cumulative `total_token_usage` from a parsed rollout,
/// returning `(raw_input_incl_cached, cached, output)`. Mirrors the reverse scan
/// in [`codex_cost_and_input`] so the breakdown and the cost agree on which
/// `token_count` event is canonical.
fn latest_total_token_usage(lines: &[Value]) -> Option<(u64, u64, u64)> {
    for line in lines.iter().rev() {
        if line.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
            continue;
        }
        let payload = line.get("payload")?;
        if payload.get("type").and_then(|t| t.as_str()) != Some("token_count") {
            continue;
        }
        let usage = match payload.get("info").and_then(|i| i.get("total_token_usage")) {
            Some(u) => u,
            None => continue,
        };
        let input = usage
            .get("input_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0);
        let cached = usage
            .get("cached_input_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0)
            .min(input);
        let output = usage
            .get("output_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0);
        if input == 0 && output == 0 {
            continue;
        }
        return Some((input, cached, output));
    }
    None
}

/// One turn's usage, recovered by differencing consecutive cumulative
/// `total_token_usage` snapshots. Same field semantics as
/// [`CodexTokenBreakdown`]: `input_tokens` is the full-price portion (cached
/// excluded) and `output_tokens` already includes reasoning.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CodexTokenDelta {
    /// The `token_count` event's own `timestamp` in epoch ms, when parseable.
    /// `None` for a rollout predating the field — the caller then cannot place
    /// this turn on a day.
    pub timestamp_ms: Option<i64>,
    pub input_tokens: u64,
    pub cached_input_tokens: u64,
    pub output_tokens: u64,
}

/// A rollout's per-turn usage timeline plus the model to price it with.
#[derive(Clone, Debug, Default)]
pub struct CodexTokenTimeline {
    /// Model id from the rollout's `turn_context`, when resolvable. A rollout
    /// that switched models mid-session reports the last one — same rule
    /// [`CodexTokenBreakdown`] already uses, so both surfaces price alike.
    pub model: Option<String>,
    pub deltas: Vec<CodexTokenDelta>,
}

/// Recover the per-turn usage timeline from a `codex://` rollout URI.
///
/// Codex writes one `event_msg`/`token_count` per turn carrying the **running**
/// `total_token_usage` (plus a `last_token_usage` for that turn). This
/// differences consecutive cumulative snapshots rather than summing
/// `last_token_usage`, which matters: measured across this host's 276 rollouts,
/// summing `last_token_usage` over-counted in 34 of 243 sessions (codex emits
/// duplicate `token_count` events for a turn — up to 1.5M tokens of double
/// count), while differencing telescopes to the final total by construction and
/// a duplicate event simply contributes a zero delta. 241 of 243 sessions
/// reconcile exactly; the 2 that don't have a cumulative snapshot that steps
/// *backwards* (2 events out of 7124), which `saturating_sub` clamps to zero.
pub fn codex_token_timeline(uri: &str) -> Result<CodexTokenTimeline, String> {
    let file_path = resolve_uri(uri).ok_or_else(|| format!("Invalid Codex URI: {uri}"))?;
    let content = read_session_content(&file_path)?;
    let lines: Vec<Value> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let model = extract_model(&lines);
    Ok(CodexTokenTimeline {
        model,
        deltas: codex_token_deltas_from_lines(&lines),
    })
}

/// Pure core of [`codex_token_timeline`] — differences the cumulative snapshots
/// in `lines`. Split out so the delta math is unit-testable without a file.
fn codex_token_deltas_from_lines(lines: &[Value]) -> Vec<CodexTokenDelta> {
    let mut out = Vec::new();
    // Running previous snapshot, in the rollout's own (raw, cached, output)
    // terms — the full-price split is derived per delta, not carried.
    let (mut prev_raw, mut prev_cached, mut prev_output) = (0u64, 0u64, 0u64);

    for line in lines {
        if line.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
            continue;
        }
        let Some(payload) = line.get("payload") else {
            continue;
        };
        if payload.get("type").and_then(|t| t.as_str()) != Some("token_count") {
            continue;
        }
        let Some(usage) = payload.get("info").and_then(|i| i.get("total_token_usage")) else {
            continue;
        };
        let raw = usage
            .get("input_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0);
        // cached is a subset of raw; clamp so `raw − cached` can't underflow.
        let cached = usage
            .get("cached_input_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0)
            .min(raw);
        let output = usage
            .get("output_tokens")
            .and_then(|t| t.as_u64())
            .unwrap_or(0);

        // saturating_sub: a snapshot that steps backwards (observed twice in
        // 7124 real events) yields a zero delta rather than wrapping to ~1.8e19.
        let d_raw = raw.saturating_sub(prev_raw);
        let d_cached = cached.saturating_sub(prev_cached);
        let d_output = output.saturating_sub(prev_output);
        // Advance even on an all-zero delta (a duplicate event), so the next
        // real turn is still measured against the true running total.
        prev_raw = prev_raw.max(raw);
        prev_cached = prev_cached.max(cached);
        prev_output = prev_output.max(output);

        if d_raw == 0 && d_output == 0 {
            continue;
        }
        out.push(CodexTokenDelta {
            timestamp_ms: line
                .get("timestamp")
                .and_then(|t| t.as_str())
                .and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok())
                .map(|dt| dt.timestamp_millis()),
            // Full-price portion of *this turn's* input.
            input_tokens: d_raw.saturating_sub(d_cached),
            cached_input_tokens: d_cached,
            output_tokens: d_output,
        });
    }
    out
}

/// Build the Codex-native [`CodexTokenBreakdown`] for a `codex://` rollout URI.
/// Returns `Ok` with zeroed token counts (cost 0, no context%) when the rollout
/// exists but has no `token_count` event yet — the panel then simply shows a
/// zero row rather than an error. Errors only on an unreadable/absent file.
pub fn codex_token_breakdown(uri: &str) -> Result<CodexTokenBreakdown, String> {
    let file_path = resolve_uri(uri).ok_or_else(|| format!("Invalid Codex URI: {uri}"))?;
    let content = read_session_content(&file_path)?;
    let lines: Vec<Value> = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();

    let model = extract_model(&lines);
    Ok(codex_token_breakdown_from_lines(&lines, model))
}

/// Pure assembly of a [`CodexTokenBreakdown`] from parsed rollout lines. Split
/// out from [`codex_token_breakdown`] so the token math is unit-testable without
/// touching the filesystem.
fn codex_token_breakdown_from_lines(lines: &[Value], model: Option<String>) -> CodexTokenBreakdown {
    let model_ref = model.as_deref();
    let (raw_input, cached, output) = latest_total_token_usage(lines).unwrap_or((0, 0, 0));
    // `raw_input` is cumulative and already includes `cached`; split it into the
    // full-price portion for display so the three rows sum to `total_tokens`.
    let full_price_input = raw_input.saturating_sub(cached);
    let (cost_usd, _) = codex_cost_and_input(lines, model_ref);
    let context_percent = extract_context_percent(lines, model_ref);

    CodexTokenBreakdown {
        input_tokens: full_price_input,
        cached_input_tokens: cached,
        output_tokens: output,
        total_tokens: raw_input + output,
        cost_usd,
        context_percent,
        model,
    }
}

/// Scan codex processes to find PIDs, including thread IDs from command-line args.
fn scan_codex_processes() -> Vec<CodexProcess> {
    use sysinfo::{ProcessRefreshKind, ProcessesToUpdate, System, UpdateKind};

    let mut result = Vec::new();
    let mut sys = System::new();

    // Phase 1: scan all processes for cmd only (no cwd) to avoid triggering
    // macOS TCC permission dialogs for unrelated processes whose cwd may be
    // in protected directories (~/Documents, ~/Music, network volumes, etc.).
    sys.refresh_processes_specifics(
        ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing().with_cmd(UpdateKind::Always),
    );

    // Collect matched PIDs and their cmd args before phase 2.
    let matched: Vec<_> = sys
        .processes()
        .iter()
        .filter_map(|(pid, process)| {
            let name = process.name().to_string_lossy();
            let cmd_parts: Vec<String> = process
                .cmd()
                .iter()
                .map(|s| s.to_string_lossy().to_string())
                .collect();
            let cmd_str = cmd_parts.join(" ");

            let is_codex = name == "codex"
                || name == "codex.exe"
                || name == "codex-rs"
                || (name.starts_with("node") && cmd_str.contains("codex"));

            if is_codex {
                Some((*pid, cmd_parts))
            } else {
                None
            }
        })
        .collect();

    // Phase 2: read cwd only for matched processes.
    let matched_pids: Vec<_> = matched.iter().map(|(pid, _)| *pid).collect();
    if !matched_pids.is_empty() {
        sys.refresh_processes_specifics(
            ProcessesToUpdate::Some(&matched_pids),
            true,
            ProcessRefreshKind::nothing().with_cwd(UpdateKind::Always),
        );
    }

    for (pid, cmd_parts) in &matched {
        if let Some(process) = sys.process(*pid) {
            let cwd = process
                .cwd()
                .and_then(|p| p.to_str())
                .unwrap_or("")
                .to_string();
            if cwd.is_empty() {
                continue;
            }

            let thread_id = extract_thread_id_from_args(cmd_parts);

            result.push(CodexProcess {
                pid: pid.as_u32(),
                thread_id,
            });
        }
    }
    result
}

/// Extract thread/session ID from codex command-line arguments.
/// Looks for patterns like `--thread <uuid>`, `--resume <uuid>`, `-t <uuid>`.
fn extract_thread_id_from_args(args: &[String]) -> Option<String> {
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        match arg.as_str() {
            // `--thread <id>` / `--resume <id>` / `-t <id>` flags, and the
            // `resume` subcommand positional — `codex exec resume <id> …`, the
            // exact shape Fleet's own resume launcher builds
            // (`build_codex_resume_args`). Without the positional case a live
            // Fleet resume wouldn't be thread-matched, so `proc_alive` stayed
            // false for it.
            "--thread" | "--resume" | "-t" | "resume" => {
                if let Some(id) = iter.next() {
                    if !id.starts_with('-') {
                        return Some(id.clone());
                    }
                }
            }
            _ => {
                // Handle --thread=<id> format.
                if let Some(rest) = arg.strip_prefix("--thread=") {
                    return Some(rest.to_string());
                }
                if let Some(rest) = arg.strip_prefix("--resume=") {
                    return Some(rest.to_string());
                }
            }
        }
    }
    None
}

/// Parsed Codex source info.
struct SourceInfo {
    is_subagent: bool,
    parent_thread_id: Option<String>,
    agent_nickname: Option<String>,
    agent_role: Option<String>,
}

/// Parse the Codex `source` field, which can be either a plain string like "vscode"
/// or a JSON object like `{"subagent":{"thread_spawn":{"parent_thread_id":"...","agent_nickname":"Goodall","agent_role":"explorer"}}}`.
fn parse_source(source: &str) -> SourceInfo {
    // Try parsing as JSON first (subagent case).
    if let Ok(parsed) = serde_json::from_str::<Value>(source) {
        if let Some(spawn) = parsed.get("subagent").and_then(|s| s.get("thread_spawn")) {
            return SourceInfo {
                is_subagent: true,
                parent_thread_id: spawn
                    .get("parent_thread_id")
                    .and_then(|p| p.as_str())
                    .map(|s| s.to_string()),
                agent_nickname: spawn
                    .get("agent_nickname")
                    .and_then(|n| n.as_str())
                    .map(|s| s.to_string()),
                agent_role: spawn
                    .get("agent_role")
                    .and_then(|r| r.as_str())
                    .map(|s| s.to_string()),
            };
        }
    }

    // Plain string source.
    // NOTE: plain "exec" is NOT a subagent — it is the headless mode Fleet
    // launches every top-level codex session with (`codex exec`), so ~all
    // Fleet-owned codex sessions carry source="exec". Real codex subagents
    // record a JSON source (`{"subagent":{"thread_spawn":...}}`) and are caught
    // by the JSON branch above. Classifying "exec" as a subagent set
    // is_subagent=true, which the desktop's `adhocSessions`
    // (`!isSubagent && isFleetOwnedEntrypoint`) then filtered out — the New
    // Session launcher hung forever on "Starting session..." because matchSpawnedSession
    // could never find the spawned codex session.
    let is_subagent = matches!(source.to_lowercase().as_str(), "sub_agent" | "subagent");

    SourceInfo {
        is_subagent,
        parent_thread_id: None,
        agent_nickname: None,
        agent_role: None,
    }
}

// ── SQLite-based scanning ────────────────────────────────────────────────────

/// Read thread metadata from Codex's SQLite database.
fn read_threads_from_sqlite() -> Option<Vec<SqliteThread>> {
    let db_path = get_sqlite_path()?;
    if !db_path.exists() {
        return None;
    }

    let conn = rusqlite::Connection::open_with_flags(
        &db_path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;

    // Read threads updated in the last 7 days, non-archived.
    let cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
        - crate::agent_source::SCAN_MAX_AGE.as_secs() as i64;

    let mut stmt = conn
        .prepare(
            "SELECT id, rollout_path, created_at, updated_at, source, cwd, title,
                    model, tokens_used, agent_nickname, agent_role, archived,
                    first_user_message, reasoning_effort
             FROM threads
             WHERE updated_at > ?1 AND archived = 0
             ORDER BY updated_at DESC",
        )
        .ok()?;

    let rows = stmt
        .query_map([cutoff], |row| {
            Ok(SqliteThread {
                id: row.get(0)?,
                rollout_path: row.get(1)?,
                created_at: row.get(2)?,
                updated_at: row.get(3)?,
                source: row.get(4)?,
                cwd: row.get(5)?,
                title: row.get(6)?,
                model: row.get(7)?,
                tokens_used: row.get(8)?,
                agent_nickname: row.get(9)?,
                agent_role: row.get(10)?,
                archived: row.get::<_, i64>(11)? != 0,
                first_user_message: row.get(12)?,
                reasoning_effort: row.get(13)?,
            })
        })
        .ok()?;

    Some(rows.filter_map(|r| r.ok()).collect())
}

/// Build a SessionInfo from SQLite metadata, enriching with rollout data for active sessions.
fn build_session_from_sqlite(thread: &SqliteThread) -> Option<SessionInfo> {
    let rollout_path = PathBuf::from(&thread.rollout_path);
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    let created_at_ms = (thread.created_at as u64) * 1000;
    let mut last_activity_ms = (thread.updated_at as u64) * 1000;

    // Codex writes the SQLite `updated_at` only at turn boundaries, so a session
    // mid-way through a long turn (>10 min of tool calls) looks stale in SQLite
    // while its rollout file is still being appended. Consult the rollout mtime
    // and keep whichever signal is fresher — otherwise the freshness gate below
    // (keyed off `age_secs`) trusts the stale SQLite value, never reads the file,
    // and freezes both the "N minutes ago" label and the running status at the
    // last turn boundary.
    if let Some(mtime_ms) = fs::metadata(&rollout_path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
    {
        last_activity_ms = last_activity_ms.max(mtime_ms);
    }
    let age_secs = (now_secs as f64 - last_activity_ms as f64 / 1000.0).max(0.0);

    // Set when the active-row branch below parsed the whole rollout anyway.
    let mut fresh_turn_end: Option<Option<crate::session::TurnEnd>> = None;
    // For recently active sessions, read the rollout file for precise status.
    let (
        status,
        token_speed,
        cost_speed_usd_per_min,
        total_output_tokens,
        reasoning_output_tokens,
        last_message_preview,
        model,
        thinking_level,
        effort,
        context_percent,
        rate_limit,
        codex_cost,
        total_input_tokens,
        out_of_credits,
    ) = if age_secs < 600.0 && rollout_path.exists() {
        // Update last_activity_ms from file mtime for sub-second precision.
        if let Ok(meta) = fs::metadata(&rollout_path) {
            if let Ok(mtime) = meta.modified() {
                let file_age = SystemTime::now()
                    .duration_since(mtime)
                    .unwrap_or(Duration::from_secs(3600));
                last_activity_ms = mtime
                    .duration_since(UNIX_EPOCH)
                    .ok()
                    .map(|d| d.as_millis() as u64)
                    .unwrap_or(last_activity_ms);

                if let Ok(content) = read_session_content(&rollout_path) {
                    let all_parsed: Vec<Value> = content
                        .lines()
                        .filter_map(|l| serde_json::from_str(l).ok())
                        .collect();
                    fresh_turn_end = Some(codex_last_turn_end(&rollout_path, Some(&all_parsed)));

                    let last_n_start = all_parsed.len().saturating_sub(100);
                    let last_n = &all_parsed[last_n_start..];

                    // Full parse, not `last_n`: the turn-boundary scan inside
                    // must see a `task_started` that a long turn (>100 rollout
                    // lines) has scrolled past the tail window, or an in-flight
                    // session misreads as Idle once the file goes silent >30s.
                    let st = determine_status(&all_parsed, file_age.as_secs_f64());
                    // Rate-limit from this session's own rollout (Fleet-owned +
                    // cut-off + reached window). Overrides status so auto-resume
                    // can continue it after reset.
                    let originator_in = extract_session_meta(&all_parsed)
                        .and_then(|m| m.get("originator").and_then(|o| o.as_str()))
                        .filter(|s| !s.is_empty());
                    let rl =
                        codex_rollout_rate_limit(&all_parsed, originator_in, chrono::Utc::now());
                    let st = if rl.is_some() {
                        crate::session::SessionStatus::RateLimited
                    } else {
                        st
                    };
                    let preview = extract_last_text(last_n);
                    // Resolved before the stats: the cost rate has to price each
                    // turn, so the model has to be known first.
                    let mdl = extract_model(&all_parsed).or_else(|| thread.model.clone());
                    let stats = compute_token_stats(&all_parsed, mdl.as_deref());
                    let (spd, tok, reasoning) = (
                        stats.token_speed,
                        stats.total_output_tokens,
                        stats.reasoning_output_tokens,
                    );

                    let has_reasoning = last_n.iter().any(|v| {
                        v.get("type").and_then(|t| t.as_str()) == Some("response_item")
                            && v.get("payload")
                                .and_then(|p| p.get("type"))
                                .and_then(|t| t.as_str())
                                == Some("reasoning")
                    });
                    let tl = if has_reasoning {
                        Some("thinking".to_string())
                    } else {
                        None
                    };
                    // The rollout we just parsed carries the freshest dial;
                    // codex's own thread row and Fleet's launch note cover
                    // a rollout with no turn_context yet.
                    let eff = extract_effort(&all_parsed)
                        .or_else(|| thread.reasoning_effort.clone())
                        .or_else(|| crate::launch_spec::effort_of(&thread.id));
                    let tok = if tok > 0 {
                        tok
                    } else {
                        thread.tokens_used as u64
                    };
                    let ctx = extract_context_percent(&all_parsed, mdl.as_deref());
                    let (cost, input) = codex_cost_and_input(&all_parsed, mdl.as_deref());
                    // An exhausted account is not a rate limit and gets no
                    // status of its own — it rides along as an advisory the card
                    // can show (see `SessionInfo::out_of_credits`).
                    let ooc = codex_out_of_credits(&all_parsed);
                    (
                        st,
                        spd,
                        stats.cost_speed_usd_per_min,
                        tok,
                        reasoning,
                        preview,
                        mdl,
                        tl,
                        eff,
                        ctx,
                        rl,
                        cost,
                        input,
                        ooc,
                    )
                } else {
                    (
                        determine_status_from_age(file_age.as_secs_f64()),
                        0.0,
                        0.0,
                        thread.tokens_used as u64,
                        0,
                        None,
                        thread.model.clone(),
                        None,
                        thread
                            .reasoning_effort
                            .clone()
                            .or_else(|| crate::launch_spec::effort_of(&thread.id)),
                        None,
                        None,
                        0.0,
                        0,
                        None,
                    )
                }
            } else {
                (
                    determine_status_from_age(age_secs),
                    0.0,
                    0.0,
                    thread.tokens_used as u64,
                    0,
                    None,
                    thread.model.clone(),
                    None,
                    thread
                        .reasoning_effort
                        .clone()
                        .or_else(|| crate::launch_spec::effort_of(&thread.id)),
                    None,
                    None,
                    0.0,
                    0,
                    None,
                )
            }
        } else {
            (
                determine_status_from_age(age_secs),
                0.0,
                0.0,
                thread.tokens_used as u64,
                0,
                None,
                thread.model.clone(),
                None,
                thread
                    .reasoning_effort
                    .clone()
                    .or_else(|| crate::launch_spec::effort_of(&thread.id)),
                None,
                None,
                0.0,
                0,
                None,
            )
        }
    } else {
        // Older session — use SQLite metadata only, skip rollout file.
        // codex stores the raw first prompt as `first_user_message`/`title`,
        // which for Fleet-launched sessions opens with the prepended
        // `<system-reminder>` block — strip it so the card preview shows the
        // real prompt (see `strip_leading_system_reminder`).
        let preview = derive_codex_title(&thread.first_user_message)
            .or_else(|| derive_codex_title(&thread.title))
            .map(|title| title.chars().take(200).collect());
        (
            determine_status_from_age(age_secs),
            0.0,
            0.0,
            thread.tokens_used as u64,
            0,
            preview,
            thread.model.clone(),
            None,
            thread
                .reasoning_effort
                .clone()
                .or_else(|| crate::launch_spec::effort_of(&thread.id)),
            None,
            None,
            0.0,
            0,
            None,
        )
    };

    let last_turn_end =
        fresh_turn_end.unwrap_or_else(|| codex_last_turn_end(&rollout_path, None));

    // Reuse the shared helper so codex sessions collapse `.worktrees/<task-id>`
    // to the repo name (and get the chat-workspace rename) identically to the
    // Claude path — see session::workspace_name.
    let workspace_name = crate::session::workspace_name(&thread.cwd);

    // Parse the source field (may be plain string or JSON for subagents).
    let source_info = parse_source(&thread.source);

    // PID resolution: prefer thread-id match, fall back to workspace path match.
    let (pid, pid_precise) = resolve_pid(&thread.id);
    let proc_alive = pid.is_some();
    // Drop the rates for a session that is generating nothing — blocked by the
    // API, or its process gone (see `dead_turn_silences_rates`). Evaluated on
    // the pre-clamp status, and after the rate-limit override above, so both
    // reasons are visible to it.
    let (token_speed, cost_speed_usd_per_min) = if dead_turn_silences_rates(&status, proc_alive) {
        (0.0, 0.0)
    } else {
        (token_speed, cost_speed_usd_per_min)
    };
    // A dead Codex process can't be mid-turn: clamp a stale in-flight status so
    // the composer offers resume (not enqueue) once the turn is over.
    let status = clamp_dead_session_status(status, proc_alive);

    // Prefer: source-embedded nickname > SQLite agent_nickname
    //       > raw codex title (first prompt) > rollout's first prompt
    //       > SQLite first_user_message
    let ai_title = source_info
        .agent_nickname
        .or_else(|| thread.agent_nickname.clone())
        .or_else(|| {
            // codex has no semantic title — `thread.title` is the raw first
            // prompt, which for Fleet-launched sessions opens with the prepended
            // `<system-reminder>` block. Strip it so the header/card title shows
            // the real prompt, not the plan dump (see
            // `strip_leading_system_reminder`).
            if let Some(title) = derive_codex_title(&thread.title) {
                return Some(title);
            }
            // `thread.title` is empty: codex only flushes it to SQLite at a turn
            // boundary, so during an in-flight first turn it hasn't landed yet.
            // The rollout file already carries the opening prompt from the turn's
            // start — read it so the card shows the real title immediately
            // instead of "(Untitled)".
            if let Ok(content) = read_session_content(&rollout_path) {
                let parsed: Vec<Value> = content
                    .lines()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect();
                if let Some(prompt) = extract_first_user_prompt(&parsed) {
                    return Some(prompt);
                }
            }
            // Last resort: codex's own `first_user_message` column (also the raw
            // prompt), stripped the same way.
            derive_codex_title(&thread.first_user_message)
        });

    let agent_type = source_info.agent_role.or_else(|| thread.agent_role.clone());

    // Fleet-ownership marker: the rollout `originator` (see
    // `read_rollout_originator`). Fleet-launched Codex sessions carry
    // `originator == "fleet"`, which `is_fleet_owned_entrypoint` recognises.
    let entrypoint = read_rollout_originator(&rollout_path);

    let uri = build_uri(&rollout_path)?;

    Some(SessionInfo {
        id: thread.id.clone(),
        workspace_path: thread.cwd.clone(),
        workspace_name,
        entrypoint,
        is_subagent: source_info.is_subagent,
        fleet_spawned: crate::launch_spec::was_fleet_spawned(&thread.id),
        incognito: false,
        parent_session_id: source_info.parent_thread_id,
        agent_type,
        agent_description: None,
        slug: None,
        ai_title,
        status,
        token_speed,
        agent_token_speed: token_speed,
        total_output_tokens,
        reasoning_output_tokens,
        total_input_tokens,
        total_cost_usd: codex_cost,
        agent_total_cost_usd: codex_cost,
        cost_speed_usd_per_min,
        last_message_preview,
        last_activity_ms,
        agent_last_activity_ms: last_activity_ms,
        running_subagent_count: 0,
        created_at_ms,
        jsonl_path: uri,
        model,
        thinking_level,
        effort,
        pid,
        pid_precise,
        // Definitive liveness for Codex: a live process resuming exactly this
        // thread (see `codex_proc_alive`). `apply_pid_liveness` runs only in the
        // Claude scan path, so Codex stamps its own here.
        proc_alive,
        pending_tool_batch: false,
        awaiting_model: false,
        last_turn_end,
        stuck_tool: None,
        current_tool: None,
        last_skill: None,
        context_percent,
        agent_source: "codex".to_string(),
        last_outcome: None,
        rate_limit,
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
        out_of_credits,
        task_id: None,
        parent_task_id: None,
        task_summary: None,
    })
}

/// FSEvents starvation fallback for the desktop watcher. macOS FSEvents does
/// not deliver modify events for a file that a process keeps appending to
/// through a long-held fd — events fire only on create and on close
/// (isolation-tested 2026-07-18: 8 held-fd appends with flush produced zero
/// events; the close delivered one). Codex holds its rollout fd open for the
/// whole turn, so an event-driven watcher sees nothing for the duration of a
/// long turn and the session snapshot freezes. This returns the `codex://`
/// URIs of sessions whose on-disk rollout mtime is newer than the scanned
/// snapshot's `last_activity_ms` — i.e. sessions the watcher has starved and
/// must rescan.
pub fn codex_stale_rollout_paths(sessions: &[crate::session::SessionInfo]) -> Vec<String> {
    sessions
        .iter()
        .filter(|s| s.agent_source == "codex")
        .filter_map(|s| {
            let path = resolve_uri(&s.jsonl_path)?;
            let mtime_ms = fs::metadata(&path)
                .and_then(|m| m.modified())
                .ok()?
                .duration_since(UNIX_EPOCH)
                .ok()?
                .as_millis() as u64;
            (mtime_ms > s.last_activity_ms).then(|| s.jsonl_path.clone())
        })
        .collect()
}

#[cfg(test)]
mod tests {

    #[test]
    fn last_turn_end_is_cached_per_file_state() {
        use crate::session::TurnEnd;
        use std::io::Write as _;
        let mut f = tempfile::Builder::new().suffix(".jsonl").tempfile().unwrap();
        writeln!(f, r#"{{"type":"event_msg","payload":{{"type":"task_started"}}}}"#).unwrap();
        f.flush().unwrap();
        assert_eq!(super::codex_last_turn_end(f.path(), None), Some(TurnEnd::MidTurn));
        // The row's own full parse wins over the cache and refreshes it.
        let parsed = [serde_json::json!({"type":"event_msg","payload":{"type":"task_complete"}})];
        assert_eq!(super::codex_last_turn_end(f.path(), Some(&parsed)), Some(TurnEnd::Clean));
        // Unchanged file: served from the cache, not re-read.
        assert_eq!(super::codex_last_turn_end(f.path(), None), Some(TurnEnd::Clean));
        // The file grew: re-read.
        writeln!(f, r#"{{"type":"event_msg","payload":{{"type":"turn_aborted"}}}}"#).unwrap();
        f.flush().unwrap();
        assert_eq!(super::codex_last_turn_end(f.path(), None), Some(TurnEnd::Interrupted));
        assert_eq!(super::codex_last_turn_end(std::path::Path::new("/nonexistent/r.jsonl"), None), None);
    }
    use super::{
        build_session_from_sqlite, clamp_dead_session_status, codex_account_email_from_auth_json,
        codex_cost_and_input, codex_last_turn_incomplete, codex_out_of_credits,
        codex_rate_limit_state_from_rollout, codex_rate_limit_state_from_usage,
        codex_rollout_rate_limit, codex_token_breakdown_from_lines, codex_token_deltas_from_lines,
        codex_usage_from_app_server_result, codex_usage_from_foxy, compute_token_stats,
        derive_codex_title, determine_status, exec_note_from_script, extract_context_percent,
        extract_first_user_prompt, last_rollout_rate_limits, latest_total_token_usage,
        normalize_messages, parse_codex_session, plain_text, plan_type_from_foxy_label,
        read_rollout_originator, strip_leading_system_reminder,
        strip_trailing_context_files, CodexRateLimitWindow, CodexUsageItem,
        SqliteThread, CODEX_COMPACT_PREAMBLE_END, USAGE_SOURCE_FOXY,
    };
    use crate::session::SessionStatus as S;
    use serde_json::json;

    /// FSEvents starvation fallback: a codex session whose on-disk rollout
    /// mtime is newer than the snapshot's `last_activity_ms` must be reported
    /// as stale so the watcher can force a rescan. Claude sessions, fresh
    /// codex sessions, and codex sessions whose rollout is gone must not be.
    #[test]
    fn stale_rollout_paths_flags_held_fd_appends_only() {
        use std::io::Write as _;

        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, "{{\"probe\":1}}").unwrap();
        f.flush().unwrap();
        let mtime_ms = f
            .path()
            .metadata()
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        let uri = format!("codex://{}", f.path().display());

        // Snapshot scanned before the latest append → stale, must be flagged.
        let mut starved = crate::session::SessionInfo::default();
        starved.agent_source = "codex".to_string();
        starved.jsonl_path = uri.clone();
        starved.last_activity_ms = mtime_ms - 5_000;

        // Snapshot as fresh as the file → nothing to do.
        let mut fresh = starved.clone();
        fresh.last_activity_ms = mtime_ms;

        // Claude session pointing at an equally stale file → not codex's business.
        let mut claude = starved.clone();
        claude.agent_source = "claude-code".to_string();

        // Codex session whose rollout no longer exists → skipped, not flagged.
        let mut gone = starved.clone();
        gone.jsonl_path = "codex:///nonexistent/rollout.jsonl".to_string();

        let stale = super::codex_stale_rollout_paths(&[starved, fresh, claude, gone]);
        assert_eq!(stale, vec![uri]);
    }

    #[test]
    fn derive_codex_title_summarizes_fleet_handoff_prompt() {
        let prompt = "<system-reminder>\nactive plans\n</system-reminder>\n\n\
            你是一次接力开发的第 2 棒，接替上一个 session（019f7047-24a8-7343-8afa-a8cc853f3818）继续未完成的工作。\n\n\
            上一棒留下的交接信息：\n\n---\n\
            marco-visible P1 完成交班，P2（测先行）开工。老板立案背景：后续细节不应进入标题。\n\
            第二行也是交接正文。\n---\n\n\
            本次接力属于 TASKS.md plan `marco-visible`，直接从 P2 继续执行。";

        assert_eq!(
            derive_codex_title(prompt),
            Some("marco-visible P1 完成交班，P2（测先行）开工。".to_string())
        );
    }

    #[test]
    fn derive_codex_title_does_not_shorten_regular_long_prompt() {
        let prompt = "这是一条很长但完全正常的用户需求，不是 Fleet 接力模板。".repeat(8);
        assert_eq!(derive_codex_title(&prompt), Some(prompt));
    }

    #[test]
    fn derive_codex_title_normalizes_and_caps_handoff_note() {
        let prompt = format!(
            "你是一次接力开发的第 3 棒，接替上一个 session（abc）继续未完成的工作。\n\n\
             上一棒留下的交接信息：\n\n---\n  {}\n  还有下一行\n---\n\n继续工作。",
            "很长的交接标题没有句号并且包含多余空白".repeat(5)
        );
        let title = derive_codex_title(&prompt).expect("handoff title");
        assert_eq!(title.chars().count(), 48);
        assert!(title.ends_with('…'));
        assert!(!title.contains('\n'));
        assert!(!title.contains("  "));
    }

    #[test]
    fn derive_codex_title_leaves_malformed_handoff_template_untouched() {
        let prompt = "你是一次接力开发的第 2 棒，接替上一个 session（abc）继续未完成的工作。\n\n\
            上一棒留下的交接信息：\n\n缺少 Fleet 生成的分隔线，不能猜测边界。";
        assert_eq!(
            derive_codex_title(prompt),
            Some(prompt.to_string()),
            "only the complete Fleet-owned template may be summarized"
        );
    }

    #[test]
    fn extract_first_user_prompt_skips_injected_and_strips_reminder() {
        // Mirrors a real Fleet-launched codex rollout during its first in-flight
        // turn: codex prepends `<recommended_plugins>`, the AGENTS.md blob and a
        // `developer` preamble as role=user/developer records, then Fleet's own
        // TASKS.md `<system-reminder>` rides in front of the actual prompt.
        // The title fallback must skip all the boilerplate and return only the
        // real prompt with the reminder stripped.
        let reminder_prefixed = "<system-reminder>\nThe workspace `TASKS.md` holds active plans.\n\
             ## Plan: foo\n- [ ] **P1** — bar\n</system-reminder>\n\n\
             当前fleet应用中，是不是审计和日报两个功能会使用到LLM？";
        let lines = vec![
            json!({"type":"response_item","payload":{
                "type":"message","role":"developer",
                "content":[{"type":"input_text","text":"<permissions instructions>\nsandbox\n"}]
            }}),
            json!({"type":"response_item","payload":{
                "type":"message","role":"user",
                "content":[{"type":"input_text","text":"<recommended_plugins>\n- GitHub\n</recommended_plugins>"}]
            }}),
            json!({"type":"response_item","payload":{
                "type":"message","role":"user",
                "content":[{"type":"input_text","text":"# AGENTS.md instructions\n\n<INSTRUCTIONS>\nrules\n</INSTRUCTIONS>"}]
            }}),
            json!({"type":"response_item","payload":{
                "type":"message","role":"user",
                "content":[{"type":"input_text","text": reminder_prefixed}]
            }}),
        ];

        let got = extract_first_user_prompt(&lines);
        assert_eq!(
            got.as_deref(),
            Some("当前fleet应用中，是不是审计和日报两个功能会使用到LLM？"),
            "must skip developer/recommended_plugins/AGENTS.md records and strip the leading \
             <system-reminder> block, returning only the authored prompt"
        );
    }

    #[test]
    fn extract_first_user_prompt_strips_trailing_context_files() {
        // The desktop/mobile composers append attachments to the prompt as a
        // trailing `\n\nContext files:\n- <abs path>` block (see
        // userAttachments.ts `CONTEXT_FILES_RE`). codex stores that verbatim as
        // its SQLite `title`, so without stripping it the card title reads a wall
        // of absolute attachment paths instead of just the authored prose.
        let prompt = "为什么这个codex会话会显示决策卡没有回复？\n\n\
             然后这个会话thinking后就没有然后了？\n\n\
             Context files:\n\
             - /Users/hoveychen/.fleet/user-attachments/4f2f718f/paste-1.png\n\
             - /Users/hoveychen/.fleet/user-attachments/4f2f718f/doc.pdf";
        let lines = vec![json!({"type":"response_item","payload":{
            "type":"message","role":"user",
            "content":[{"type":"input_text","text": prompt}]
        }})];

        let got = extract_first_user_prompt(&lines);
        assert_eq!(
            got.as_deref(),
            Some(
                "为什么这个codex会话会显示决策卡没有回复？\n\n\
                 然后这个会话thinking后就没有然后了？"
            ),
            "the trailing `Context files:` attachment block must be stripped from \
             the title, leaving only the authored prose"
        );
    }

    #[test]
    fn strip_trailing_context_files_leaves_prose_mentions_alone() {
        // A user who merely types the words mid-sentence, or a block followed by
        // more prose, must be left untouched — only the exact composer shape
        // (double-newline + `Context files:` + `- ` lines running to EOS) is cut.
        assert_eq!(
            strip_trailing_context_files("讨论一下 Context files: 这个功能怎么做"),
            "讨论一下 Context files: 这个功能怎么做"
        );
        assert_eq!(
            strip_trailing_context_files("hi\n\nContext files:\n- /a/one.png\nand I kept typing"),
            "hi\n\nContext files:\n- /a/one.png\nand I kept typing"
        );
        assert_eq!(
            strip_trailing_context_files("look\n\nContext files:\n- /a/one.png\n- /b/two.pdf"),
            "look"
        );
        // Tolerate a single trailing newline.
        assert_eq!(
            strip_trailing_context_files("look\n\nContext files:\n- /a/one.png\n"),
            "look"
        );
    }

    #[test]
    fn dead_codex_session_is_not_in_flight() {
        // A Codex turn that ended without a `turn_complete` event leaves
        // `determine_status` reporting `Active` via its age fallback. With the
        // process gone, that stale in-flight status must clamp to WaitingInput so
        // the desktop composer offers *resume* (matching the drain gate), not the
        // misleading "Session running, queued" enqueue mode.
        assert_eq!(clamp_dead_session_status(S::Active, false), S::WaitingInput);
        assert_eq!(
            clamp_dead_session_status(S::Streaming, false),
            S::WaitingInput
        );
        assert_eq!(
            clamp_dead_session_status(S::Thinking, false),
            S::WaitingInput
        );
        assert_eq!(
            clamp_dead_session_status(S::Executing, false),
            S::WaitingInput
        );
        assert_eq!(
            clamp_dead_session_status(S::Delegating, false),
            S::WaitingInput
        );
        assert_eq!(
            clamp_dead_session_status(S::Processing, false),
            S::WaitingInput
        );
    }

    #[test]
    fn determine_status_inflight_survives_silent_tool_call() {
        // Regression: codex writes NOTHING to its rollout for the whole duration
        // of a long tool call — real rollouts show 30–60s inter-line gaps during
        // function_call / MCP execution — and it marks turn boundaries with
        // `task_started`/`task_complete`, never the `turn_started`/`turn_complete`
        // the age-fallback keyed on. So a mid-turn rollout idle >30s fell straight
        // to `Idle`; the desktop then dropped it out of ACTIVE_STATUSES, stopped
        // live-tailing the transcript, and the session looked frozen while codex
        // was still working. An in-flight turn (a `task_started` with no following
        // `task_complete`) must read as a working status regardless of file age.

        // reasoning is the most recent activity, file silent 45s → Thinking.
        let reasoning = vec![
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"reasoning"}}),
        ];
        assert_eq!(
            determine_status(&reasoning, 45.0),
            S::Thinking,
            "a reasoning item under an open task_started must read as Thinking, not Idle"
        );

        // a function_call was just issued (codex writes it with NO status field —
        // verified against real rollouts, so the `status == in_progress` check
        // never matches) and its tool has run silently for 60s → a working
        // (non-Idle) status, never Idle.
        let tool = vec![
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"function_call"}}),
        ];
        let st = determine_status(&tool, 60.0);
        assert_ne!(
            st,
            S::Idle,
            "a silent in-flight tool call must not read as Idle"
        );
        assert!(
            matches!(st, S::Streaming | S::Executing | S::Thinking | S::Active),
            "expected a working status for a silent in-flight tool call, got {st:?}"
        );

        // a completed turn (task_complete is the terminal boundary) is NOT in
        // flight — it must stay WaitingInput, never a working status.
        let done = vec![
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"reasoning"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete"}}),
        ];
        assert_eq!(
            determine_status(&done, 45.0),
            S::WaitingInput,
            "a task_complete after task_started means the turn is over — WaitingInput"
        );
    }

    #[test]
    fn determine_status_previous_complete_does_not_mask_new_task() {
        // Regression: a resumed Codex session keeps every turn boundary in one
        // rollout. While the new turn is actively writing, the previous turn's
        // task_complete must not win merely because the file itself is fresh.
        let resumed = vec![
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"event_msg","payload":{"type":"task_complete"}}),
            json!({"type":"event_msg","payload":{"type":"task_started"}}),
            json!({"type":"response_item","payload":{"type":"reasoning"}}),
        ];

        assert_eq!(
            determine_status(&resumed, 2.0),
            S::Thinking,
            "a fresh new task_started must override the previous task_complete"
        );
    }

    #[test]
    fn parse_codex_session_reads_in_flight_when_task_started_scrolls_past_window() {
        // Regression (2026-07-16 "codex zombie"): a single long turn that has
        // emitted more than the status window's worth of rollout lines scrolls
        // its `task_started` out of the fixed 100-line tail the status scan was
        // handed. With the rollout then silent >30s (codex writes nothing during
        // a long tool call), the age fallback misread the working session as
        // Idle — the desktop dropped it out of ACTIVE_STATUSES and stopped
        // live-tailing. The turn-boundary scan must see the WHOLE rollout.
        use std::io::Write as _;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-07-16T13:00:00.000Z","type":"session_meta","payload":{{"id":"t-longturn","cwd":"/ws","originator":"fleet","source":"exec"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-07-16T13:00:01.000Z","type":"event_msg","payload":{{"type":"task_started"}}}}"#
        )
        .unwrap();
        // 150 in-turn lines push task_started well past a 100-line tail window.
        for _ in 0..150 {
            writeln!(
                f,
                r#"{{"timestamp":"2026-07-16T13:05:00.000Z","type":"response_item","payload":{{"type":"reasoning"}}}}"#
            )
            .unwrap();
        }
        f.flush().unwrap();
        // Silent for 120s: past the fresh-file branch (<8s) and the Active
        // age fallback (<30s), exactly like a long tool call mid-turn.
        f.as_file()
            .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(120))
            .unwrap();

        let info = parse_codex_session(f.path()).expect("rollout must parse");
        // No live process → clamp_dead_session_status downgrades the in-flight
        // display status to WaitingInput. The buggy tail-window path never sees
        // task_started and lands on Idle instead.
        assert_eq!(
            info.status,
            S::WaitingInput,
            "an in-flight turn whose task_started scrolled past the tail window must not read as Idle"
        );
    }

    #[test]
    fn parse_codex_session_worktree_cwd_uses_repo_name() {
        // Fleet develops plans inside `<repo>/.worktrees/<task-id>`. A codex
        // session whose cwd is such a checkout belongs to the repo, so its
        // workspace_name must be the repo (`claude-fleet`), NOT the task-id
        // leaf (`fix-codex-worktree-repo-name`) — matching the Claude path
        // that goes through `session::workspace_name`. Buggy behaviour took
        // only `PathBuf::file_name()` and displayed the branch/plan name.
        use std::io::Write as _;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-07-18T13:00:00.000Z","type":"session_meta","payload":{{"id":"t-worktree","cwd":"/Users/hoveychen/workspace/claude-fleet/.worktrees/fix-codex-worktree-repo-name","originator":"fleet","source":"exec"}}}}"#
        )
        .unwrap();
        f.flush().unwrap();

        let info = parse_codex_session(f.path()).expect("rollout must parse");
        assert_eq!(
            info.workspace_name, "claude-fleet",
            "a codex worktree checkout must be named after the repo, not the task-id leaf"
        );
    }

    /// Codex records the effort dial in two places on every `turn_context` —
    /// `payload.effort` and `payload.collaboration_mode.settings.reasoning_effort`
    /// (both present, and in agreement, on all 279 rollouts on this machine
    /// that carry a turn_context). The header must read the LAST one, so a
    /// mid-session `/effort` change is what shows.
    #[test]
    fn codex_effort_reads_the_last_turn_context() {
        use std::io::Write as _;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-09-04T07:16:55.000Z","type":"session_meta","payload":{{"id":"t-effort","cwd":"/tmp/ws","originator":"fleet","source":"exec"}}}}"#
        )
        .unwrap();
        // First turn: medium, recorded the modern way (top-level `effort`).
        writeln!(
            f,
            r#"{{"timestamp":"2026-09-04T07:16:57.000Z","type":"turn_context","payload":{{"model":"gpt-5.6-sol","effort":"medium","collaboration_mode":{{"mode":"default","settings":{{"model":"gpt-5.6-sol","reasoning_effort":"medium"}}}}}}}}"#
        )
        .unwrap();
        // Second turn dialled it up, and only the nested shape carries it —
        // the fallback path must still find it.
        writeln!(
            f,
            r#"{{"timestamp":"2026-09-04T07:20:00.000Z","type":"turn_context","payload":{{"model":"gpt-5.6-sol","collaboration_mode":{{"mode":"default","settings":{{"model":"gpt-5.6-sol","reasoning_effort":"high"}}}}}}}}"#
        )
        .unwrap();
        f.flush().unwrap();

        let info = parse_codex_session(f.path()).expect("rollout must parse");
        assert_eq!(
            info.effort.as_deref(),
            Some("high"),
            "the header's effort chip reads SessionInfo::effort, freshest turn wins"
        );
        assert_eq!(
            info.thinking_level, None,
            "no reasoning items here — the effort must not ride the thinking marker"
        );
    }

    /// A codex session idle for >10 min is deliberately built from SQLite
    /// metadata alone (its rollout is never read, which is what keeps the list
    /// scan cheap). `threads.reasoning_effort` is written at every turn
    /// boundary, so the header can still name the effort for free — and that
    /// covers the common case: opening the detail pane of a session that
    /// stopped an hour ago.
    #[test]
    fn an_idle_codex_session_names_its_effort_from_sqlite() {
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let thread = SqliteThread {
            id: "019f-idle-effort".to_string(),
            // Deliberately absent: this is the arm that reads no rollout.
            rollout_path: "/nonexistent/rollout-idle-effort.jsonl".to_string(),
            created_at: now_secs - 7200,
            updated_at: now_secs - 3600,
            source: "exec".to_string(),
            cwd: "/tmp/ws".to_string(),
            title: String::new(),
            model: Some("gpt-5.6-sol".to_string()),
            reasoning_effort: Some("high".to_string()),
            tokens_used: 0,
            agent_nickname: None,
            agent_role: None,
            archived: false,
            first_user_message: "hi".to_string(),
        };

        let info = build_session_from_sqlite(&thread).expect("should build a SessionInfo");
        assert_eq!(
            info.effort.as_deref(),
            Some("high"),
            "codex's own thread row already knows the effort — no rollout read needed"
        );
    }

    #[test]
    fn sqlite_worktree_cwd_uses_repo_name() {
        // Same worktree-stripping contract for the SQLite-backed path
        // (build_session_from_sqlite) that feeds the thread listing.
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let dir =
            std::env::temp_dir().join(format!("codex_worktree_name_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rollout = dir.join("rollout-worktree.jsonl");
        std::fs::write(
            &rollout,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"message\":\"hi\"},\"timestamp\":\"t0\"}\n",
        )
        .unwrap();

        let thread = SqliteThread {
            id: "019f-worktree".to_string(),
            rollout_path: rollout.to_string_lossy().to_string(),
            created_at: now_secs - 60,
            updated_at: now_secs - 30,
            source: "codex".to_string(),
            cwd: "/Users/hoveychen/workspace/claude-fleet/.worktrees/fix-codex-worktree-repo-name"
                .to_string(),
            title: String::new(),
            model: None,
            tokens_used: 0,
            agent_nickname: None,
            agent_role: None,
            archived: false,
            first_user_message: "hi".to_string(),
            reasoning_effort: None,
        };

        let info = build_session_from_sqlite(&thread).expect("should build a SessionInfo");
        assert_eq!(
            info.workspace_name, "claude-fleet",
            "a codex worktree checkout must be named after the repo, not the task-id leaf"
        );
    }

    #[test]
    fn live_codex_session_status_is_untouched() {
        // While a process is alive the status is authoritative — never clamp.
        assert_eq!(clamp_dead_session_status(S::Active, true), S::Active);
        assert_eq!(clamp_dead_session_status(S::Streaming, true), S::Streaming);
    }

    #[test]
    fn dead_codex_session_preserves_non_inflight_status() {
        // RateLimited/ServerErrored are owned by auto-resume; WaitingInput/Idle
        // are already terminal. None of these must be rewritten when proc is gone.
        assert_eq!(
            clamp_dead_session_status(S::RateLimited, false),
            S::RateLimited
        );
        assert_eq!(
            clamp_dead_session_status(S::ServerErrored, false),
            S::ServerErrored
        );
        assert_eq!(
            clamp_dead_session_status(S::WaitingInput, false),
            S::WaitingInput
        );
        assert_eq!(clamp_dead_session_status(S::Idle, false), S::Idle);
    }

    #[test]
    fn incremental_event_cost_prices_last_token_usage_not_the_running_total() {
        use super::codex_event_incremental_cost;
        // gpt-5.6-sol: $4/Mtok input, $20/Mtok output, $0.40/Mtok cache read.
        // 60k full-price input ($0.24) + 40k cached ($0.016) + 10k output ($0.20).
        // The caller hands over the incremental block itself; the cumulative
        // `total_token_usage` never reaches this function, because pricing it
        // would re-bill the whole session on every event.
        let last_token_usage = json!({
            "input_tokens": 100_000,
            "cached_input_tokens": 40_000,
            "output_tokens": 10_000
        });
        let cost = codex_event_incremental_cost(&last_token_usage, Some("gpt-5.6-sol"))
            .expect("a priced turn must yield a cost");
        assert!(
            (cost - 0.456).abs() < 1e-9,
            "expected $0.456 for the incremental turn, got {cost}"
        );
    }

    #[test]
    fn incremental_event_cost_skips_events_with_nothing_billed() {
        use super::codex_event_incremental_cost;
        // All zeros: a turn-boundary event with nothing billed. This is not a
        // $0 data point — it is not a data point, and admitting it would drag
        // the measured rate toward zero.
        let zeroed = json!({ "input_tokens": 0, "output_tokens": 0 });
        assert!(codex_event_incremental_cost(&zeroed, Some("gpt-5.6-sol")).is_none());

        // A block missing the fields entirely reads the same way.
        let empty = json!({});
        assert!(codex_event_incremental_cost(&empty, Some("gpt-5.6-sol")).is_none());
    }

    #[test]
    fn incremental_event_cost_clamps_cached_over_input() {
        use super::codex_event_incremental_cost;
        // Defensive: a rollout reporting cached > input must not underflow the
        // `input - cached` subtraction (it is u64). Everything bills as cached.
        let last_token_usage = json!({
            "input_tokens": 100_000,
            "cached_input_tokens": 500_000u64,
            "output_tokens": 0
        });
        let cost = codex_event_incremental_cost(&last_token_usage, Some("gpt-5.6-sol"))
            .expect("clamped usage still prices");
        assert!(
            (cost - 0.04).abs() < 1e-9,
            "100K tokens all billed at the cache-read rate = $0.04, got {cost}"
        );
    }

    /// Two turns 20s apart, each billing 10k output tokens on gpt-5.6-sol
    /// ($20/Mtok → $0.20 a turn, $0.40 total). The window runs from the first
    /// sample to *now*, so both rates must fall as the session idles instead of
    /// holding the burst value until the sample ages out.
    fn two_turn_burst() -> Vec<serde_json::Value> {
        // `total_token_usage` is cumulative, `last_token_usage` is this turn's
        // delta — the rates must be built from the latter.
        let usage = |cumulative: u64, delta: u64| {
            json!({
                "total_token_usage": { "output_tokens": cumulative },
                "last_token_usage": { "input_tokens": 0, "output_tokens": delta }
            })
        };
        vec![
            json!({
                "timestamp": "2026-03-27T08:00:00.000Z",
                "type": "event_msg",
                "payload": { "type": "token_count", "info": usage(10_000, 10_000) }
            }),
            json!({
                "timestamp": "2026-03-27T08:00:20.000Z",
                "type": "event_msg",
                "payload": { "type": "token_count", "info": usage(20_000, 10_000) }
            }),
        ]
    }

    /// Epoch seconds for the first sample in [`two_turn_burst`].
    fn burst_start_secs() -> f64 {
        chrono::DateTime::parse_from_rfc3339("2026-03-27T08:00:00.000Z")
            .unwrap()
            .timestamp() as f64
    }

    #[test]
    fn cost_speed_is_measured_over_the_window() {
        use super::compute_token_stats_at;
        // Measured right at the second sample: $0.40 over 20s = $1.20/min, and
        // 20k output tokens over 20s = 1000 tok/s.
        let stats = compute_token_stats_at(
            &two_turn_burst(),
            Some("gpt-5.6-sol"),
            burst_start_secs() + 20.0,
        );
        assert!(
            (stats.cost_speed_usd_per_min - 1.20).abs() < 1e-6,
            "expected $1.20/min, got {}",
            stats.cost_speed_usd_per_min
        );
        assert!(
            (stats.token_speed - 1000.0).abs() < 1e-6,
            "expected 1000 tok/s, got {}",
            stats.token_speed
        );
    }

    #[test]
    fn both_rates_decay_against_now_not_the_last_sample() {
        use super::compute_token_stats_at;
        // Four minutes after the burst ended, nothing has been generated since.
        // Dividing by `last_ts - first_ts` (the old Codex denominator) would
        // still report the full burst rate here — a step function that only
        // collapses when the oldest sample leaves the 300s window. Against
        // `now - first_ts` the same numerator spreads over 260s instead of 20s,
        // so both rates read exactly 1/13th of their peak.
        let stats = compute_token_stats_at(
            &two_turn_burst(),
            Some("gpt-5.6-sol"),
            burst_start_secs() + 260.0,
        );
        assert!(
            (stats.cost_speed_usd_per_min - 1.20 / 13.0).abs() < 1e-6,
            "cost rate must decay with the idle tail, got {}",
            stats.cost_speed_usd_per_min
        );
        assert!(
            (stats.token_speed - 1000.0 / 13.0).abs() < 1e-6,
            "token rate must decay with the idle tail, got {}",
            stats.token_speed
        );
    }

    #[test]
    fn rates_are_zero_once_the_window_has_emptied() {
        use super::compute_token_stats_at;
        // Past 300s both samples are out of the window — nothing to measure.
        let stats = compute_token_stats_at(
            &two_turn_burst(),
            Some("gpt-5.6-sol"),
            burst_start_secs() + 400.0,
        );
        assert_eq!(stats.cost_speed_usd_per_min, 0.0);
        assert_eq!(stats.token_speed, 0.0);
    }

    #[test]
    fn dead_codex_turn_drops_its_frozen_speed() {
        use super::dead_turn_silences_rates;
        // A killed mid-turn session still carries the tok/s its last burst left
        // in the 300s window. The status clamp fires, so the speed must go too —
        // otherwise it keeps inflating the source-agnostic fleet total for up to
        // five minutes after the process is gone.
        for st in [
            S::Thinking,
            S::Executing,
            S::Streaming,
            S::Delegating,
            S::Processing,
            S::Active,
        ] {
            assert!(
                dead_turn_silences_rates(&st, false),
                "{st:?} with a dead process must contribute no rates"
            );
        }
    }

    #[test]
    fn live_codex_turn_keeps_its_speed() {
        use super::dead_turn_silences_rates;
        // The zeroing must never touch a running turn — that would blank the
        // speed chart for exactly the sessions it exists to show.
        assert!(!dead_turn_silences_rates(&S::Streaming, true));
        assert!(!dead_turn_silences_rates(&S::Active, true));
    }

    #[test]
    fn blocked_codex_session_drops_its_rates_even_while_the_process_lives() {
        use super::dead_turn_silences_rates;
        // A rate-limited turn ended against the API with a burst still inside
        // the 300s window, and no amount of waiting makes it resume on its own.
        // Unlike the dead-process case this does not depend on liveness at all,
        // so both spellings must silence the rates. The RateLimited *status*
        // survives regardless — auto-resume keys on it.
        for alive in [true, false] {
            assert!(
                dead_turn_silences_rates(&S::RateLimited, alive),
                "RateLimited must contribute no rates (proc_alive={alive})"
            );
            assert!(
                dead_turn_silences_rates(&S::ServerErrored, alive),
                "ServerErrored must contribute no rates (proc_alive={alive})"
            );
        }
    }

    #[test]
    fn settled_codex_session_keeps_its_rates() {
        use super::dead_turn_silences_rates;
        // Idle / WaitingInput are ordinary terminal display states, not blocked
        // ones: whatever the window still holds is real and `age_out_status`
        // will retire it on the normal schedule. Zeroing here would blank a
        // session that just finished a turn a second ago.
        assert!(!dead_turn_silences_rates(&S::Idle, false));
        assert!(!dead_turn_silences_rates(&S::WaitingInput, false));
    }

    #[test]
    fn sqlite_stale_updated_at_uses_fresh_rollout_mtime() {
        // Codex writes the SQLite `threads.updated_at` only at turn boundaries.
        // Mid-way through a long turn (>10 min of tool calls) that column goes
        // stale while the rollout file is still being appended. The card's
        // "N minutes ago" and running-status both come from
        // `build_session_from_sqlite`, which must therefore reflect the fresh
        // rollout mtime — NOT the stale SQLite value.
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // A freshly written rollout file → its mtime is "now".
        let dir =
            std::env::temp_dir().join(format!("codex_stale_mtime_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let rollout = dir.join("rollout-test.jsonl");
        std::fs::write(
            &rollout,
            "{\"type\":\"event_msg\",\"payload\":{\"type\":\"agent_message\",\"message\":\"live output\"},\"timestamp\":\"t0\"}\n",
        )
        .unwrap();

        let thread = SqliteThread {
            id: "019f6a0d-test".to_string(),
            rollout_path: rollout.to_string_lossy().to_string(),
            created_at: now_secs - 1800, // session started 30 min ago
            updated_at: now_secs - 1200, // SQLite last touched 20 min ago (stale)
            source: "codex".to_string(),
            cwd: "/tmp/ws".to_string(),
            title: String::new(),
            model: None,
            tokens_used: 0,
            agent_nickname: None,
            agent_role: None,
            archived: false,
            first_user_message: "hi".to_string(),
            reasoning_effort: None,
        };

        let info = build_session_from_sqlite(&thread).expect("should build a SessionInfo");

        // last_activity must track the fresh file mtime (~now), not the stale
        // SQLite updated_at (~20 min ago). Old behaviour: gated behind
        // `age_secs < 600` computed from the stale value, so the file is never
        // consulted and last_activity_ms stays ~1_200_000 ms behind now.
        let age_ms = (now_secs * 1000 - info.last_activity_ms as i64).abs() as u64;
        assert!(
            age_ms < 120_000,
            "last_activity_ms should track fresh rollout mtime (age {age_ms} ms), \
             not stale SQLite updated_at (~1_200_000 ms)"
        );

        // The rollout was parsed (proves the freshness gate opened), so the
        // last-message preview is populated from the live content.
        assert_eq!(
            info.last_message_preview.as_deref(),
            Some("live output"),
            "fresh long-turn session must have its rollout parsed for preview/status"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn normalize_messages_dedups_agent_message_against_response_item() {
        // A single Codex turn persists the SAME assistant text twice:
        //   - event_msg/agent_message  (UI event-timeline mirror)
        //   - response_item/message    (canonical model-history item — what
        //     Codex's own resume path replays)
        // The transcript must render the reply exactly once.
        let lines = vec![
            json!({"type":"event_msg","payload":{"type":"user_message","message":"hi"},"timestamp":"t0"}),
            json!({"type":"response_item","payload":{"type":"reasoning","summary":[{"text":"thinking..."}]},"timestamp":"t1"}),
            json!({"type":"event_msg","payload":{"type":"agent_message","message":"hello world"},"timestamp":"t2"}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"hello world"}]},"timestamp":"t3"}),
        ];

        let out = normalize_messages(lines);

        let assistant_texts: Vec<String> = out
            .iter()
            .filter(|m| m.get("type").and_then(|t| t.as_str()) == Some("assistant"))
            .filter_map(|m| {
                let content = m.get("message")?.get("content")?.as_array()?;
                content.iter().find_map(|b| {
                    if b.get("type").and_then(|t| t.as_str()) == Some("text") {
                        b.get("text")
                            .and_then(|t| t.as_str())
                            .map(|s| s.to_string())
                    } else {
                        None
                    }
                })
            })
            .collect();

        assert_eq!(
            assistant_texts,
            vec!["hello world".to_string()],
            "assistant reply should render exactly once, got: {assistant_texts:?}"
        );
    }

    #[test]
    fn normalize_messages_keeps_agent_message_without_response_item() {
        // Interrupted / not-yet-persisted turn: only the agent_message event
        // exists, no matching response_item. The reply must NOT be dropped.
        let lines = vec![
            json!({"type":"event_msg","payload":{"type":"agent_message","message":"partial reply"},"timestamp":"t0"}),
        ];

        let out = normalize_messages(lines);

        let assistant_texts: Vec<String> = out
            .iter()
            .filter(|m| m.get("type").and_then(|t| t.as_str()) == Some("assistant"))
            .filter_map(|m| {
                let content = m.get("message")?.get("content")?.as_array()?;
                content.iter().find_map(|b| {
                    b.get("text")
                        .and_then(|t| t.as_str())
                        .map(|s| s.to_string())
                })
            })
            .collect();

        assert_eq!(assistant_texts, vec!["partial reply".to_string()]);
    }

    /// The incremental tail path re-normalizes a growing window each poll, and
    /// during a live turn a reply first appears as an `agent_message` event and
    /// is later replaced by its `response_item` copy. Both must normalize to the
    /// SAME `uuid` (content-derived, timestamp-excluded) so the client dedups the
    /// transition instead of rendering the reply twice. This is the core of the
    /// codex mobile/desktop live-tail fix.
    #[test]
    fn normalize_messages_uuid_is_stable_across_event_to_response_item_swap() {
        let uuid_of = |lines: Vec<serde_json::Value>| -> String {
            let out = normalize_messages(lines);
            let m = out
                .iter()
                .find(|m| m.get("type").and_then(|t| t.as_str()) == Some("assistant"))
                .expect("an assistant message");
            m.get("uuid")
                .and_then(|u| u.as_str())
                .expect("normalized messages carry a uuid")
                .to_string()
        };

        // Poll 1: only the live event copy has landed (different timestamp).
        let live = uuid_of(vec![json!({
            "type":"event_msg",
            "payload":{"type":"agent_message","message":"the reply"},
            "timestamp":"t-live"
        })]);
        // Poll 2: the canonical response_item copy landed; normalize suppresses
        // the event and emits the response_item — different timestamp, same text.
        let persisted = uuid_of(vec![
            json!({"type":"event_msg","payload":{"type":"agent_message","message":"the reply"},"timestamp":"t-live"}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"the reply"}]},"timestamp":"t-persisted"}),
        ]);

        assert_eq!(
            live, persisted,
            "same reply must keep one stable uuid across the live→persisted swap"
        );
    }

    /// A turn that genuinely repeats the identical text must NOT collapse to one
    /// message: the per-hash occurrence counter keeps their uuids distinct.
    #[test]
    fn normalize_messages_uuid_disambiguates_repeated_identical_text() {
        let out = normalize_messages(vec![
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]},"timestamp":"t1"}),
            json!({"type":"response_item","payload":{"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]},"timestamp":"t2"}),
        ]);
        let uuids: Vec<&str> = out
            .iter()
            .filter(|m| m.get("type").and_then(|t| t.as_str()) == Some("assistant"))
            .filter_map(|m| m.get("uuid").and_then(|u| u.as_str()))
            .collect();
        assert_eq!(uuids.len(), 2, "two replies expected");
        assert_ne!(
            uuids[0], uuids[1],
            "repeated identical text must get distinct uuids"
        );
    }

    #[test]
    fn normalize_messages_joins_all_reasoning_summary_segments() {
        let lines = vec![json!({
            "type": "response_item",
            "payload": {"type": "reasoning", "summary": [
                {"type": "summary_text", "text": "First step"},
                {"type": "summary_text", "text": "  "},
                {"type": "summary_text", "text": "Second step"}
            ]},
            "timestamp": "t1"
        })];
        let out = normalize_messages(lines);
        assert_eq!(out[0]["message"]["content"][0]["type"], json!("thinking"));
        assert_eq!(
            out[0]["message"]["content"][0]["thinking"],
            json!("First step\nSecond step")
        );
    }

    #[test]
    fn normalize_messages_marks_empty_reasoning_summary_unavailable() {
        let lines = vec![json!({
            "type": "response_item",
            "payload": {"type": "reasoning", "summary": []},
            "timestamp": "t1"
        })];
        let out = normalize_messages(lines);
        assert_eq!(
            out[0]["message"]["content"][0],
            json!({
                "type": "redacted_thinking", "reason": "summary_unavailable"
            })
        );
    }

    #[test]
    fn normalize_messages_dedups_user_message_against_response_item() {
        // Current Codex rollouts persist a real prompt in both forms. The
        // response_item is canonical and the event_msg is only its timeline
        // mirror, so Fleet must render one user bubble rather than two.
        let lines = vec![
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "same prompt"}]
                },
                "timestamp": "t0"
            }),
            json!({
                "type": "event_msg",
                "payload": {"type": "user_message", "message": "same prompt"},
                "timestamp": "t1"
            }),
        ];

        let out = normalize_messages(lines);
        let user_texts: Vec<&str> = out
            .iter()
            .filter(|m| m.get("type").and_then(|t| t.as_str()) == Some("user"))
            .filter_map(|m| {
                m.get("message")?
                    .get("content")?
                    .as_array()?
                    .first()?
                    .get("text")?
                    .as_str()
            })
            .collect();

        assert_eq!(user_texts, vec!["same prompt"]);
    }

    #[test]
    fn normalize_messages_keeps_unmatched_repeated_user_event() {
        // A count (not a global text set) ensures an event-only partial turn is
        // retained even when it repeats a prompt from a completed older turn.
        let lines = vec![
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "again"}]
                }
            }),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"again"}}),
            json!({"type":"event_msg","payload":{"type":"user_message","message":"again"}}),
        ];

        let out = normalize_messages(lines);
        assert_eq!(
            out.iter()
                .filter(|m| m.get("type").and_then(|t| t.as_str()) == Some("user"))
                .count(),
            2
        );
    }

    #[test]
    fn normalize_messages_strips_leading_fleet_system_reminder() {
        // Fleet prepends the TASKS.md active-plans `<system-reminder>` block into
        // the codex prompt itself (codex has no Claude-style UserPromptSubmit hook
        // channel — see `codex_launch::maybe_prepend_active_plans`). The transcript
        // bubble must show only the real prompt, not the injected plan dump.
        let reminder =
            "<system-reminder>\nThe workspace `TASKS.md` holds 2 active plans.\n</system-reminder>";
        let prompt = "帮我看看这个 bug";
        let full = format!("{reminder}\n\n{prompt}");
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": full }]
            },
            "timestamp": "t0"
        })];

        let out = normalize_messages(lines);
        let users: Vec<_> = out
            .iter()
            .filter(|m| m.get("type").and_then(|t| t.as_str()) == Some("user"))
            .collect();
        assert_eq!(users.len(), 1);
        let text = users[0]["message"]["content"][0]["text"].as_str().unwrap();
        assert_eq!(
            text, prompt,
            "leading Fleet <system-reminder> block must be stripped from the bubble"
        );
        assert!(
            users[0].get("isMeta").is_none(),
            "a real prompt after the reminder must remain a normal user bubble, not folded"
        );
    }

    #[test]
    fn recent_sessions_then_reminder_leave_only_the_authored_prompt() {
        let prompt = "帮我研究电竞预测市场";
        let full = format!(
            "<fleet_recent_sessions>\nprevious sessions\n</fleet_recent_sessions>\n\n\
             <system-reminder>\nactive plans\n</system-reminder>\n\n{prompt}"
        );
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": full }]
            }
        })];
        let out = normalize_messages(lines.clone());
        assert_eq!(out[0]["message"]["content"][0]["text"], prompt);
        assert!(out[0].get("isMeta").is_none());
        assert_eq!(extract_first_user_prompt(&lines), Some(prompt.to_string()));
        assert_eq!(derive_codex_title(&full), Some(prompt.to_string()));
    }

    #[test]
    fn recent_sessions_only_folds_as_meta() {
        let text = "<fleet_recent_sessions>\nprevious sessions\n</fleet_recent_sessions>";
        let out = normalize_messages(vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }]
            }
        })]);
        assert_eq!(out[0]["isMeta"], json!(true));
        assert_eq!(derive_codex_title(text), None);
    }

    #[test]
    fn normalize_messages_keeps_user_msg_merely_mentioning_reminder() {
        // A genuine prompt that only *mentions* the tag mid-text (not opening with
        // it) must be left completely untouched.
        let text = "why does codex show the <system-reminder> block in my session?";
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{ "type": "input_text", "text": text }]
            }
        })];
        let out = normalize_messages(lines);
        assert_eq!(
            out[0]["message"]["content"][0]["text"].as_str().unwrap(),
            text
        );
    }

    #[test]
    fn strip_leading_system_reminder_cases() {
        // Opens with the block → stripped down to the trailing real prompt.
        assert_eq!(
            strip_leading_system_reminder("<system-reminder>\nplans\n</system-reminder>\n\nhi"),
            "hi"
        );
        // Only the block, no real prompt → empty (caller folds it as meta).
        assert_eq!(
            strip_leading_system_reminder("<system-reminder>\nplans\n</system-reminder>"),
            ""
        );
        // Does not open with the tag → untouched.
        assert_eq!(
            strip_leading_system_reminder("hello <system-reminder> x </system-reminder>"),
            "hello <system-reminder> x </system-reminder>"
        );
        // Opens with tag but never closes → untouched (malformed, don't guess).
        assert_eq!(
            strip_leading_system_reminder("<system-reminder>\nunterminated"),
            "<system-reminder>\nunterminated"
        );
    }

    #[test]
    fn developer_role_message_is_tagged_is_meta() {
        // Codex injects its sandbox/permissions preamble, the `/root`
        // multi-agent collaboration prompt, and `<multi_agent_mode>` guidance
        // as `role:"developer"` response_items. These are codex-native
        // boilerplate, not user turns, so normalize_messages must flag them
        // `isMeta` (mirroring Claude's harness-injected records) — the frontend
        // folds `isMeta` messages into a collapsed card instead of a bubble.
        let lines = vec![
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "developer",
                    "content": [{
                        "type": "input_text",
                        "text": "You are `/root`, the primary agent in a team of agents."
                    }]
                }
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "real user prompt" }]
                }
            }),
        ];
        let out = normalize_messages(lines);
        assert_eq!(out.len(), 2, "both messages emitted");

        // Developer message: type user (right-aligned lane) but flagged isMeta.
        assert_eq!(out[0]["type"], json!("user"));
        assert_eq!(out[0]["message"]["role"], json!("developer"));
        assert_eq!(
            out[0]["isMeta"],
            json!(true),
            "developer-role message must be tagged isMeta so the frontend folds it"
        );

        // A genuine user turn stays un-flagged.
        assert_eq!(out[1]["type"], json!("user"));
        assert!(
            out[1].get("isMeta").is_none(),
            "real user messages must NOT be tagged isMeta"
        );
    }

    fn assistant_item(text: &str) -> serde_json::Value {
        json!({"type": "response_item", "payload": {
            "type": "message", "role": "assistant",
            "content": [{"type": "output_text", "text": text}]
        }})
    }

    /// A local compact: the summary reply is retagged as the compaction marker
    /// and keeps the uuid it had before the `compacted` line landed.
    #[test]
    fn local_compact_retags_summary_reply_keeping_its_uuid() {
        let summary = "## 交接摘要\n\n当前任务：审计重建算法。";
        let before = normalize_messages(vec![assistant_item("earlier"), assistant_item(summary)]);
        let lines = vec![
            assistant_item("earlier"),
            assistant_item(summary),
            json!({"type": "compacted", "payload": {
                "message": format!("Another language model started to solve this problem ... {CODEX_COMPACT_PREAMBLE_END}\n{summary}"),
                "replacement_history": []
            }}),
        ];
        let out = normalize_messages(lines);
        assert_eq!(out.len(), 2, "no extra row for the compaction");
        assert_eq!(out[0]["type"], json!("assistant"));
        assert_eq!(out[1]["type"], json!("user"));
        assert_eq!(out[1]["isCompactSummary"], json!(true));
        assert_eq!(out[1]["message"]["role"], json!("user"));
        assert_eq!(plain_text(&out[1]), summary);
        assert_eq!(out[1]["uuid"], before[1]["uuid"], "uuid must survive the retag");
    }

    /// A remote compact has no summary reply and an empty `message`: emit a bare
    /// marker and leave the preceding ordinary reply alone.
    #[test]
    fn remote_compact_emits_a_bare_marker() {
        let lines = vec![
            assistant_item("A is the letter before B."),
            json!({"type": "compacted", "payload": {"message": "", "replacement_history": []}}),
        ];
        let out = normalize_messages(lines);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["type"], json!("assistant"));
        assert!(out[0].get("isCompactSummary").is_none());
        assert_eq!(out[1]["type"], json!("user"));
        assert_eq!(out[1]["isCompactSummary"], json!(true));
        assert_eq!(plain_text(&out[1]), "");
    }

    #[test]
    fn task_complete_error_becomes_a_visible_message() {
        // A codex turn that dies before the model produces anything (expired
        // credentials, a 401, a stream error) leaves a rollout whose last line
        // is `task_complete` carrying an `error` object and a null
        // `last_agent_message`. That branch used to fall into the catch-all
        // `_ => {}` and get dropped, so the transcript ended on the user's
        // prompt with nothing after it — which the frontend reads as "a turn
        // about to run" and pins an eternal "Processing..." spinner over, with the
        // actual reason nowhere on screen (real case: two 2026-08-19 codex
        // sessions that died in ~1.3s on "refresh token was already used").
        let lines = vec![
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": "why is the graph mocked?" }]
                }
            }),
            json!({
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "last_agent_message": null,
                    "error": {
                        "message": "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.",
                        "codex_error_info": "unauthorized"
                    }
                }
            }),
        ];
        let out = normalize_messages(lines);
        assert_eq!(
            out.len(),
            2,
            "the error must be emitted alongside the prompt"
        );

        let err = &out[1];
        assert_eq!(err["type"], json!("assistant"), "renders in the agent lane");
        assert_eq!(
            err["isTurnError"],
            json!(true),
            "flagged so the frontend can style it as a failure, not a reply"
        );
        assert_eq!(
            err["message"]["stop_reason"],
            json!("end_turn"),
            "a closed turn — this is what stops the trailing spinner"
        );
        let text = err["message"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default();
        assert!(
            text.contains("refresh token was already used"),
            "the operator needs the actual reason, got: {text}"
        );
    }

    #[test]
    fn task_complete_without_error_emits_nothing() {
        // The overwhelmingly common case: a turn that ended normally. Its
        // `task_complete` must stay invisible — the assistant's reply is
        // already in the transcript as a response_item.
        let lines = vec![
            json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{ "type": "output_text", "text": "done" }]
                }
            }),
            json!({
                "type": "event_msg",
                "payload": { "type": "task_complete", "last_agent_message": "done" }
            }),
        ];
        let out = normalize_messages(lines);
        assert_eq!(out.len(), 1, "a clean task_complete adds no row");
        assert_eq!(out[0]["type"], json!("assistant"));
    }

    #[test]
    fn standalone_error_event_becomes_a_visible_message() {
        // Older codex builds (verified on a 2026-04-04 rollout) emit the
        // failure as its own `error` event and leave `task_complete` bare.
        let lines = vec![
            json!({
                "type": "event_msg",
                "payload": {
                    "type": "error",
                    "message": "stream disconnected before completion",
                    "codex_error_info": "stream"
                }
            }),
            json!({
                "type": "event_msg",
                "payload": { "type": "task_complete", "last_agent_message": null }
            }),
        ];
        let out = normalize_messages(lines);
        assert_eq!(
            out.len(),
            1,
            "the bare task_complete must not add a second row"
        );
        assert_eq!(out[0]["isTurnError"], json!(true));
        assert_eq!(
            out[0]["message"]["content"][0]["text"],
            json!("stream disconnected before completion")
        );
    }

    #[test]
    fn repeated_turn_error_is_emitted_once() {
        // A codex build that reports the same failure both ways would
        // otherwise stack two identical red rows on the transcript.
        let err = "Your access token could not be refreshed because your refresh token was already used. Please log out and sign in again.";
        let lines = vec![
            json!({
                "type": "event_msg",
                "payload": { "type": "error", "message": err }
            }),
            json!({
                "type": "event_msg",
                "payload": { "type": "task_complete", "error": { "message": err } }
            }),
        ];
        let out = normalize_messages(lines);
        assert_eq!(out.len(), 1, "the same failure must not render twice");
    }

    #[test]
    fn recommended_plugins_user_context_is_tagged_is_meta() {
        // Codex injects this runtime block with role=user (unlike its other
        // role=developer boilerplate), but it still must render as a collapsed
        // system-context row rather than as a user-authored chat bubble.
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "<recommended_plugins>\n- GitHub\n</recommended_plugins><environment_context>...</environment_context>"
                }]
            }
        })];

        let out = normalize_messages(lines);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0]["isMeta"], json!(true));
    }

    #[test]
    fn standalone_environment_context_user_msg_is_tagged_is_meta() {
        // Codex also injects `<environment_context>` as its own role=user
        // message (cwd/shell/date/sandbox preamble) without the
        // `<recommended_plugins>` prefix. It is runtime boilerplate, not a user
        // turn, so it must fold into a collapsed system-context row too.
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "<environment_context>\n  <cwd>/tmp</cwd>\n  <shell>zsh</shell>\n</environment_context>"
                }]
            }
        })];

        let out = normalize_messages(lines);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0]["isMeta"],
            json!(true),
            "standalone <environment_context> must be tagged isMeta so the frontend folds it"
        );
    }

    #[test]
    fn standalone_user_instructions_user_msg_is_tagged_is_meta() {
        // Codex injects the AGENTS.md guidance as a `<user_instructions>`
        // role=user message. Like <environment_context>, it can arrive standalone
        // (no <recommended_plugins> prefix). It is runtime-injected context, not a
        // user turn, so it must fold into a collapsed system-context row too.
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "<user_instructions>\n  Follow the house style.\n</user_instructions>"
                }]
            }
        })];

        let out = normalize_messages(lines);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0]["isMeta"],
            json!(true),
            "standalone <user_instructions> must be tagged isMeta so the frontend folds it"
        );
    }

    #[test]
    fn agents_md_instructions_heading_user_msg_is_tagged_is_meta() {
        // Newer codex CLI builds no longer wrap the AGENTS.md guidance in
        // `<user_instructions>`. Instead the role=user blob opens with a markdown
        // heading `# AGENTS.md instructions`, wraps the doc in
        // `<INSTRUCTIONS>…</INSTRUCTIONS>`, and appends `<environment_context>` to
        // the same message. It is still runtime-injected context, so it must fold.
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{
                    "type": "input_text",
                    "text": "# AGENTS.md instructions\n\n<INSTRUCTIONS>\nFollow the house style.\n</INSTRUCTIONS>\n<environment_context>\n  <cwd>/tmp</cwd>\n</environment_context>"
                }]
            }
        })];

        let out = normalize_messages(lines);
        assert_eq!(out.len(), 1);
        assert_eq!(
            out[0]["isMeta"],
            json!(true),
            "codex's `# AGENTS.md instructions` blob must be tagged isMeta so the frontend folds it"
        );
    }

    #[test]
    fn runtime_marker_user_msgs_are_tagged_is_meta() {
        // Codex also injects two low-frequency runtime markers as role=user
        // messages: `<turn_aborted>` (interrupt notice; its developer-role
        // variant already folds) and `<subagent_notification>` (subagent status
        // JSON). Both are runtime-injected, not user turns, so they must fold
        // into collapsed system-context rows too.
        let cases = [
            "<turn_aborted>\nThe user interrupted the previous turn on purpose.\n</turn_aborted>",
            "<subagent_notification>\n{\"agent_id\":\"abc\",\"status\":{}}\n</subagent_notification>",
        ];
        for text in cases {
            let lines = vec![json!({
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{ "type": "input_text", "text": text }]
                }
            })];
            let out = normalize_messages(lines);
            assert_eq!(out.len(), 1);
            assert_eq!(
                out[0]["isMeta"],
                json!(true),
                "runtime-marker user message must be tagged isMeta: {text}"
            );
        }
    }

    #[test]
    fn normalize_messages_renders_custom_tool_call_and_output() {
        // Current Codex rollouts record tool calls as `custom_tool_call` /
        // `custom_tool_call_output` (name="exec", input is a script string,
        // output is an array of text blocks) rather than the older
        // `function_call` / `local_shell_call` shape. The parser must surface
        // both — otherwise the whole tool timeline (including `apply_patch`
        // file edits carried inside these exec calls) vanishes and a session
        // that actually changed files looks like it did nothing.
        let lines = vec![
            json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call",
                    "id": "ctc_abc",
                    "status": "completed",
                    "call_id": "call_XYZ",
                    "name": "exec",
                    "input": "const patch = \"*** Begin Patch\\n*** Update File: foo.rs\\n\"; apply_patch(patch)"
                },
                "timestamp": "t0"
            }),
            json!({
                "type": "response_item",
                "payload": {
                    "type": "custom_tool_call_output",
                    "call_id": "call_XYZ",
                    "output": [
                        {"type": "input_text", "text": "Success. Updated the following files:"},
                        {"type": "input_text", "text": "M foo.rs"}
                    ]
                },
                "timestamp": "t1"
            }),
        ];

        let out = normalize_messages(lines);

        // A tool_use block keyed by the call_id, carrying the input.
        let tool_use = out
            .iter()
            .find(|m| {
                m.get("message")
                    .and_then(|msg| msg.get("content"))
                    .and_then(|c| c.as_array())
                    .and_then(|blocks| blocks.first())
                    .and_then(|b| b.get("type"))
                    .and_then(|t| t.as_str())
                    == Some("tool_use")
            })
            .expect("custom_tool_call should render a tool_use block");
        let block = &tool_use["message"]["content"][0];
        assert_eq!(block["id"], json!("call_XYZ"));
        assert_eq!(block["name"], json!("exec"));
        assert!(
            block["input"]["command"]
                .as_str()
                .unwrap_or_default()
                .contains("*** Begin Patch"),
            "tool_use input must carry the exec script (incl. apply_patch)"
        );

        // A matching tool_result carrying the joined output text.
        let result = out
            .iter()
            .find(|m| m.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
            .expect("custom_tool_call_output should render a tool_result block");
        assert_eq!(result["tool_use_id"], json!("call_XYZ"));
        let content = result["content"].as_str().unwrap_or_default();
        assert!(
            content.contains("Success") && content.contains("M foo.rs"),
            "tool_result must carry the joined output text, got: {content}"
        );
    }

    #[test]
    fn normalize_messages_rehydrates_nested_fleet_ask_completion() {
        // Deferred MCP calls made from code-mode exec are represented only by
        // mcp_tool_call_end. Preserve the question and answer as a standard
        // decision tool pair so the resolved card remains in the conversation.
        let lines = vec![json!({
            "type": "event_msg",
            "timestamp": "t0",
            "payload": {
                "type": "mcp_tool_call_end",
                "call_id": "exec-inner-1",
                "invocation": {
                    "server": "fleet",
                    "tool": "fleet__ask",
                    "arguments": {
                        "questions": [{
                            "header": "Merge",
                            "question": "Merge now?",
                            "options": [{"label": "Yes", "description": "Merge it"}]
                        }]
                    }
                },
                "result": {
                    "Ok": {
                        "content": [{"type": "text", "text": "{\"Merge now?\":\"Yes\"}"}],
                        "isError": false
                    }
                }
            }
        })];

        let out = normalize_messages(lines);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0]["message"]["content"][0]["type"], json!("tool_use"));
        assert_eq!(
            out[0]["message"]["content"][0]["name"],
            json!("mcp__fleet__fleet__ask")
        );
        assert_eq!(
            out[0]["message"]["content"][0]["input"]["questions"][0]["question"],
            json!("Merge now?")
        );
        assert_eq!(out[1]["tool_use_id"], json!("exec-inner-1"));
        assert!(out[1]["content"].as_str().unwrap().contains("Yes"));
        assert_eq!(out[1]["is_error"], json!(false));
    }

    #[test]
    fn normalize_messages_ignores_unrelated_mcp_completion_events() {
        let lines = vec![json!({
            "type": "event_msg",
            "payload": {
                "type": "mcp_tool_call_end",
                "call_id": "other-1",
                "invocation": {
                    "server": "another-server",
                    "tool": "lookup",
                    "arguments": {}
                },
                "result": {"Ok": {"content": []}}
            }
        })];
        assert!(normalize_messages(lines).is_empty());
    }

    #[test]
    fn exec_note_from_script_extracts_leading_line_comment() {
        // First non-empty line is a `//` comment → lifted (sans `//`, trimmed).
        assert_eq!(
            exec_note_from_script("// 列出 sample 目录的全部文件\nconst f = ls();"),
            Some("列出 sample 目录的全部文件".to_string())
        );
        // Leading blank lines are skipped.
        assert_eq!(
            exec_note_from_script("\n\n  // do a thing  \ncode();"),
            Some("do a thing".to_string())
        );
        // No leading comment → None (falls back to raw code in the card).
        assert_eq!(
            exec_note_from_script("const x = ALL_TOOLS.filter(t => t.name);"),
            None
        );
        // A `//` with no text is not a usable summary.
        assert_eq!(exec_note_from_script("//\ncode();"), None);
        // The yield pragma is skipped; the summary comment below it wins.
        assert_eq!(
            exec_note_from_script("// @exec: {\"yield_time_ms\": 1800000}\n// 发送决策卡\nawait x();"),
            Some("发送决策卡".to_string())
        );
        assert_eq!(
            exec_note_from_script("// @exec: {\"yield_time_ms\": 1800000}\nawait x();"),
            None
        );
    }

    #[test]
    fn normalize_messages_lifts_exec_note_from_first_comment() {
        // An exec whose first line is a `// ...` comment surfaces `exec_note`
        // alongside `command`, so the card can show the human summary.
        let lines = vec![json!({
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call",
                "call_id": "call_1",
                "name": "exec",
                "input": "// 运行脚本并核对输出\nrun(\"python fizzbuzz.py\");"
            },
            "timestamp": "t0"
        })];
        let out = normalize_messages(lines);
        let block = &out[0]["message"]["content"][0];
        assert_eq!(block["name"], json!("exec"));
        assert_eq!(block["input"]["exec_note"], json!("运行脚本并核对输出"));
        assert!(block["input"]["command"]
            .as_str()
            .unwrap_or_default()
            .contains("fizzbuzz"));

        // An exec without a leading comment carries no exec_note.
        let bare = normalize_messages(vec![json!({
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call",
                "call_id": "call_2",
                "name": "exec",
                "input": "const x = 1;"
            },
            "timestamp": "t1"
        })]);
        assert!(bare[0]["message"]["content"][0]["input"]
            .get("exec_note")
            .is_none());
    }

    #[test]
    fn normalize_messages_structures_patch_apply_end_as_tool_call() {
        // Codex emits `patch_apply_end` after applying an apply_patch, carrying
        // the exact applied unified diff for every file. Preserve it as a real
        // tool call/result pair rather than assistant prose so every client can
        // render the same patch card as a direct apply_patch invocation.
        let lines = vec![json!({
            "type": "event_msg",
            "payload": {
                "type": "patch_apply_end",
                "call_id": "exec-abc",
                "success": true,
                "stdout": "Success. Updated the following files:\nM /repo/foo.rs\n",
                "changes": {
                    "/repo/foo.rs": {
                        "type": "update",
                        "unified_diff": "@@ -1 +1 @@\n-old\n+new\n",
                        "move_path": null
                    },
                    "/repo/new.rs": {
                        "type": "add",
                        "unified_diff": "@@ -0,0 +1 @@\n+hello\n",
                        "move_path": null
                    },
                    "/repo/old.rs": {
                        "type": "delete",
                        "unified_diff": "@@ -1 +0,0 @@\n-bye\n",
                        "move_path": null
                    }
                }
            },
            "timestamp": "t0"
        })];

        let out = normalize_messages(lines);
        let tool = out
            .iter()
            .find_map(|m| m.get("message")?.get("content")?.as_array()?.first())
            .expect("patch event should produce a tool_use block");
        assert_eq!(tool["type"], json!("tool_use"));
        assert_eq!(tool["name"], json!("apply_patch"));
        assert_eq!(tool["id"], json!("exec-abc"));
        let command = tool["input"]["command"].as_str().unwrap();
        assert!(command.contains("*** Update File: /repo/foo.rs"));
        assert!(command.contains("*** Add File: /repo/new.rs"));
        assert!(command.contains("*** Delete File: /repo/old.rs"));
        assert!(command.contains("@@ -1 +1 @@\n-old\n+new"));

        let result = out
            .iter()
            .find(|m| m.get("type").and_then(|value| value.as_str()) == Some("tool_result"))
            .expect("patch event should produce a matching tool_result");
        assert_eq!(result["tool_use_id"], json!("exec-abc"));
        assert_eq!(result["is_error"], json!(false));
        assert!(result["content"].as_str().unwrap().contains("Updated"));

        assert!(
            out.iter().all(|m| {
                m.get("message")
                    .and_then(|message| message.get("content"))
                    .and_then(|value| value.as_array())
                    .is_none_or(|blocks| blocks.iter().all(|block| block.get("text").is_none()))
            }),
            "patch event must no longer emit assistant prose: {out:#?}"
        );
    }

    #[test]
    fn normalize_messages_flags_failed_patch_apply() {
        // A failed apply must not read as a successful edit.
        let lines = vec![json!({
            "type": "event_msg",
            "payload": {
                "type": "patch_apply_end",
                "call_id": "exec-xyz",
                "success": false,
                "stderr": "patch does not apply",
                "changes": {"/repo/foo.rs": {"type": "update"}}
            }
        })];

        let out = normalize_messages(lines);
        let tool = &out[0]["message"]["content"][0];
        assert_eq!(tool["type"], json!("tool_use"));
        assert_eq!(tool["name"], json!("apply_patch"));
        let result = out
            .iter()
            .find(|m| m.get("type").and_then(|value| value.as_str()) == Some("tool_result"))
            .expect("failed patch still needs a result");
        assert_eq!(result["tool_use_id"], json!("exec-xyz"));
        assert_eq!(result["is_error"], json!(true));
        assert!(result["content"]
            .as_str()
            .unwrap()
            .contains("patch does not apply"));
    }

    #[test]
    fn parse_source_exec_is_top_level_not_subagent() {
        // Fleet launches every codex session via `codex exec`, so the SQLite
        // `threads.source` column is the plain string "exec". That is a
        // TOP-LEVEL session, not a subagent — real codex subagents record a
        // JSON source (`{"subagent":{"thread_spawn":...}}`), handled by the JSON
        // branch below. Misclassifying plain "exec" as a subagent set
        // is_subagent=true, which the desktop's `adhocSessions` filter
        // (`!isSubagent && isFleetOwnedEntrypoint`) then excluded — so a
        // Fleet-spawned codex "New session" never surfaced and the launcher hung
        // forever on "Starting session...".
        assert!(
            !super::parse_source("exec").is_subagent,
            "plain exec is top-level"
        );
        assert!(!super::parse_source("EXEC").is_subagent, "case-insensitive");
        // Interactive TUI ("cli") and IDE sources are top-level too.
        assert!(!super::parse_source("cli").is_subagent);
        assert!(!super::parse_source("vscode").is_subagent);
        // Real subagents (JSON source) MUST still classify as subagents.
        let sub = super::parse_source(
            r#"{"subagent":{"thread_spawn":{"parent_thread_id":"019d","agent_nickname":"Goodall","agent_role":"explorer"}}}"#,
        );
        assert!(sub.is_subagent, "JSON subagent source stays a subagent");
        assert_eq!(sub.parent_thread_id.as_deref(), Some("019d"));
    }

    /// Differencing the cumulative snapshots must telescope to the final total,
    /// survive codex's duplicate `token_count` events (which would double-count
    /// if `last_token_usage` were summed instead — 34 of this host's 243
    /// sessions do that), and clamp a backwards-stepping snapshot to zero
    /// instead of wrapping.
    #[test]
    fn codex_token_deltas_telescope_and_survive_duplicates_and_regressions() {
        let snap = |ts: Option<&str>, raw: u64, cached: u64, out: u64| {
            let mut v = json!({
                "type": "event_msg",
                "payload": { "type": "token_count", "info": { "total_token_usage": {
                    "input_tokens": raw, "cached_input_tokens": cached, "output_tokens": out
                }}}
            });
            if let Some(t) = ts {
                v["timestamp"] = json!(t);
            }
            v
        };
        let lines = vec![
            snap(Some("2026-07-15T10:00:00Z"), 1_000, 400, 100),
            // Duplicate of the same turn: identical cumulative figures → zero
            // delta, so it must not open a second entry.
            snap(Some("2026-07-15T10:00:00Z"), 1_000, 400, 100),
            snap(Some("2026-07-16T10:00:00Z"), 3_000, 1_400, 250),
            // A backwards step: clamped, and must not corrupt the next delta.
            snap(Some("2026-07-16T11:00:00Z"), 2_000, 900, 200),
            snap(Some("2026-07-16T12:00:00Z"), 4_000, 1_900, 400),
            // No timestamp → still measured, but unplaceable on a day.
            snap(None, 5_000, 2_400, 450),
        ];

        let deltas = codex_token_deltas_from_lines(&lines);

        assert_eq!(
            deltas.len(),
            4,
            "duplicate and backwards events dropped: {deltas:?}"
        );
        // Turn 1: raw 1000 (400 cached) → 600 full-price.
        assert_eq!(deltas[0].input_tokens, 600);
        assert_eq!(deltas[0].cached_input_tokens, 400);
        assert_eq!(deltas[0].output_tokens, 100);
        assert!(deltas[0].timestamp_ms.is_some());
        // Turn 2: raw +2000, cached +1000 → 1000 full-price, output +150.
        assert_eq!(
            (
                deltas[1].input_tokens,
                deltas[1].cached_input_tokens,
                deltas[1].output_tokens
            ),
            (1_000, 1_000, 150)
        );
        // Turn 3 is measured against the true running max (3000/1400/250), not
        // the backwards snapshot: raw +1000, cached +500, output +150.
        assert_eq!(
            (
                deltas[2].input_tokens,
                deltas[2].cached_input_tokens,
                deltas[2].output_tokens
            ),
            (500, 500, 150)
        );
        assert_eq!(
            deltas[3].timestamp_ms, None,
            "undated turn keeps a None stamp"
        );

        // Telescoping: Σ deltas == the final cumulative snapshot.
        let sum_full: u64 = deltas.iter().map(|d| d.input_tokens).sum();
        let sum_cached: u64 = deltas.iter().map(|d| d.cached_input_tokens).sum();
        let sum_out: u64 = deltas.iter().map(|d| d.output_tokens).sum();
        assert_eq!(sum_full + sum_cached, 5_000, "Σ input == final raw input");
        assert_eq!(sum_cached, 2_400, "Σ cached == final cached");
        assert_eq!(sum_out, 450, "Σ output == final output");
    }

    #[test]
    fn codex_cost_and_input_prices_last_token_count() {
        // Real gpt-5.6-sol usage shape: cached is a subset of input, output
        // already includes reasoning. An earlier token_count is present to
        // prove we read the LAST (cumulative) one, not the first.
        let lines = vec![
            json!({
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": { "total_token_usage": {
                        "input_tokens": 1000, "cached_input_tokens": 0, "output_tokens": 10
                    }}
                }
            }),
            json!({
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": { "total_token_usage": {
                        "input_tokens": 136970,
                        "cached_input_tokens": 123392,
                        "output_tokens": 565,
                        "reasoning_output_tokens": 60,
                        "total_tokens": 137535
                    }}
                }
            }),
        ];
        let (cost, input) = codex_cost_and_input(&lines, Some("gpt-5.6-sol"));
        assert_eq!(input, 136970, "reports cumulative input");
        // (136970-123392)/1M*$4 + 123392/1M*$0.40 + 565/1M*$20
        let expected = 13578.0 / 1e6 * 4.0 + 123392.0 / 1e6 * 0.40 + 565.0 / 1e6 * 20.0;
        assert!(
            (cost - expected).abs() < 1e-9,
            "cost {cost} != expected {expected}"
        );
    }

    #[test]
    fn codex_cost_and_input_surcharges_only_the_long_request() {
        // Two requests: 100K raw input, then 300K raw input. Only the second is
        // over 272K, so only it bills at the long tier — pricing the 400K
        // cumulative total as one request would surcharge both. gpt-6-sol has
        // no subscription waiver, so the result does not depend on auth.json.
        let tc = |input: u64, output: u64| {
            json!({
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": { "total_token_usage": {
                        "input_tokens": input, "cached_input_tokens": 0, "output_tokens": output
                    }}
                }
            })
        };
        let lines = vec![tc(100_000, 1_000), tc(400_000, 3_000)];
        let (cost, input) = codex_cost_and_input(&lines, Some("gpt-6-sol"));
        assert_eq!(input, 400_000);
        // gpt-6-sol: $2 / $10 short, $4 / $15 long.
        let expected = 0.1 * 2.0 + 0.001 * 10.0 + 0.3 * 4.0 + 0.002 * 15.0;
        assert!(
            (cost - expected).abs() < 1e-9,
            "cost {cost} != expected {expected}"
        );
    }

    #[test]
    fn codex_cost_and_input_absent_model_uses_gpt_sol() {
        // No model -> "gpt" -> 5.6 Sol tier. 1M full-price input = $4.
        let lines = vec![json!({
            "type": "event_msg",
            "payload": { "type": "token_count", "info": { "total_token_usage": {
                "input_tokens": 1_000_000, "cached_input_tokens": 0, "output_tokens": 0
            }}}
        })];
        let (cost, input) = codex_cost_and_input(&lines, None);
        assert_eq!(input, 1_000_000);
        assert!(
            (cost - 4.0).abs() < 1e-9,
            "gpt sol input = $4/M, got {cost}"
        );
    }

    #[test]
    fn codex_cost_and_input_no_token_count_is_zero() {
        let lines = vec![json!({ "type": "response_item", "payload": {} })];
        assert_eq!(codex_cost_and_input(&lines, Some("gpt-5.6-sol")), (0.0, 0));
    }

    #[test]
    fn latest_total_token_usage_reads_last_cumulative_and_clamps_cached() {
        // Two token_count events prove we read the LAST (cumulative) one, and
        // cached is clamped to input so `input - cached` can never underflow.
        let lines = vec![
            json!({"type":"event_msg","payload":{"type":"token_count","info":{
                "total_token_usage":{"input_tokens":1000,"cached_input_tokens":0,"output_tokens":10}}}}),
            json!({"type":"event_msg","payload":{"type":"token_count","info":{
                "total_token_usage":{"input_tokens":136970,"cached_input_tokens":999999,"output_tokens":565}}}}),
        ];
        // cached (999999) is clamped down to input (136970).
        assert_eq!(
            latest_total_token_usage(&lines),
            Some((136970, 136970, 565))
        );
    }

    #[test]
    fn latest_total_token_usage_none_without_token_count() {
        let lines = vec![json!({"type":"response_item","payload":{}})];
        assert_eq!(latest_total_token_usage(&lines), None);
    }

    #[test]
    fn codex_token_breakdown_splits_full_price_and_sums_to_total() {
        // raw input (incl. cached) = 136970, cached = 123392, output = 565.
        // Panel must show full-price input = 136970 - 123392 = 13578, and the
        // three rows (13578 + 123392 + 565) must sum to total_tokens 137535.
        let lines = vec![
            json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "total_token_usage":{
                "input_tokens":136970,"cached_input_tokens":123392,"output_tokens":565
            }}}}),
        ];
        let b = codex_token_breakdown_from_lines(&lines, Some("gpt-5.6-sol".to_string()));
        assert_eq!(b.input_tokens, 13578);
        assert_eq!(b.cached_input_tokens, 123392);
        assert_eq!(b.output_tokens, 565);
        assert_eq!(b.total_tokens, 137535);
        assert_eq!(
            b.input_tokens + b.cached_input_tokens + b.output_tokens,
            b.total_tokens
        );
        // Same cost math as the header's codex_cost_and_input.
        let expected = 13578.0 / 1e6 * 4.0 + 123392.0 / 1e6 * 0.40 + 565.0 / 1e6 * 20.0;
        assert!((b.cost_usd - expected).abs() < 1e-9, "cost {}", b.cost_usd);
    }

    #[test]
    fn codex_token_breakdown_zeroed_when_no_token_count() {
        // A rollout that exists but hasn't emitted a token_count yet yields an
        // all-zero breakdown (the panel shows a zero row, not an error).
        let lines = vec![json!({"type":"response_item","payload":{}})];
        let b = codex_token_breakdown_from_lines(&lines, None);
        assert_eq!(b.total_tokens, 0);
        assert_eq!(b.cost_usd, 0.0);
        assert_eq!(b.context_percent, None);
    }

    /// The scanner's Fleet-ownership signal: the rollout's first `session_meta`
    /// line carries `originator`, and Fleet stamps `"fleet"` there via
    /// `CODEX_INTERNAL_ORIGINATOR_OVERRIDE`. `read_rollout_originator` must pull
    /// exactly that value (and only from a real `session_meta` line).
    #[test]
    fn read_rollout_originator_pulls_session_meta_originator() {
        use std::io::Write;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"type":"session_meta","payload":{{"id":"t1","originator":"fleet","source":"exec"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"type":"turn_context","payload":{{"model":"gpt-5"}}}}"#
        )
        .unwrap();
        assert_eq!(
            read_rollout_originator(f.path()).as_deref(),
            Some("fleet"),
            "must read originator from the first session_meta line"
        );
    }

    #[test]
    fn extract_thread_id_handles_exec_resume_positional() {
        use super::extract_thread_id_from_args;
        // Fleet's own resume argv (build_codex_resume_args): the thread id is a
        // positional after the `resume` subcommand, not a `--resume` flag. This
        // is the shape a live Fleet auto-resume / handoff-resume process has, so
        // proc_alive depends on parsing it.
        let argv: Vec<String> = [
            "exec",
            "resume",
            "019f-thread-xyz",
            "--json",
            "--skip-git-repo-check",
            "--",
            "hi",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        assert_eq!(
            extract_thread_id_from_args(&argv).as_deref(),
            Some("019f-thread-xyz")
        );
        // The flag forms must keep working.
        let flagged: Vec<String> = ["--resume", "abc"].iter().map(|s| s.to_string()).collect();
        assert_eq!(
            extract_thread_id_from_args(&flagged).as_deref(),
            Some("abc")
        );
    }

    /// A Codex turn that dies mid-flight leaves the snapshot `proc_alive = true`
    /// with no live process. `reconcile_codex_liveness` must clamp exactly the
    /// genuinely-dead Codex sessions and leave live ones (and non-Codex ones)
    /// untouched. Uses the injectable process slice so the result is independent
    /// of the host's real process table.
    #[test]
    fn reconcile_clamps_only_dead_codex_sessions() {
        use super::reconcile_codex_liveness;
        use crate::session::{SessionInfo, SessionStatus};
        let _lock = crate::session::fleet_home_lock();

        let mk = |id: &str, source: &str| {
            let mut s = SessionInfo::default();
            s.id = id.into();
            s.agent_source = source.into();
            s.proc_alive = true;
            s.status = SessionStatus::Executing;
            // Every session enters with a live speed reading so the assertions
            // below can tell "zeroed because dead" from "was never set".
            s.token_speed = 812.0;
            s.agent_token_speed = 812.0;
            s.cost_speed_usd_per_min = 4.5;
            s
        };

        // dead codex (not in proc set, no spawn-pid note) — must be clamped.
        // live codex (thread id present in proc set) — must be left running.
        // claude session — codex reconcile must ignore it entirely.
        let mut sessions = vec![
            mk(
                "t-dead-codex",
                crate::codex_launch::FLEET_AGENT_SOURCE_CODEX,
            ),
            mk(
                "t-live-codex",
                crate::codex_launch::FLEET_AGENT_SOURCE_CODEX,
            ),
            mk("t-claude", "claude"),
        ];
        let changed = reconcile_codex_liveness(&mut sessions, &|id| id == "t-live-codex");

        assert!(changed, "a dead codex session must be reconciled");
        assert!(!sessions[0].proc_alive, "dead session proc_alive cleared");
        assert_eq!(
            sessions[0].status,
            SessionStatus::WaitingInput,
            "dead session status clamped to WaitingInput"
        );
        assert_eq!(
            (
                sessions[0].token_speed,
                sessions[0].agent_token_speed,
                sessions[0].cost_speed_usd_per_min
            ),
            (0.0, 0.0, 0.0),
            "both rates frozen in the dead turn's 300s window must go with the status"
        );
        assert!(sessions[1].proc_alive, "live codex session left untouched");
        assert_eq!(
            sessions[1].status,
            SessionStatus::Executing,
            "live codex session status preserved"
        );
        assert_eq!(
            (sessions[1].token_speed, sessions[1].cost_speed_usd_per_min),
            (812.0, 4.5),
            "a running codex turn must keep contributing both rates"
        );
        assert!(
            sessions[2].proc_alive,
            "non-codex session must be ignored by codex reconcile"
        );
        assert_eq!(
            (sessions[2].token_speed, sessions[2].cost_speed_usd_per_min),
            (812.0, 4.5),
            "codex reconcile must not zero a Claude session's rates"
        );
    }

    /// The stall predicate: a live pid with a rollout silent past the
    /// threshold is stalled; fresh writes, a missing pid (turn already ended),
    /// or no observable timestamp at all must all read as not-stalled.
    #[test]
    fn evaluate_codex_stall_thresholds() {
        use super::{evaluate_codex_stall, CODEX_STALL_SILENCE_SECS};
        use std::time::{Duration, SystemTime};

        let now = SystemTime::now();
        let silent = now - Duration::from_secs(CODEX_STALL_SILENCE_SECS + 5);
        let fresh = now - Duration::from_secs(30);

        // Alive + long-silent → stalled, silence reported.
        let hit = evaluate_codex_stall(Some(42), Some(silent), now);
        assert_eq!(hit.map(|(pid, _)| pid), Some(42));
        assert!(hit.unwrap().1 >= CODEX_STALL_SILENCE_SECS);

        // Alive + recent write → healthy.
        assert!(evaluate_codex_stall(Some(42), Some(fresh), now).is_none());

        // No live process → nothing to interrupt.
        assert!(evaluate_codex_stall(None, Some(silent), now).is_none());

        // No observable timestamp → stay hands-off rather than guess.
        assert!(evaluate_codex_stall(Some(42), None, now).is_none());
    }

    /// The silence floor must use the freshest of rollout mtime and spawn-note
    /// time: a just-resumed turn whose rollout mtime is old (the hang happened
    /// before its first write) must not be interrupted right away.
    #[test]
    fn evaluate_codex_stall_spawn_floor() {
        use super::{evaluate_codex_stall, CODEX_STALL_SILENCE_SECS};
        use std::time::{Duration, SystemTime};

        let now = SystemTime::now();
        let old_mtime = now - Duration::from_secs(CODEX_STALL_SILENCE_SECS * 2);
        let fresh_spawn = now - Duration::from_secs(60);

        // Caller computes last_write = max(mtime, spawn) — replicate that here.
        let last_write = Some(old_mtime.max(fresh_spawn));
        assert!(
            evaluate_codex_stall(Some(42), last_write, now).is_none(),
            "fresh spawn must floor the silence even with an old rollout mtime"
        );
    }

    /// An image thread must not survive the scan as a `SessionInfo` — that type
    /// is what the turn-completion card, auto-resume and the pending-message
    /// drain all act on. Real threads alongside it must be untouched.
    #[test]
    fn scan_drops_internal_image_threads_and_keeps_real_ones() {
        // Same reason as every other FLEET_HOME test in the crate: the var is
        // process-global, so a sibling test flipping it between the marker
        // write and the scan makes this one look for a file in a dir it never
        // wrote to.
        let _env_guard = crate::session::fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!(
            "fleet-internal-thread-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        std::fs::create_dir_all(&tmp).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", &tmp);

        let image_id = "01a0a794-3dcd-7d90-9ea1-fbe5bb453386";
        let real_id = "01a0a79a-f515-7133-950f-a5fb9beb18a9";
        crate::codex_image::mark_internal_thread(image_id);

        let sessions = vec![
            crate::session::SessionInfo {
                id: image_id.into(),
                ..Default::default()
            },
            crate::session::SessionInfo {
                id: real_id.into(),
                ..Default::default()
            },
        ];
        let kept: Vec<String> = super::drop_internal_threads(sessions)
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(
            kept,
            vec![real_id.to_string()],
            "only the image thread may be dropped"
        );

        match prev {
            Some(p) => std::env::set_var("FLEET_HOME", p),
            None => std::env::remove_var("FLEET_HOME"),
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn read_rollout_originator_none_without_meta_or_field() {
        use std::io::Write;
        // First line is not session_meta → None (we only trust line 1).
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"type":"turn_context","payload":{{"model":"gpt-5"}}}}"#
        )
        .unwrap();
        assert_eq!(read_rollout_originator(f.path()), None);

        // session_meta without an originator field → None.
        let mut g = tempfile::NamedTempFile::new().unwrap();
        writeln!(g, r#"{{"type":"session_meta","payload":{{"id":"t2"}}}}"#).unwrap();
        assert_eq!(read_rollout_originator(g.path()), None);
    }

    #[test]
    fn codex_tail_completeness_counts_normalized_not_raw_lines() {
        use super::CodexSource;
        use crate::agent_source::AgentSource;
        use std::io::Write;

        // A rollout with 10 renderable assistant turns followed by a long run of
        // `token_count` events that normalize to ZERO messages. The raw line
        // count far exceeds the requested tail, but normalization collapses the
        // trailing lines away.
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, r#"{{"type":"session_meta","payload":{{"id":"t1"}}}}"#).unwrap();
        for i in 0..10 {
            writeln!(
                f,
                r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"reply {i}"}}]}}}}"#
            )
            .unwrap();
        }
        for _ in 0..20 {
            writeln!(
                f,
                r#"{{"type":"event_msg","payload":{{"type":"token_count"}}}}"#
            )
            .unwrap();
        }
        f.flush().unwrap();

        let uri = format!("codex://{}", f.path().display());
        let src = CodexSource::new();

        // A tail of 5 must surface >=5 normalized messages when the file holds
        // 10, so the frontend's `len < tail` completeness heuristic stays honest.
        // The old raw-line window returned 0 here (the last 5 raw lines are all
        // `token_count`), so `fullyLoaded` was wrongly set and earlier turns —
        // including the user's opening prompt — became unreachable.
        let tail5 = src.get_messages_tail(&uri, 5).unwrap();
        assert!(
            tail5.len() >= 5,
            "tail(5) should surface >=5 normalized messages, got {}",
            tail5.len()
        );

        // Asking for more than the file holds returns every message; being
        // `< tail` this correctly signals "fully loaded".
        let tail100 = src.get_messages_tail(&uri, 100).unwrap();
        assert_eq!(tail100.len(), 10, "tail(100) should return every message");
    }

    /// A Codex subagent's rollout is a FORK: it opens with its own
    /// `session_meta`, then the parent's, then the parent's entire conversation
    /// replayed, and only then its own work. Rendering the file from the top is
    /// what made "viewing a subagent still shows the parent session" — both `get_messages` and the tail
    /// must start at the fork's own first row.
    #[test]
    fn codex_fork_rollout_drops_replayed_parent_conversation() {
        use super::CodexSource;
        use crate::agent_source::AgentSource;
        use std::io::Write as _;

        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, r#"{{"type":"session_meta","payload":{{"id":"child","forked_from_id":"parent","originator":"fleet"}}}}"#).unwrap();
        writeln!(
            f,
            r#"{{"type":"session_meta","payload":{{"id":"parent","originator":"fleet"}}}}"#
        )
        .unwrap();
        for i in 0..8 {
            writeln!(f, r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"parent turn {i}"}}]}}}}"#).unwrap();
        }
        writeln!(f, r#"{{"type":"event_msg","payload":{{"type":"thread_settings_applied","thread_id":"child"}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"subagent reply"}}]}}}}"#).unwrap();
        f.flush().unwrap();

        let uri = format!("codex://{}", f.path().display());
        let src = CodexSource::new();

        let all = src.get_messages(&uri).unwrap();
        let texts = format!("{all:?}");
        assert!(
            texts.contains("subagent reply"),
            "the subagent's own turn must survive: {texts}"
        );
        assert!(
            !texts.contains("parent turn"),
            "the replayed parent conversation must be dropped: {texts}"
        );

        // The tail path reads a window that never includes line 1, so it must
        // pick the fork marker up from the meta read it does separately.
        let tail = src.get_messages_tail(&uri, 50).unwrap();
        assert_eq!(
            tail.len(),
            all.len(),
            "tail(50) returns the whole fork body"
        );
        assert!(!format!("{tail:?}").contains("parent turn"));
    }

    /// The trim is keyed on the fork marker, so an ordinary rollout — and an
    /// older fork with no `thread_settings_applied` row (cli 0.116, 2026-03) —
    /// must come back untouched rather than lose its opening turns to a guess.
    #[test]
    fn codex_trim_forked_replay_leaves_non_forks_and_markerless_forks_alone() {
        let rows: Vec<serde_json::Value> = vec![
            serde_json::json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"hi"}]}}),
            serde_json::json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":"someone-else"}}),
        ];

        let plain = serde_json::json!({"id": "solo"});
        assert_eq!(
            super::trim_forked_replay(rows.clone(), Some(&plain)).len(),
            rows.len(),
            "a non-fork rollout is never trimmed"
        );

        let markerless = serde_json::json!({"id": "child", "forked_from_id": "parent"});
        assert_eq!(
            super::trim_forked_replay(rows.clone(), Some(&markerless)).len(),
            rows.len(),
            "a fork whose boundary marker is absent keeps every row"
        );

        assert_eq!(
            super::trim_forked_replay(rows.clone(), None).len(),
            rows.len()
        );
    }

    /// The live-follow path: `tail_incremental` must return *normalized* codex
    /// messages (each with the stable `uuid`) when the rollout grows, and an
    /// empty batch when it hasn't. This is what makes a mobile/desktop reply to
    /// a codex session actually appear (the raw byte-offset default would emit
    /// un-renderable `response_item` records — the bug this fixes).
    #[test]
    fn codex_tail_incremental_returns_normalized_messages_on_growth() {
        use super::CodexSource;
        use crate::agent_source::AgentSource;
        use std::io::Write as _;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(f, r#"{{"type":"session_meta","payload":{{"id":"t1","originator":"fleet","source":"exec"}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"response_item","payload":{{"type":"message","role":"user","content":[{{"type":"input_text","text":"hi"}}]}}}}"#).unwrap();
        writeln!(f, r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"first reply"}}]}}}}"#).unwrap();
        f.flush().unwrap();
        let uri = format!("codex://{}", f.path().display());
        let src = CodexSource::new();

        // Grown from offset 0: normalized messages come back, each with a uuid,
        // and new_offset lands at the current file size.
        let (lines, off1) = src.tail_incremental(&uri, 0).unwrap();
        assert!(
            lines
                .iter()
                .all(|m| m.get("uuid").and_then(|u| u.as_str()).is_some()),
            "every normalized codex tail message must carry a uuid"
        );
        assert!(
            lines.iter().any(|m| {
                m.get("type").and_then(|t| t.as_str()) == Some("assistant")
                    && m.to_string().contains("first reply")
            }),
            "the assistant reply must be present as a normalized message"
        );
        assert!(off1 > 0, "new_offset advances to EOF");

        // No growth: empty batch, offset unchanged.
        let (empty, off2) = src.tail_incremental(&uri, off1).unwrap();
        assert!(empty.is_empty(), "no growth => no messages");
        assert_eq!(off2, off1, "offset stays at EOF when nothing changed");

        // A new reply lands: the re-normalized window surfaces it.
        writeln!(f, r#"{{"type":"response_item","payload":{{"type":"message","role":"assistant","content":[{{"type":"output_text","text":"second reply"}}]}}}}"#).unwrap();
        f.flush().unwrap();
        let (lines2, off3) = src.tail_incremental(&uri, off1).unwrap();
        assert!(off3 > off1, "offset advances past the appended reply");
        assert!(
            lines2
                .iter()
                .any(|m| m.to_string().contains("second reply")),
            "the freshly-appended reply must appear on the next poll"
        );
    }

    fn window(used_percent: i32, window_mins: i64, resets_at_secs: i64) -> CodexRateLimitWindow {
        CodexRateLimitWindow {
            used_percent,
            window_duration_mins: Some(window_mins),
            resets_at: Some(resets_at_secs),
        }
    }

    // ── foxy-sourced snapshots ───────────────────────────────────────────────

    fn foxy_codex_account() -> crate::foxy::FoxyCodexAccount {
        crate::foxy::FoxyCodexAccount {
            email: "you@example.com".into(),
            plan: "Codex Team".into(),
            full_name: "Harry C".into(),
            primary: Some(CodexRateLimitWindow {
                used_percent: 1,
                window_duration_mins: None,
                resets_at: Some(1_787_622_736),
            }),
            secondary: None,
            rate_limit_buckets: Vec::new(),
        }
    }

    #[test]
    fn foxy_snapshot_is_labelled_with_its_source() {
        let item = codex_usage_from_foxy(foxy_codex_account());
        assert_eq!(item.usage_source, USAGE_SOURCE_FOXY);
    }

    #[test]
    fn foxy_snapshot_carries_the_primary_window_through() {
        let item = codex_usage_from_foxy(foxy_codex_account());
        let primary = item.primary.expect("primary preserved");
        assert_eq!(primary.used_percent, 1);
        assert_eq!(primary.resets_at, Some(1_787_622_736));
        assert!(item.secondary.is_none());
    }

    #[test]
    fn foxy_snapshot_carries_the_account_email() {
        // The usage panel names the Codex account the way it names the Claude
        // one; foxy is the only source that already knows which account is in
        // use, so dropping the email here left the card anonymous.
        let item = codex_usage_from_foxy(foxy_codex_account());
        assert_eq!(item.email.as_deref(), Some("you@example.com"));
    }

    #[test]
    fn foxy_snapshot_without_an_email_reports_none() {
        let mut account = foxy_codex_account();
        account.email = String::new();
        assert_eq!(codex_usage_from_foxy(account).email, None);
    }

    /// Build an unsigned JWT whose payload is `claims` — the shape codex writes
    /// into `auth.json` (`tokens.id_token`).
    fn id_token(claims: serde_json::Value) -> String {
        use base64::Engine as _;
        let enc = base64::engine::general_purpose::URL_SAFE_NO_PAD;
        format!(
            "{}.{}.{}",
            enc.encode(br#"{"alg":"RS256"}"#),
            enc.encode(serde_json::to_vec(&claims).unwrap()),
            enc.encode(b"sig"),
        )
    }

    #[test]
    fn app_server_account_email_comes_from_the_id_token_claim() {
        // Claim names verified against a live ~/.codex/auth.json.
        let auth = serde_json::json!({
            "auth_mode": "chatgpt",
            "tokens": {
                "id_token": id_token(serde_json::json!({
                    "email": "you@example.com",
                    "email_verified": true,
                    "name": "Harry C",
                })),
                "access_token": "at",
                "account_id": "acc",
            },
        });
        assert_eq!(
            codex_account_email_from_auth_json(&auth).as_deref(),
            Some("you@example.com"),
        );
    }

    #[test]
    fn api_key_auth_json_yields_no_account_email() {
        // API-key logins write no `tokens.id_token` at all.
        let auth = serde_json::json!({ "OPENAI_API_KEY": "sk-test" });
        assert_eq!(codex_account_email_from_auth_json(&auth), None);
    }

    #[test]
    fn malformed_id_token_yields_no_account_email() {
        let auth = serde_json::json!({ "tokens": { "id_token": "not-a-jwt" } });
        assert_eq!(codex_account_email_from_auth_json(&auth), None);
    }

    #[test]
    fn app_server_snapshot_collects_top_level_and_additional_buckets() {
        let item = codex_usage_from_app_server_result(&json!({
            "rateLimits": {
                "limitId": "codex", "planType": "plus",
                "primary": {"usedPercent": 12, "windowDurationMins": 300}
            },
            "rateLimitsByLimitId": {
                "base_model_inference": {
                    "limitName": "Luna Reserve", "normalModelSlug": "gpt-reserve",
                    "primary": {"usedPercent": 48, "windowDurationMins": 10080}
                }
            }
        }))
        .unwrap();
        assert_eq!(item.primary.as_ref().unwrap().used_percent, 12);
        assert_eq!(item.rate_limit_buckets.len(), 2);
        assert_eq!(
            item.rate_limit_buckets[0].limit_id.as_deref(),
            Some("codex")
        );
        assert_eq!(
            item.rate_limit_buckets[1].limit_id.as_deref(),
            Some("base_model_inference")
        );
        assert_eq!(
            item.rate_limit_buckets[1].limit_name.as_deref(),
            Some("Luna Reserve")
        );
    }

    #[test]
    fn foxy_plan_label_is_normalised_to_the_app_server_spelling() {
        // foxy stores "Codex Team"; codex itself reports "team". The plan badge
        // must not change depending on which source served the panel.
        assert_eq!(plan_type_from_foxy_label("Codex Team"), Some("team".into()));
        assert_eq!(plan_type_from_foxy_label("Codex Plus"), Some("plus".into()));
        assert_eq!(plan_type_from_foxy_label("Codex Pro"), Some("pro".into()));
    }

    #[test]
    fn foxy_plan_label_without_the_prefix_is_lowercased_as_is() {
        assert_eq!(plan_type_from_foxy_label("Team"), Some("team".into()));
    }

    #[test]
    fn foxy_empty_plan_label_yields_no_plan_type() {
        // Matches a Codex response that omits `planType` entirely.
        assert_eq!(plan_type_from_foxy_label(""), None);
        assert_eq!(plan_type_from_foxy_label("Codex "), None);
    }

    /// A foxy account with the given window percentages and nothing else.
    fn foxy_codex_account_at(
        primary: Option<i32>,
        secondary: Option<i32>,
    ) -> crate::foxy::FoxyCodexAccount {
        let w = |used_percent: i32| CodexRateLimitWindow {
            used_percent,
            window_duration_mins: None,
            resets_at: Some(1_787_622_736),
        };
        crate::foxy::FoxyCodexAccount {
            email: "you@example.com".into(),
            plan: "Codex Team".into(),
            full_name: "Harry C".into(),
            primary: primary.map(w),
            secondary: secondary.map(w),
            rate_limit_buckets: Vec::new(),
        }
    }

    #[test]
    fn foxy_snapshot_is_limited_when_the_primary_window_is_exhausted() {
        // foxy serves no `rateLimitReachedType`, so it is derived from the
        // percentages — otherwise `llm_provider::codex_quota_state` (its only
        // production consumer) would call an exhausted account Healthy.
        let item = codex_usage_from_foxy(foxy_codex_account_at(Some(100), None));
        assert_eq!(item.rate_limit_reached_type.as_deref(), Some("primary"));
    }

    #[test]
    fn foxy_snapshot_is_limited_when_the_secondary_window_is_exhausted() {
        let item = codex_usage_from_foxy(foxy_codex_account_at(Some(3), Some(100)));
        assert_eq!(item.rate_limit_reached_type.as_deref(), Some("secondary"));
    }

    #[test]
    fn foxy_snapshot_is_not_limited_just_below_full() {
        let item = codex_usage_from_foxy(foxy_codex_account_at(Some(99), Some(99)));
        assert_eq!(item.rate_limit_reached_type, None);
    }

    #[test]
    fn foxy_snapshot_is_not_limited_when_windows_are_absent() {
        let item = codex_usage_from_foxy(foxy_codex_account_at(None, None));
        assert_eq!(item.rate_limit_reached_type, None);
    }

    #[test]
    fn foxy_snapshot_leaves_credits_unknown() {
        // foxy polls no credits balance; inventing `has_credits: false` would
        // read as "confirmed no credits" in the panel.
        let item = codex_usage_from_foxy(foxy_codex_account());
        assert!(item.credits.is_none());
    }

    #[test]
    fn codex_rate_limit_state_none_when_not_reached() {
        // No `rateLimitReachedType` → account not limited → no state.
        let usage = CodexUsageItem {
            primary: Some(window(2, 10080, 1_784_636_186)),
            rate_limit_reached_type: None,
            ..Default::default()
        };
        assert!(codex_rate_limit_state_from_usage(&usage, chrono::Utc::now()).is_none());
    }

    #[test]
    fn codex_rate_limit_state_converts_resets_at_seconds() {
        // resetsAt is epoch SECONDS (measured against codex-cli 0.144.4), not ms.
        let resets_secs = 1_784_636_186_i64;
        let usage = CodexUsageItem {
            primary: Some(window(100, 10080, resets_secs)),
            rate_limit_reached_type: Some("primary".into()),
            ..Default::default()
        };
        let st =
            codex_rate_limit_state_from_usage(&usage, chrono::Utc::now()).expect("reached → Some");
        assert_eq!(
            st.resets_at.timestamp(),
            resets_secs,
            "resets_at must be interpreted as epoch seconds"
        );
        // error_timestamp = window start = resets_at - 7d (10080 min).
        assert_eq!(
            (st.resets_at - st.error_timestamp),
            chrono::Duration::minutes(10080)
        );
        // Unknown limit_type → skips the claude-metric recovery gate.
        assert_eq!(
            st.limit_type,
            crate::rate_limit_parser::RateLimitType::Unknown
        );
    }

    #[test]
    fn codex_rate_limit_state_prefers_secondary_when_reached() {
        let usage = CodexUsageItem {
            primary: Some(window(50, 10080, 2_000_000_000)),
            secondary: Some(window(100, 300, 1_900_000_000)),
            rate_limit_reached_type: Some("secondary".into()),
            ..Default::default()
        };
        let st = codex_rate_limit_state_from_usage(&usage, chrono::Utc::now()).unwrap();
        assert_eq!(st.resets_at.timestamp(), 1_900_000_000);
        // secondary window is 300 min = 5h.
        assert_eq!(
            (st.resets_at - st.error_timestamp),
            chrono::Duration::minutes(300)
        );
    }

    // ── rollout token_count.rate_limits (per-session) parsing ────────────────
    //
    // Shapes below are the REAL rollout `rate_limits` object (snake_case,
    // `window_minutes`, `used_percent` as float) verified against on-disk
    // codex-cli rollouts — distinct from the app-server camelCase snapshot.

    #[test]
    fn rollout_rate_limit_none_when_reached_type_null() {
        // Healthy turn: rate_limit_reached_type is present but null.
        let rl = json!({
            "limit_id": "codex", "plan_type": "team",
            "primary": {"used_percent": 3.0, "window_minutes": 10080, "resets_at": 1_784_636_185_i64},
            "secondary": null,
            "rate_limit_reached_type": null
        });
        assert!(codex_rate_limit_state_from_rollout(&rl, chrono::Utc::now()).is_none());
    }

    #[test]
    fn rollout_rate_limit_none_when_field_absent_legacy() {
        // Pre-0.14x rollout: no rate_limit_reached_type field at all.
        let rl = json!({
            "limit_id": "codex",
            "primary": {"used_percent": 26.0, "window_minutes": 300, "resets_at": 1_774_617_675_i64},
            "secondary": {"used_percent": 8.0, "window_minutes": 10080, "resets_at": 1_775_204_475_i64}
        });
        assert!(codex_rate_limit_state_from_rollout(&rl, chrono::Utc::now()).is_none());
    }

    #[test]
    fn rollout_rate_limit_secondary_reached_builds_state() {
        // A genuinely rate-limited turn: secondary (5h) window reached.
        let rl = json!({
            "limit_id": "codex", "plan_type": "team",
            "primary": {"used_percent": 50.0, "window_minutes": 10080, "resets_at": 2_000_000_000_i64},
            "secondary": {"used_percent": 100.0, "window_minutes": 300, "resets_at": 1_900_000_000_i64},
            "rate_limit_reached_type": "secondary"
        });
        let st = codex_rate_limit_state_from_rollout(&rl, chrono::Utc::now())
            .expect("reached secondary → Some");
        // resets_at from the SECONDARY window (the reached one), epoch seconds.
        assert_eq!(st.resets_at.timestamp(), 1_900_000_000);
        // window length 300 min drives error_timestamp = resets_at - 300min.
        assert_eq!(
            (st.resets_at - st.error_timestamp),
            chrono::Duration::minutes(300)
        );
        assert_eq!(
            st.limit_type,
            crate::rate_limit_parser::RateLimitType::Unknown
        );
    }

    // ── scan-integration gating: codex_rollout_rate_limit ───────────────────
    //
    // Synthetic rollout event streams (the same event_msg shape the scanner
    // parses) exercise the three gates together: Fleet-owned + cut-off + reached.

    fn tc_reached(reached: Option<&str>) -> serde_json::Value {
        // A token_count event whose rate_limits reports (or not) a reached window.
        let rl = if let Some(r) = reached {
            json!({
                "secondary": {"used_percent": 100.0, "window_minutes": 300, "resets_at": 1_900_000_000_i64},
                "rate_limit_reached_type": r
            })
        } else {
            json!({
                "secondary": {"used_percent": 20.0, "window_minutes": 300, "resets_at": 1_900_000_000_i64},
                "rate_limit_reached_type": null
            })
        };
        json!({"type":"event_msg","payload":{"type":"token_count","rate_limits": rl}})
    }
    fn ev(pt: &str) -> serde_json::Value {
        json!({"type":"event_msg","payload":{"type": pt}})
    }

    #[test]
    fn last_turn_incomplete_detects_cutoff_vs_clean() {
        // turn_started with no completion → cut off.
        assert!(codex_last_turn_incomplete(&[
            ev("turn_started"),
            tc_reached(Some("secondary"))
        ]));
        // ...but a clean turn_complete after → not cut off.
        assert!(!codex_last_turn_incomplete(&[
            ev("turn_started"),
            ev("turn_complete")
        ]));
        // turn_aborted → cut off.
        assert!(codex_last_turn_incomplete(&[ev("turn_aborted")]));
    }

    #[test]
    fn rollout_rate_limit_fires_for_fleet_owned_cutoff_reached() {
        // Fleet-owned + last turn cut off + secondary window reached → Some.
        let parsed = vec![ev("turn_started"), tc_reached(Some("secondary"))];
        let st = codex_rollout_rate_limit(&parsed, Some("fleet"), chrono::Utc::now())
            .expect("fleet-owned cut-off reached → Some");
        assert_eq!(st.resets_at.timestamp(), 1_900_000_000);
    }

    #[test]
    fn rollout_rate_limit_skips_non_fleet_session() {
        // Same signals but a non-Fleet session (interactive user) → never
        // auto-resumed, so no RateLimited state.
        let parsed = vec![ev("turn_started"), tc_reached(Some("secondary"))];
        assert!(codex_rollout_rate_limit(&parsed, Some("vscode"), chrono::Utc::now()).is_none());
        assert!(codex_rollout_rate_limit(&parsed, None, chrono::Utc::now()).is_none());
    }

    #[test]
    fn rollout_rate_limit_skips_cleanly_completed_session() {
        // Fleet-owned + reached, but the turn COMPLETED cleanly afterwards → the
        // session finished, not cut off → not a resume candidate.
        let parsed = vec![tc_reached(Some("secondary")), ev("turn_complete")];
        assert!(codex_rollout_rate_limit(&parsed, Some("fleet"), chrono::Utc::now()).is_none());
    }

    #[test]
    fn rollout_rate_limit_skips_when_not_reached() {
        // Fleet-owned + cut off, but no window reached → nothing to resume for.
        let parsed = vec![ev("turn_started"), tc_reached(None)];
        assert!(codex_rollout_rate_limit(&parsed, Some("fleet"), chrono::Utc::now()).is_none());
        // last_rollout_rate_limits still finds the (non-reached) snapshot.
        assert!(last_rollout_rate_limits(&parsed).is_some());
    }

    #[test]
    fn rollout_rate_limit_primary_reached_uses_window_minutes() {
        // Weekly (primary, 10080-min) reached — proves the rollout's
        // `window_minutes` key (not the app-server `windowDurationMins`) is read.
        let rl = json!({
            "primary": {"used_percent": 100.0, "window_minutes": 10080, "resets_at": 1_784_636_186_i64},
            "rate_limit_reached_type": "primary"
        });
        let st = codex_rate_limit_state_from_rollout(&rl, chrono::Utc::now()).unwrap();
        assert_eq!(st.resets_at.timestamp(), 1_784_636_186);
        assert_eq!(
            (st.resets_at - st.error_timestamp),
            chrono::Duration::minutes(10080),
            "window_minutes must map to the window duration"
        );
    }

    // ── out-of-credits (account exhausted, no reset time) ───────────────────

    /// The real payload, copied verbatim from a rollout on 2026-09-04: the
    /// failure rides on `task_complete`'s `error` field, NOT on a `token_count`
    /// rate-limit window, and carries `codex_error_info: usage_limit_exceeded`.
    fn tc_out_of_credits() -> serde_json::Value {
        json!({
            "type": "event_msg",
            "payload": {
                "type": "task_complete",
                "last_agent_message": null,
                "error": {
                    "message": "Your workspace is out of credits. Ask your workspace owner to refill in order to continue.",
                    "codex_error_info": "usage_limit_exceeded"
                }
            }
        })
    }

    #[test]
    fn out_of_credits_detected_from_real_task_complete_error() {
        let parsed = vec![ev("turn_started"), tc_out_of_credits()];
        assert_eq!(
            codex_out_of_credits(&parsed).as_deref(),
            Some(
                "Your workspace is out of credits. Ask your workspace owner to refill in order to continue."
            )
        );
    }

    #[test]
    fn out_of_credits_cleared_once_a_later_turn_runs() {
        // The user refilled and resumed: a newer turn start (and, later, a clean
        // completion) means the account-exhausted state is history — the chip
        // must not stay pinned to the card forever.
        assert!(codex_out_of_credits(&[tc_out_of_credits(), ev("turn_started")]).is_none());
        assert!(codex_out_of_credits(&[
            tc_out_of_credits(),
            ev("turn_started"),
            ev("task_complete")
        ])
        .is_none());
    }

    #[test]
    fn out_of_credits_ignores_other_error_kinds() {
        // The other `codex_error_info` values seen in real rollouts — none of
        // them is a refill-and-continue failure, so none may light the chip.
        for info in ["unauthorized", "server_overloaded", "other"] {
            let ev = json!({
                "type": "event_msg",
                "payload": {
                    "type": "task_complete",
                    "error": {"message": "nope", "codex_error_info": info}
                }
            });
            assert!(
                codex_out_of_credits(&[ev]).is_none(),
                "codex_error_info={info} must not be read as out-of-credits"
            );
        }
    }

    #[test]
    fn out_of_credits_none_for_healthy_and_window_limited_sessions() {
        // A clean session, and a genuinely window-rate-limited one (which owns
        // the RateLimited status + auto-resume path instead) — both `None`.
        assert!(codex_out_of_credits(&[ev("turn_started"), ev("task_complete")]).is_none());
        assert!(
            codex_out_of_credits(&[ev("turn_started"), tc_reached(Some("secondary"))]).is_none()
        );
    }

    #[test]
    fn out_of_credits_survives_a_standalone_error_event() {
        // Same discriminator delivered as a standalone `error` event rather than
        // on the turn boundary — treated identically.
        let e = json!({
            "type": "event_msg",
            "payload": {
                "type": "error",
                "error": {"message": "out of credits", "codex_error_info": "usage_limit_exceeded"}
            }
        });
        assert_eq!(
            codex_out_of_credits(&[e]).as_deref(),
            Some("out of credits")
        );
    }

    /// The whole point of the field is that it reaches a `SessionInfo`, and the
    /// codex scanner has TWO builders — the SQLite thread row (primary) and the
    /// filesystem fallback. A detector wired into only one is invisible on
    /// whichever path the session happens to take, so both are pinned here with
    /// the same real rollout bytes.
    #[test]
    fn out_of_credits_reaches_session_info_on_both_builder_paths() {
        use std::io::Write as _;
        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;
        let mut f = tempfile::NamedTempFile::new().unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-09-04T06:42:55.000Z","type":"session_meta","payload":{{"id":"t-dry-account","cwd":"/tmp","originator":"fleet","source":"exec"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-09-04T06:42:56.000Z","type":"event_msg","payload":{{"type":"task_started"}}}}"#
        )
        .unwrap();
        writeln!(
            f,
            r#"{{"timestamp":"2026-09-04T07:02:01.794Z","type":"event_msg","payload":{{"type":"task_complete","last_agent_message":null,"error":{{"message":"Your workspace is out of credits. Ask your workspace owner to refill in order to continue.","codex_error_info":"usage_limit_exceeded"}}}}}}"#
        )
        .unwrap();
        f.flush().unwrap();

        // Filesystem fallback path.
        let info = parse_codex_session(f.path()).expect("rollout must parse");
        assert!(
            info.out_of_credits
                .as_deref()
                .is_some_and(|m| m.contains("out of credits")),
            "fs path lost the out-of-credits message: {:?}",
            info.out_of_credits
        );
        // And it must NOT be dressed up as a rate limit: there is no reset time,
        // so auto-resume must never pick it up.
        assert_ne!(info.status, S::RateLimited);
        assert!(info.rate_limit.is_none());

        // SQLite thread path — fresh enough (updated_at = now) that it reads the
        // rollout rather than trusting metadata alone.
        let thread = SqliteThread {
            id: "t-dry-account".to_string(),
            rollout_path: f.path().to_string_lossy().into_owned(),
            created_at: now_secs - 1200,
            updated_at: now_secs,
            source: "exec".to_string(),
            cwd: "/tmp".to_string(),
            title: String::new(),
            model: Some("gpt-5.6-sol".to_string()),
            reasoning_effort: Some("medium".to_string()),
            tokens_used: 0,
            agent_nickname: None,
            agent_role: None,
            archived: false,
            first_user_message: "hi".to_string(),
        };
        let info = build_session_from_sqlite(&thread).expect("should build a SessionInfo");
        assert!(
            info.out_of_credits
                .as_deref()
                .is_some_and(|m| m.contains("out of credits")),
            "sqlite path lost the out-of-credits message: {:?}",
            info.out_of_credits
        );
        assert_ne!(info.status, S::RateLimited);
    }

    #[test]
    fn compute_token_stats_supports_new_token_count_shape() {
        let lines = vec![
            json!({
                "timestamp": "2026-03-27T08:23:14.000Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": { "output_tokens": 779, "reasoning_output_tokens": 120 },
                        "last_token_usage": { "output_tokens": 428 }
                    }
                }
            }),
            json!({
                "timestamp": "2026-03-27T08:23:16.000Z",
                "type": "event_msg",
                "payload": {
                    "type": "token_count",
                    "info": {
                        "total_token_usage": { "output_tokens": 815, "reasoning_output_tokens": 175 },
                        "last_token_usage": { "output_tokens": 36 }
                    }
                }
            }),
        ];

        let stats = compute_token_stats(&lines, Some("gpt-5.6-sol"));
        assert_eq!(stats.total_output_tokens, 815);
        assert_eq!(stats.reasoning_output_tokens, 175);
    }

    #[test]
    fn compute_token_stats_supports_legacy_token_count_shape() {
        let lines = vec![json!({
            "timestamp": "2026-03-27T08:23:14.432Z",
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "output_tokens": 123
                }
            }
        })];

        let stats = compute_token_stats(&lines, Some("gpt-5.6-sol"));
        assert_eq!(stats.total_output_tokens, 123);
    }

    #[test]
    fn extract_context_percent_prefers_precise_window_from_token_count() {
        // No `last_token_usage` here, so it falls back to `total_token_usage`.
        // `input_tokens` already includes the 1000 cached tokens, so occupancy
        // is 1500/3000, NOT (1500+1000)/3000 — cached must not be added.
        let lines = vec![json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 1500,
                        "cached_input_tokens": 1000
                    },
                    "model_context_window": 3000
                }
            }
        })];

        let pct = extract_context_percent(&lines, Some("gpt-5.4"));
        assert_eq!(pct, Some(0.5));
    }

    #[test]
    fn context_percent_uses_last_turn_not_cumulative_total() {
        // Real on-disk shape from a long gpt-5.6-sol session. Codex's
        // `total_token_usage` is CUMULATIVE across every turn (each turn resends
        // the whole prompt, so its input sums without bound — here 1.5M against
        // a 258K window), while `last_token_usage` is the current window
        // occupancy (92K). Using the cumulative total pinned the card to
        // ctx 100%. Also: for OpenAI/Codex models `input_tokens` already
        // includes the cached subset, so summing them double-counts.
        let lines = vec![json!({
            "type": "event_msg",
            "payload": {
                "type": "token_count",
                "info": {
                    "model_context_window": 258_400,
                    "total_token_usage": {
                        "input_tokens": 1_549_616,
                        "cached_input_tokens": 1_454_080,
                        "output_tokens": 6192
                    },
                    "last_token_usage": {
                        "input_tokens": 92_304,
                        "cached_input_tokens": 90_880,
                        "output_tokens": 393
                    }
                }
            }
        })];

        let pct = extract_context_percent(&lines, Some("gpt-5.6-sol")).unwrap();
        // 92_304 / 258_400 ≈ 0.357 — must not be clamped to 1.0, and must not
        // add cached on top (that would give 183_184 / 258_400 ≈ 0.709).
        assert!(
            (pct - 92_304.0 / 258_400.0).abs() < 1e-9,
            "expected last-turn occupancy, got {pct}"
        );
    }
}

/// Simple status from file age when we can't read the rollout file.
fn determine_status_from_age(age_secs: f64) -> SessionStatus {
    if age_secs < 8.0 {
        SessionStatus::Active
    } else if age_secs < 300.0 {
        SessionStatus::WaitingInput
    } else {
        SessionStatus::Idle
    }
}

/// Is the Codex process Fleet last spawned for `thread_id` still running? The
/// launch note's pid and start time answer it (see
/// [`crate::launch_spec::LaunchSpec::live_pid`]) — including for a fresh
/// `codex exec` whose thread id is in no argv yet.
fn codex_proc_alive(thread_id: &str) -> bool {
    crate::launch_spec::live_pid(thread_id).is_some()
}

/// Codex processes whose argv names their thread (`resume <id>`), keyed by
/// thread id. Only the one-off launch-note backfill scans for these.
pub(crate) fn running_thread_pids() -> std::collections::HashMap<String, u32> {
    scan_codex_processes()
        .into_iter()
        .filter_map(|p| Some((p.thread_id?, p.pid)))
        .collect()
}

/// The Fleet-spawned Codex process for `thread_id`, if it is still live.
pub fn codex_session_pid(thread_id: &str) -> Option<u32> {
    crate::launch_spec::live_pid(thread_id)
}

/// [`codex_session_pid`] for many threads. Only the live ones are returned.
pub fn codex_session_pids<'a>(
    thread_ids: impl IntoIterator<Item = &'a str>,
) -> std::collections::HashMap<String, u32> {
    thread_ids
        .into_iter()
        .filter_map(|id| codex_session_pid(id).map(|pid| (id.to_string(), pid)))
        .collect()
}

/// A fresh liveness check for one Codex thread: scans the live Codex process set
/// and applies [`codex_proc_alive`]. Used as the drain gate's belt-and-braces —
/// the `SessionInfo.proc_alive` snapshot the gate is handed can lag a turn that
/// started since the scan, so this re-checks against the current process table.
pub fn codex_session_alive(thread_id: &str) -> bool {
    codex_session_pid(thread_id).is_some()
}

/// Reconcile a stale `proc_alive == true` on Codex sessions against a live
/// process set. Split from [`refresh_dead_codex_liveness`] so tests can inject a
/// synthetic process slice instead of scanning the real table. Returns true iff
/// any session was clamped.
fn reconcile_codex_liveness(
    sessions: &mut [crate::session::SessionInfo],
    alive: &dyn Fn(&str) -> bool,
) -> bool {
    let mut changed = false;
    for s in sessions.iter_mut() {
        if s.agent_source != crate::codex_launch::FLEET_AGENT_SOURCE_CODEX || !s.proc_alive {
            continue;
        }
        // Only clamp sessions whose process is genuinely gone; a still-running
        // turn (argv thread match or a live spawn-pid note) is left untouched.
        if alive(&s.id) {
            continue;
        }
        s.proc_alive = false;
        // Same pairing as the two build paths: the speed frozen in the dead
        // turn's 300s window goes out with the in-flight status.
        if dead_turn_silences_rates(&s.status, false) {
            s.token_speed = 0.0;
            s.agent_token_speed = 0.0;
            s.cost_speed_usd_per_min = 0.0;
        }
        s.status = clamp_dead_session_status(s.status.clone(), false);
        changed = true;
    }
    changed
}

/// Heal Codex sessions whose cached snapshot still reads `proc_alive == true`
/// but whose process has actually exited.
///
/// A Codex turn that dies mid-flight (killed / crashed, no `task_complete` /
/// `turn_complete` event) stops writing its rollout. The desktop rebuilds a
/// Codex session's `proc_alive` only when the fs-watcher sees a write to that
/// rollout, so a silent death produces no event and `proc_alive` stays frozen
/// `true`. That jams two gates: the "Session running" UI (red stop button) and the
/// pending-message drain (`pending_message::is_drainable` short-circuits on the
/// stale flag before the fresh liveness recheck can run). Called off the
/// periodic ticker — which fires regardless of file writes — this recomputes
/// liveness against the live process table and clamps the dead ones so both
/// gates unstick. Returns true iff any session changed (caller should re-emit).
pub fn refresh_dead_codex_liveness(sessions: &mut [crate::session::SessionInfo]) -> bool {
    // Cheap early-out: scan the process table only when there is a Codex
    // session actually flagged live to reconcile.
    if !sessions
        .iter()
        .any(|s| s.agent_source == crate::codex_launch::FLEET_AGENT_SOURCE_CODEX && s.proc_alive)
    {
        return false;
    }
    reconcile_codex_liveness(sessions, &codex_proc_alive)
}

// ── Stall watchdog: alive-but-hung Codex turns ───────────────────────────────

/// Rollout silence (seconds) past which a live `codex exec` turn is judged
/// stalled. codex's streaming model request has NO timeout in the
/// request-header phase (verified rust-v0.144.5: streaming `responses`
/// requests default `timeout: None`; only the stream body gets the 300s idle
/// timeout, and `ModelProviderInfo` exposes no knob for the header phase), so
/// a proxy that silently drops a connection strands the process forever:
/// alive, all threads parked, rollout silent. `codex exec` runs exactly one
/// turn per process, so a live process plus a long-silent rollout means the
/// turn is stuck — unless it is legitimately blocked on a human (see
/// [`session_has_pending_decision`]).
///
/// The threshold sits above codex's own 300s stream-idle timeout plus retry
/// backoff so every self-recovery path gets to run first. Healthy long
/// commands never trip it: wait/exec yields are clamped to 30s
/// (`MAX_YIELD_TIME_MS` in codex), so a working turn writes its rollout every
/// ≲30s, and a long thinking block is bounded by the stream idle timeout.
pub const CODEX_STALL_SILENCE_SECS: u64 = 600;

/// Marker prefix for the watchdog's queued resume note, used to keep the note
/// idempotent across repeated fires.
pub const CODEX_STALL_NOTE_PREFIX: &str = "[Fleet stall watchdog]";

/// A live Codex turn the watchdog judged stalled.
#[derive(Debug, Clone)]
pub struct StalledCodexTurn {
    pub session_id: String,
    pub workspace_path: String,
    pub pid: u32,
    pub silence_secs: u64,
}

/// Pure stall predicate, split out for unit tests. `last_write` is the last
/// observable progress mark: rollout mtime floored by the spawn-note time (a
/// freshly resumed turn may take a while before its first rollout write, and
/// the rollout mtime alone would count that pre-spawn stretch as silence).
/// Returns the silence in seconds when it crosses the threshold.
fn evaluate_codex_stall(
    pid: Option<u32>,
    last_write: Option<SystemTime>,
    now: SystemTime,
) -> Option<(u32, u64)> {
    let pid = pid?;
    // No observable timestamp at all → cannot judge silence; stay hands-off.
    let last = last_write?;
    let silence = now.duration_since(last).unwrap_or_default().as_secs();
    (silence >= CODEX_STALL_SILENCE_SECS).then_some((pid, silence))
}

/// True when any decision-panel channel holds an unanswered request for this
/// session. A turn blocked on `fleet__ask` / guard / elicitation / plan
/// approval / permission prompt writes nothing to its rollout (the Begin
/// events are transient in codex's rollout persistence policy), so from the
/// outside it looks exactly like a stall — these must be exempted or the
/// watchdog would interrupt sessions waiting on the user. Parked cards are
/// deliberately NOT counted: parking means the blocking producer already
/// timed out and returned, so the turn is no longer waiting on that card.
pub fn session_has_pending_decision(session_id: &str) -> bool {
    session_has_unpreemptible_decision(session_id) || session_has_pending_fleet_ask(session_id)
}

/// True when an unanswered `fleet__ask` or `fleet__render_a2ui` card belongs to
/// this session — whether its producer is still polling it or it stepped aside
/// for a message (see [`crate::ask_preempt`]).
pub fn session_has_pending_fleet_ask(session_id: &str) -> bool {
    let ask = crate::mcp_ipc::list_pending_requests()
        .iter()
        .filter_map(|id| crate::mcp_ipc::read_request(id))
        .any(|r| r.session_id == session_id);
    ask || crate::mcp_a2ui_ipc::list_pending_requests()
        .iter()
        .filter_map(|id| crate::mcp_a2ui_ipc::read_request(id))
        .any(|r| r.session_id == session_id)
}

/// [`session_has_pending_decision`] minus the step-aside cards (`fleet__ask`,
/// `fleet__render_a2ui`): the channels whose blocked tool call cannot step
/// aside for an injected message (guard, elicitation, plan approval,
/// permission prompt).
pub fn session_has_unpreemptible_decision(session_id: &str) -> bool {
    let guard = crate::guard::list_pending_requests()
        .iter()
        .filter_map(|id| crate::guard::read_request(id))
        .any(|r| r.session_id == session_id);
    if guard {
        return true;
    }
    let elicitation = crate::elicitation::list_pending_requests()
        .iter()
        .filter_map(|id| crate::elicitation::read_request(id))
        .any(|r| r.session_id == session_id);
    if elicitation {
        return true;
    }
    let plan = crate::plan_approval::list_pending_requests()
        .iter()
        .filter_map(|id| crate::plan_approval::read_request(id))
        .any(|r| r.session_id == session_id);
    if plan {
        return true;
    }
    crate::permission_prompt_ipc::list_pending_requests()
        .iter()
        .filter_map(|id| crate::permission_prompt_ipc::read_request(id))
        .any(|r| r.session_id == session_id)
}

/// Detect stalled live Codex turns among `sessions`. Cheap checks (fresh
/// process table, rollout mtime) run first; the pending-decision exemption —
/// six directory listings — is consulted only for sessions already past the
/// silence threshold, which is rare.
pub fn detect_stalled_codex_turns(
    sessions: &[crate::session::SessionInfo],
) -> Vec<StalledCodexTurn> {
    let codex: Vec<&crate::session::SessionInfo> = sessions
        .iter()
        .filter(|s| s.agent_source == crate::codex_launch::FLEET_AGENT_SOURCE_CODEX)
        .collect();
    if codex.is_empty() {
        return Vec::new();
    }
    let now = SystemTime::now();
    let mut out = Vec::new();
    for s in codex {
        // Fresh liveness — the snapshot's proc_alive can lag in both directions.
        let pid = codex_session_pid(&s.id);
        if pid.is_none() {
            continue;
        }
        let mtime = resolve_uri(&s.jsonl_path)
            .and_then(|p| fs::metadata(p).ok())
            .and_then(|m| m.modified().ok());
        let spawn_at = crate::launch_spec::get(&s.id)
            .and_then(|spec| spec.last_spawn_at_ms)
            .map(|ms| UNIX_EPOCH + Duration::from_millis(ms));
        let last_write = match (mtime, spawn_at) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        let Some((pid, silence_secs)) = evaluate_codex_stall(pid, last_write, now) else {
            continue;
        };
        if session_has_pending_decision(&s.id) {
            continue;
        }
        out.push(StalledCodexTurn {
            session_id: s.id.clone(),
            workspace_path: s.workspace_path.clone(),
            pid,
            silence_secs,
        });
    }
    out
}

fn codex_stall_resume_note(silence_secs: u64) -> String {
    format!(
        "{CODEX_STALL_NOTE_PREFIX} 上一轮模型请求疑似挂死（rollout 静默 {} 分钟，进程仍在但无任何事件），已被自动中断。请核对上一轮已完成的进度并从中断处继续；若工作其实已完成，请补上最终汇报。",
        silence_secs / 60
    )
}

/// Interrupt a stalled turn (SIGINT — codex records `turn_aborted` and exits,
/// keeping the rollout resumable) and queue a continuation note so the
/// standard drain pipeline (`pending_message::maybe_drain`, which re-checks
/// process death itself) restarts the session. The note is queued at most
/// once, and a user-queued follow-up is left untouched — the note is appended
/// alongside it, so both reach the resumed turn in one prompt.
pub fn interrupt_stalled_codex_turn(stall: &StalledCodexTurn) -> Result<(), String> {
    crate::session::interrupt_pid_impl(stall.pid)?;
    let already_noted = crate::pending_message::get(&stall.session_id)
        .map(|q| {
            q.messages
                .iter()
                .any(|m| {
                    crate::live_inject::strip_agent_frame(m)
                        .unwrap_or(m)
                        .starts_with(CODEX_STALL_NOTE_PREFIX)
                })
        })
        .unwrap_or(false);
    if already_noted {
        return Ok(());
    }
    // A Codex session has no injectable socket, so this always takes the queue
    // path; the delivery mode is of no interest to the stall watchdog.
    crate::pending_message::enqueue(
        &stall.session_id,
        &stall.workspace_path,
        &codex_stall_resume_note(stall.silence_secs),
        crate::pending_message::Sender::Agent,
    )
    .map(|_| ())
}

/// How each rollout's last turn ended, keyed by path and stamped with the
/// file's `(mtime, len)` when it was read. An unchanged rollout has an
/// unchanged outcome, so a row past the scan's 10-minute rollout window reuses
/// its verdict instead of re-reading the tail every scan — and keeps it, rather
/// than flipping to "unknown" once the window closes.
type TurnEndCache = HashMap<PathBuf, (SystemTime, u64, Option<crate::session::TurnEnd>)>;
static TURN_END_CACHE: std::sync::LazyLock<std::sync::Mutex<TurnEndCache>> =
    std::sync::LazyLock::new(Default::default);

/// Entries kept before the cache is reset; far above the number of rollouts a
/// 7-day scan visits, it only bounds a long-lived process.
const TURN_END_CACHE_CAP: usize = 4096;

/// `last_turn_end` for the rollout at `path`. `parsed` is the whole rollout
/// when the caller already read it (the active-row path); otherwise a cache
/// miss reads it via [`crate::session_probe::codex_file_verdict`] — the same
/// verdict the sub-task probe reaches.
fn codex_last_turn_end(path: &Path, parsed: Option<&[Value]>) -> Option<crate::session::TurnEnd> {
    let meta = fs::metadata(path).ok()?;
    let key = (meta.modified().ok()?, meta.len());
    if parsed.is_none() {
        if let Some((m, l, end)) = TURN_END_CACHE.lock().ok()?.get(path) {
            if (*m, *l) == key {
                return *end;
            }
        }
    }
    let verdict = match parsed {
        Some(lines) => crate::session_probe::codex_tail_verdict(lines),
        None => crate::session_probe::codex_file_verdict(path),
    };
    let end = crate::session_probe::turn_end_of(&verdict);
    if let Ok(mut cache) = TURN_END_CACHE.lock() {
        if cache.len() >= TURN_END_CACHE_CAP {
            cache.clear();
        }
        cache.insert(path.to_path_buf(), (key.0, key.1, end));
    }
    end
}

/// The session's live pid, precise whenever there is one: it is the process
/// Fleet spawned for exactly this thread.
fn resolve_pid(thread_id: &str) -> (Option<u32>, bool) {
    let pid = crate::launch_spec::live_pid(thread_id);
    (pid, pid.is_some())
}

/// Parse a single rollout file into a SessionInfo (filesystem fallback).
fn parse_codex_session(rollout_path: &Path) -> Option<SessionInfo> {
    let metadata = fs::metadata(rollout_path).ok()?;
    let last_modified = metadata.modified().ok()?;
    let last_activity_ms = last_modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64;
    let created_at_ms = metadata
        .created()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(last_activity_ms);

    let age = SystemTime::now()
        .duration_since(last_modified)
        .unwrap_or(Duration::from_secs(3600));

    // Skip sessions older than 7 days.
    if age > crate::agent_source::SCAN_MAX_AGE {
        return None;
    }

    let content = read_session_content(rollout_path).ok()?;
    let all_lines: Vec<&str> = content.lines().collect();

    // Parse all lines into JSON values.
    let all_parsed: Vec<Value> = all_lines
        .iter()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();

    // Use last N lines for status detection.
    let last_n_start = all_parsed.len().saturating_sub(100);
    let last_n = &all_parsed[last_n_start..];

    // Extract session metadata from the first session_meta line.
    let meta = extract_session_meta(&all_parsed);

    let session_id = meta
        .and_then(|m| m.get("id").and_then(|id| id.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| {
            // Fallback: derive ID from filename.
            rollout_path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("unknown")
                .to_string()
                // Strip .jsonl from .jsonl.zst stem
                .strip_suffix(".jsonl")
                .unwrap_or_else(|| {
                    rollout_path
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .unwrap_or("unknown")
                })
                .to_string()
        });

    let workspace_path = meta
        .and_then(|m| m.get("cwd").and_then(|c| c.as_str()))
        .map(|s| s.to_string())
        .unwrap_or_else(|| "codex".to_string());

    // Reuse the shared helper (worktree-stripping + chat-workspace rename),
    // matching the Claude path — see session::workspace_name.
    let workspace_name = crate::session::workspace_name(&workspace_path);

    let agent_nickname = meta
        .and_then(|m| m.get("agent_nickname").and_then(|n| n.as_str()))
        .map(|s| s.to_string());

    // Extract source field for IDE/subagent detection.
    // Source can be a string or JSON object in the rollout meta.
    let source_str = meta
        .and_then(|m| {
            // If source is a string, use it directly.
            // If source is an object, serialize it back for parse_source.
            m.get("source").map(|s| {
                if let Some(str_val) = s.as_str() {
                    str_val.to_string()
                } else {
                    s.to_string()
                }
            })
        })
        .unwrap_or_else(|| "cli".to_string());

    let source_info = parse_source(&source_str);

    // Full parse, not `last_n` — see the SQLite path: a >100-line turn scrolls
    // `task_started` past the tail window and misreads as Idle when silent.
    let status = determine_status(&all_parsed, age.as_secs_f64());
    let last_message_preview = extract_last_text(last_n);
    // Resolved before the stats: the cost rate has to price each turn, so the
    // model has to be known first.
    let model = extract_model(&all_parsed);
    let stats = compute_token_stats(&all_parsed, model.as_deref());
    let (token_speed, total_output_tokens, reasoning_output_tokens) = (
        stats.token_speed,
        stats.total_output_tokens,
        stats.reasoning_output_tokens,
    );
    let cost_speed_usd_per_min = stats.cost_speed_usd_per_min;
    let context_percent = extract_context_percent(&all_parsed, model.as_deref());
    let (codex_cost, total_input_tokens) = codex_cost_and_input(&all_parsed, model.as_deref());

    // Detect thinking/reasoning.
    let has_reasoning = last_n.iter().any(|v| {
        v.get("type").and_then(|t| t.as_str()) == Some("response_item")
            && v.get("payload")
                .and_then(|p| p.get("type"))
                .and_then(|t| t.as_str())
                == Some("reasoning")
    });
    let thinking_level = if has_reasoning {
        Some("thinking".to_string())
    } else {
        None
    };
    // The rollout's own turn_context is the freshest source; the launch note
    // Fleet wrote at spawn covers a rollout too short to carry one yet.
    let effort = extract_effort(&all_parsed).or_else(|| crate::launch_spec::effort_of(&session_id));

    // PID resolution: prefer thread-id match, fall back to workspace path.
    let (pid, pid_precise) = resolve_pid(&session_id);
    let proc_alive = pid.is_some();

    // Prefer source-embedded nickname > rollout meta nickname > the rollout's
    // opening authored prompt. Codex has no semantic title; its SQLite `title`
    // is just the raw first prompt and is only flushed at turn boundaries, so on
    // this filesystem-fallback path (and during an in-flight first turn) we
    // derive the title straight from the rollout's first user prompt — with the
    // leading TASKS.md `<system-reminder>` stripped — instead of leaving the card
    // "(Untitled)".
    let ai_title = source_info
        .agent_nickname
        .or(agent_nickname)
        .or_else(|| extract_first_user_prompt(&all_parsed));

    let agent_type = source_info.agent_role.or_else(|| {
        meta.and_then(|m| m.get("agent_role").and_then(|r| r.as_str()))
            .map(|s| s.to_string())
    });

    // Fleet-ownership marker: rollout `originator` (already in the parsed
    // `session_meta` here, so no extra read). Fleet-launched Codex sessions
    // carry `originator == "fleet"`, recognised by `is_fleet_owned_entrypoint`.
    let entrypoint = meta
        .and_then(|m| m.get("originator").and_then(|o| o.as_str()))
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    // Rate-limit: a Fleet-owned session cut off by the shared account limit is
    // surfaced as RateLimited (with the reset payload) so auto-resume continues
    // it after reset. `codex_rollout_rate_limit` reads the reached window from
    // this session's own rollout — no account→session attribution guessing.
    let rate_limit =
        codex_rollout_rate_limit(&all_parsed, entrypoint.as_deref(), chrono::Utc::now());
    let status = if rate_limit.is_some() {
        crate::session::SessionStatus::RateLimited
    } else {
        status
    };
    // An exhausted account is a different animal: no reset time, so no status
    // change and no auto-resume — just an advisory for the card.
    let out_of_credits = codex_out_of_credits(&all_parsed);
    // Drop the rates for a session that is generating nothing — blocked by the
    // API, or its process gone (see `dead_turn_silences_rates`). Evaluated on
    // the pre-clamp status, and after the rate-limit override above, so both
    // reasons are visible to it.
    let (token_speed, cost_speed_usd_per_min) = if dead_turn_silences_rates(&status, proc_alive) {
        (0.0, 0.0)
    } else {
        (token_speed, cost_speed_usd_per_min)
    };
    // A dead Codex process can't be mid-turn: clamp a stale in-flight status so
    // the composer offers resume (not enqueue) once the turn is over.
    let status = clamp_dead_session_status(status, proc_alive);

    let uri = build_uri(rollout_path)?;

    // Computed before the literal so it reads `session_id` before `id:` moves it.
    let fleet_spawned = crate::launch_spec::was_fleet_spawned(&session_id);

    Some(SessionInfo {
        id: session_id,
        workspace_path,
        workspace_name,
        entrypoint,
        is_subagent: source_info.is_subagent,
        fleet_spawned,
        incognito: false,
        parent_session_id: source_info.parent_thread_id,
        agent_type,
        agent_description: None,
        slug: None,
        ai_title,
        status,
        token_speed,
        agent_token_speed: token_speed,
        total_output_tokens,
        reasoning_output_tokens,
        total_input_tokens,
        total_cost_usd: codex_cost,
        agent_total_cost_usd: codex_cost,
        cost_speed_usd_per_min,
        last_message_preview,
        last_activity_ms,
        agent_last_activity_ms: last_activity_ms,
        running_subagent_count: 0,
        created_at_ms,
        jsonl_path: uri,
        model,
        thinking_level,
        effort,
        pid,
        pid_precise,
        // Definitive liveness for Codex: a live process resuming exactly this
        // thread (see `codex_proc_alive`). `apply_pid_liveness` runs only in the
        // Claude scan path, so Codex stamps its own here.
        proc_alive,
        pending_tool_batch: false,
        awaiting_model: false,
        last_turn_end: codex_last_turn_end(rollout_path, Some(&all_parsed)),
        stuck_tool: None,
        current_tool: None,
        last_skill: None,
        context_percent,
        agent_source: "codex".to_string(),
        last_outcome: None,
        rate_limit,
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
        out_of_credits,
        task_id: None,
        parent_task_id: None,
        task_summary: None,
    })
}

// ── Message normalization ────────────────────────────────────────────────────

/// Lift the human-readable summary comment off a codex "code mode" exec script.
///
/// Rule 7 of the injected AGENTS.md asks the model to make the first line of
/// every exec a `// ...` comment describing what the exec does. We surface that
/// as the card summary. Returns the comment text (sans `//`) of the first
/// non-empty line iff that line is a `//` line comment; otherwise `None`.
/// A leading `// @exec: {...}` pragma (the yield-time line the guidance asks
/// for on blocking calls) is codex's own config, not a summary, so it is
/// skipped and the line after it is the one that counts.
fn exec_note_from_script(script: &str) -> Option<String> {
    let first = script
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .find(|l| !l.strip_prefix("//").is_some_and(|r| r.trim_start().starts_with("@exec:")))?;
    let rest = first.strip_prefix("//")?;
    let note = rest.trim();
    if note.is_empty() {
        None
    } else {
        Some(note.to_string())
    }
}

/// Normalize Codex rollout lines into Claude-Code-compatible message format.
///
/// Codex format: `{"timestamp":"...","type":"<variant>","payload":{...}}`
/// Fleet format: `{"type":"user|assistant","message":{...},"timestamp":"..."}`
/// The human-readable failure reason on a turn-boundary `event_msg`, or `None`
/// when the turn ended cleanly.
///
/// Two shapes in the wild, both verified against real rollouts:
/// - codex ≥ 0.145 folds it into the boundary event:
///   `task_complete { error: { message, codex_error_info } }`
/// - older builds emit a standalone `error { message, codex_error_info }`
///   event and leave `task_complete` bare.
///
/// `error` is also accepted as a plain string, since that costs one line and
/// the field is not part of any documented contract.
fn codex_turn_error_text(payload: &Value) -> Option<String> {
    let from_error_field = payload.get("error").and_then(|e| {
        e.get("message")
            .and_then(|m| m.as_str())
            .or_else(|| e.as_str())
            .map(str::to_owned)
    });
    let text = from_error_field.or_else(|| {
        // Standalone `error` / `stream_error` events carry the text at the top
        // level. Guard on the event type so a future boundary event with an
        // unrelated `message` field never renders as a failure.
        matches!(
            payload.get("type").and_then(|t| t.as_str()),
            Some("error") | Some("stream_error")
        )
        .then(|| {
            payload
                .get("message")
                .and_then(|m| m.as_str())
                .map(str::to_owned)
        })
        .flatten()
    })?;
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// Codex spawns a subagent by FORKING the parent thread, and the fork's rollout
/// opens with a **verbatim replay of the parent conversation**: its own
/// `session_meta` (carrying `forked_from_id`), then the parent's `session_meta`,
/// then every parent turn re-serialized with the fork's creation timestamp. On
/// a real file (`kid-english`, 2026-09-13) that was rows 0–78 of 90 — so a
/// reader that renders the file from the top shows the parent's whole
/// conversation and the subagent's own 11 rows scroll off the bottom. That is
/// the "viewing a subagent still shows the parent session" bug, and it hit every client at once because
/// nothing in Fleet trimmed the prefix.
///
/// The fork's own timeline starts at the `thread_settings_applied` event
/// stamped with its **own** thread id (Codex writes it right after the replay,
/// immediately following the `<multi_agent_role>` briefing). This returns the
/// index of that row, or `None` when the window holds no boundary — older
/// rollouts (cli 0.116, 2026-03) have neither marker, and there we keep the
/// replay rather than guess a cut point and silently eat real content.
fn fork_replay_boundary(lines: &[Value], own_thread_id: &str) -> Option<usize> {
    lines.iter().position(|line| {
        let payload = line.get("payload");
        let is_settings = payload.and_then(|p| p.get("type")).and_then(|t| t.as_str())
            == Some("thread_settings_applied");
        is_settings
            && payload
                .and_then(|p| p.get("thread_id"))
                .and_then(|t| t.as_str())
                == Some(own_thread_id)
    })
}

/// The fork marker from a rollout's first `session_meta`: `Some(own_thread_id)`
/// when this file is a fork of another thread (a Codex subagent), `None` for an
/// ordinary rollout. Callers pass the id to [`fork_replay_boundary`].
fn forked_thread_id(meta: &Value) -> Option<String> {
    meta.get("forked_from_id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())?;
    meta.get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// Drop the replayed-parent prefix from a fork's raw rollout lines (no-op for a
/// non-fork or when the boundary marker is absent). `meta` is the file's first
/// `session_meta` payload; it is read separately because a tail window does not
/// contain line 1.
fn trim_forked_replay(lines: Vec<Value>, meta: Option<&Value>) -> Vec<Value> {
    let Some(own) = meta.and_then(forked_thread_id) else {
        return lines;
    };
    match fork_replay_boundary(&lines, &own) {
        Some(cut) => lines[cut..].to_vec(),
        None => lines,
    }
}

fn normalize_messages(lines: Vec<Value>) -> Vec<Value> {
    // Codex persists every finalized assistant turn TWICE in the rollout:
    //   - as an `event_msg/agent_message` (the UI event-timeline mirror), and
    //   - as a `response_item/message` with role=assistant (the canonical
    //     model-history item — the only copy Codex's own `reconstruct_history_
    //     from_rollout` replays; the event copy is ignored there).
    // Rendering both yields two identical replies, so we suppress the
    // `agent_message` event whenever its text also exists as a response_item
    // assistant message. The event is kept only when no matching response_item
    // is present (e.g. an interrupted or not-yet-persisted turn), so an
    // in-flight reply is never dropped.
    let response_item_assistant_texts: std::collections::HashSet<String> = lines
        .iter()
        .filter_map(|line| {
            if line.get("type").and_then(|t| t.as_str()) != Some("response_item") {
                return None;
            }
            let payload = line.get("payload")?;
            if payload.get("type").and_then(|t| t.as_str()) != Some("message") {
                return None;
            }
            let role = payload
                .get("role")
                .and_then(|r| r.as_str())
                .unwrap_or("assistant");
            if role == "user" || role == "developer" {
                return None;
            }
            let text: String = payload
                .get("content")
                .and_then(|c| c.as_array())
                .map(|blocks| {
                    blocks
                        .iter()
                        .filter_map(|b| match b.get("type").and_then(|t| t.as_str()) {
                            Some("output_text") | Some("input_text") => {
                                b.get("text").and_then(|t| t.as_str())
                            }
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join("")
                })
                .unwrap_or_default();
            if text.is_empty() {
                None
            } else {
                Some(text)
            }
        })
        .collect();

    // Codex also persists each genuine user turn twice: first as the
    // canonical response_item/message(role=user), then as an
    // event_msg/user_message mirror. Keep a count rather than a set so a later
    // interrupted turn that happens to repeat an earlier prompt is not lost.
    let mut response_item_user_texts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for line in &lines {
        if line.get("type").and_then(|t| t.as_str()) != Some("response_item") {
            continue;
        }
        let Some(payload) = line.get("payload") else {
            continue;
        };
        if payload.get("type").and_then(|t| t.as_str()) != Some("message")
            || payload.get("role").and_then(|r| r.as_str()) != Some("user")
        {
            continue;
        }
        let text = payload
            .get("content")
            .and_then(|c| c.as_array())
            .map(|blocks| {
                blocks
                    .iter()
                    .filter_map(|b| match b.get("type").and_then(|t| t.as_str()) {
                        Some("input_text") | Some("output_text") => {
                            b.get("text").and_then(|t| t.as_str())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("")
            })
            .unwrap_or_default();
        if !text.is_empty() {
            *response_item_user_texts.entry(text).or_default() += 1;
        }
    }

    let mut messages: Vec<Value> = Vec::new();
    // Indices of assistant replies that turned out to be compaction summaries.
    let mut compact_summaries: Vec<usize> = Vec::new();

    for line in lines {
        let timestamp = line.get("timestamp").cloned().unwrap_or(Value::Null);
        let line_type = line
            .get("type")
            .and_then(|t| t.as_str())
            .unwrap_or_default();
        let payload = match line.get("payload") {
            Some(p) => p,
            None => continue,
        };

        match line_type {
            "event_msg" => {
                let msg_type = payload
                    .get("type")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default();

                match msg_type {
                    "user_message" => {
                        let text = payload
                            .get("message")
                            .and_then(|m| m.as_str())
                            .or_else(|| {
                                // Sometimes message is an object with text_elements
                                payload
                                    .get("text_elements")
                                    .and_then(|t| t.as_array())
                                    .and_then(|arr| arr.first())
                                    .and_then(|e| e.as_str())
                            })
                            .unwrap_or("")
                            .to_string();

                        // The response_item is the canonical history record.
                        // Suppress only one matching event mirror per canonical
                        // copy; unmatched events remain visible for partial or
                        // legacy rollouts.
                        if let Some(remaining) = response_item_user_texts.get_mut(&text) {
                            if *remaining > 0 {
                                *remaining -= 1;
                                continue;
                            }
                        }

                        // Strip Fleet's prepended recent sessions and active
                        // plans; an injection-only turn folds into the meta lane.
                        let stripped = strip_leading_fleet_context(&text);
                        let mut msg = json!({
                            "type": "user",
                            "message": {
                                "role": "user",
                                "content": [{"type": "text", "text": stripped}]
                            },
                            "timestamp": timestamp
                        });
                        if stripped.len() != text.len() && stripped.is_empty() {
                            msg["message"]["content"][0]["text"] = json!(text);
                            msg["isMeta"] = json!(true);
                        }
                        messages.push(msg);
                    }
                    "agent_message" => {
                        let text = payload
                            .get("message")
                            .and_then(|m| m.as_str())
                            .unwrap_or("")
                            .to_string();

                        // Skip the event-mirror copy when the canonical
                        // response_item carries the same text (see the dedup
                        // note at the top of this fn).
                        if !text.is_empty() && !response_item_assistant_texts.contains(&text) {
                            messages.push(json!({
                                "type": "assistant",
                                "message": {
                                    "role": "assistant",
                                    "content": [{"type": "text", "text": text}],
                                    "stop_reason": "end_turn"
                                },
                                "timestamp": timestamp
                            }));
                        }
                    }
                    // Approval requests — show as system-level waiting messages.
                    "exec_approval_request"
                    | "apply_patch_approval_request"
                    | "mcp_approval_request" => {
                        let desc = match msg_type {
                            "exec_approval_request" => {
                                let cmd = payload
                                    .get("command")
                                    .and_then(|c| c.as_array())
                                    .map(|arr| {
                                        arr.iter()
                                            .filter_map(|v| v.as_str())
                                            .collect::<Vec<_>>()
                                            .join(" ")
                                    })
                                    .or_else(|| {
                                        payload
                                            .get("command")
                                            .and_then(|c| c.as_str())
                                            .map(|s| s.to_string())
                                    })
                                    .unwrap_or_default();
                                format!("⏳ Waiting for approval to execute: {cmd}")
                            }
                            "apply_patch_approval_request" => {
                                let path = payload
                                    .get("path")
                                    .and_then(|p| p.as_str())
                                    .unwrap_or("file");
                                format!("⏳ Waiting for approval to patch: {path}")
                            }
                            _ => "⏳ Waiting for approval".to_string(),
                        };
                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{"type": "text", "text": desc}]
                            },
                            "timestamp": timestamp
                        }));
                    }
                    "patch_apply_end" => {
                        // This event is the authoritative nested apply_patch
                        // result in code mode. Rehydrate it as a normal tool
                        // call/result pair so clients render a patch card
                        // instead of assistant prose. Each change carries the
                        // exact unified diff Codex applied.
                        let success = payload
                            .get("success")
                            .and_then(|s| s.as_bool())
                            .unwrap_or(true);
                        let call_id = payload
                            .get("call_id")
                            .and_then(|id| id.as_str())
                            .unwrap_or("codex-apply-patch");
                        let mut changes: Vec<(&str, &Value)> = payload
                            .get("changes")
                            .and_then(|c| c.as_object())
                            .map(|map| {
                                map.iter()
                                    .map(|(path, meta)| (path.as_str(), meta))
                                    .collect()
                            })
                            .unwrap_or_default();
                        changes.sort_by_key(|(path, _)| *path);

                        let mut command = String::from("*** Begin Patch\n");
                        for (path, meta) in changes {
                            let op = match meta.get("type").and_then(|ty| ty.as_str()) {
                                Some("add") => "Add",
                                Some("delete") => "Delete",
                                _ => "Update",
                            };
                            command.push_str(&format!("*** {op} File: {path}\n"));
                            if let Some(move_path) = meta
                                .get("move_path")
                                .and_then(|target| target.as_str())
                                .filter(|target| !target.is_empty())
                            {
                                command.push_str(&format!("*** Move to: {move_path}\n"));
                            }
                            if let Some(diff) = meta
                                .get("unified_diff")
                                .and_then(|diff| diff.as_str())
                                .filter(|diff| !diff.is_empty())
                            {
                                command.push_str(diff);
                                if !diff.ends_with('\n') {
                                    command.push('\n');
                                }
                            }
                        }
                        command.push_str("*** End Patch");

                        let content = if success {
                            payload
                                .get("stdout")
                                .and_then(|text| text.as_str())
                                .filter(|text| !text.trim().is_empty())
                                .unwrap_or("Patch applied successfully")
                        } else {
                            payload
                                .get("stderr")
                                .and_then(|text| text.as_str())
                                .filter(|text| !text.trim().is_empty())
                                .unwrap_or("Patch failed")
                        };

                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": "apply_patch",
                                    "input": { "command": command }
                                }]
                            },
                            "timestamp": timestamp.clone()
                        }));
                        messages.push(json!({
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": content,
                            "is_error": !success,
                            "timestamp": timestamp
                        }));
                    }
                    "mcp_tool_call_end" => {
                        // Code-mode Codex invokes deferred MCP tools from
                        // inside the outer `exec` custom tool. The rollout has
                        // no top-level function_call for that inner invocation;
                        // only this completion event retains its arguments and
                        // result. Rehydrate Fleet decision calls into the same
                        // tool_use/tool_result shape used by Claude so the
                        // conversation keeps the card after it is answered.
                        let invocation = payload.get("invocation");
                        let server = invocation
                            .and_then(|v| v.get("server"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let tool = invocation
                            .and_then(|v| v.get("tool"))
                            .and_then(|v| v.as_str())
                            .unwrap_or_default();
                        let arguments = invocation
                            .and_then(|v| v.get("arguments"))
                            .cloned()
                            .unwrap_or_else(|| json!({}));

                        if server == "fleet"
                            && tool == "fleet__ask"
                            && arguments
                                .get("questions")
                                .and_then(Value::as_array)
                                .is_some()
                        {
                            let call_id = payload
                                .get("call_id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("fleet-ask");
                            messages.push(json!({
                                "type": "assistant",
                                "message": {
                                    "role": "assistant",
                                    "content": [{
                                        "type": "tool_use",
                                        "id": call_id,
                                        "name": "mcp__fleet__fleet__ask",
                                        "input": arguments
                                    }]
                                },
                                "timestamp": timestamp
                            }));

                            let result = payload.get("result");
                            let ok = result.and_then(|v| v.get("Ok"));
                            let content = ok
                                .and_then(|v| v.get("content"))
                                .and_then(Value::as_array)
                                .map(|blocks| {
                                    blocks
                                        .iter()
                                        .filter_map(|block| {
                                            block
                                                .get("text")
                                                .and_then(Value::as_str)
                                                .or_else(|| block.as_str())
                                        })
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                })
                                .or_else(|| {
                                    result.and_then(|v| v.get("Err")).map(|v| {
                                        v.as_str()
                                            .map(str::to_owned)
                                            .unwrap_or_else(|| v.to_string())
                                    })
                                })
                                .unwrap_or_default();
                            let is_error = ok.is_none()
                                || ok
                                    .and_then(|v| v.get("isError"))
                                    .and_then(Value::as_bool)
                                    .unwrap_or(false);

                            messages.push(json!({
                                "type": "tool_result",
                                "tool_use_id": call_id,
                                "content": content,
                                "is_error": is_error,
                                "timestamp": timestamp
                            }));
                        }
                    }
                    // A turn that failed instead of replying. `task_complete`
                    // normally needs no row (the reply is already in the
                    // transcript as a response_item), but when it carries an
                    // `error` the turn produced NOTHING — dropping it left the
                    // transcript ending on the user's prompt, which the
                    // frontend reads as "a turn about to run" and covers with a
                    // spinner that never clears, the failure reason nowhere on
                    // screen. Codex also emits standalone `error` /
                    // `stream_error` events for mid-turn failures; same
                    // treatment. `stop_reason: end_turn` is what tells the
                    // trailing-indicator logic the turn is over.
                    "task_complete" | "turn_complete" | "error" | "stream_error" => {
                        let text = codex_turn_error_text(payload);
                        // A build that reports the same failure both ways (a
                        // standalone `error` event AND the boundary event's
                        // `error` field) would otherwise stack two identical
                        // red rows.
                        let already_shown = |text: &str| {
                            messages.last().is_some_and(|last| {
                                last.get("isTurnError").and_then(Value::as_bool) == Some(true)
                                    && last
                                        .pointer("/message/content/0/text")
                                        .and_then(|t| t.as_str())
                                        == Some(text)
                            })
                        };
                        if let Some(text) = text.filter(|t| !already_shown(t)) {
                            messages.push(json!({
                                "type": "assistant",
                                "isTurnError": true,
                                "message": {
                                    "role": "assistant",
                                    "content": [{"type": "text", "text": text}],
                                    "stop_reason": "end_turn"
                                },
                                "timestamp": timestamp
                            }));
                        }
                    }
                    _ => {
                        // Pass through other event_msg types as system messages.
                    }
                }
            }
            "response_item" => {
                let item_type = payload
                    .get("type")
                    .and_then(|t| t.as_str())
                    .unwrap_or_default();

                match item_type {
                    "message" => {
                        let role = payload
                            .get("role")
                            .and_then(|r| r.as_str())
                            .unwrap_or("assistant");

                        let fleet_type = match role {
                            "user" | "developer" => "user",
                            _ => "assistant",
                        };

                        // Convert content items.
                        let content = payload
                            .get("content")
                            .and_then(|c| c.as_array())
                            .map(|blocks| {
                                blocks
                                    .iter()
                                    .filter_map(|block| {
                                        let bt = block
                                            .get("type")
                                            .and_then(|t| t.as_str())
                                            .unwrap_or_default();
                                        match bt {
                                            "output_text" | "input_text" => {
                                                let text = block
                                                    .get("text")
                                                    .and_then(|t| t.as_str())
                                                    .unwrap_or_default();
                                                Some(json!({"type": "text", "text": text}))
                                            }
                                            _ => None,
                                        }
                                    })
                                    .collect::<Vec<Value>>()
                            })
                            .unwrap_or_default();

                        if !content.is_empty() {
                            let end_turn = payload
                                .get("end_turn")
                                .and_then(|e| e.as_bool())
                                .unwrap_or(false);

                            let mut msg = json!({
                                "type": fleet_type,
                                "message": {
                                    "role": role,
                                    "content": content
                                },
                                "timestamp": timestamp
                            });

                            if end_turn {
                                msg["message"]["stop_reason"] = json!("end_turn");
                            }

                            // Codex injects boilerplate system context as
                            // `role:"developer"` messages (sandbox/permissions
                            // preamble, the `/root` multi-agent collaboration
                            // prompt, `<multi_agent_mode>` guidance). None of it
                            // is user-authored, so tag it `isMeta` — the same
                            // flag Claude Code stamps on harness-injected user
                            // records — and the frontend folds it into a
                            // collapsed, expandable card instead of a full
                            // bubble (see MessageList / SessionDetailView).
                            let text = content
                                .iter()
                                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                                .collect::<Vec<_>>()
                                .join("");
                            // Codex prepends several runtime-boilerplate blocks
                            // (`<recommended_plugins>`, `<environment_context>`,
                            // `<user_instructions>`/`# AGENTS.md instructions`,
                            // `<turn_aborted>`, `<subagent_notification>`) plus
                            // the `developer`-role preamble. None is user-authored,
                            // so fold them into the collapsed meta card — the same
                            // flag Claude Code stamps on harness-injected records.
                            // See `is_injected_codex_context` (shared with the
                            // title/preview fallback so both classify identically).
                            if is_injected_codex_context(role, &text) {
                                msg["isMeta"] = json!(true);
                            }

                            // Fleet prepends recent sessions and active plans
                            // into the prompt. Show only the real user text;
                            // an injection-only message folds as meta.
                            if role == "user" {
                                let stripped = strip_leading_fleet_context(&text);
                                if stripped.len() != text.len() {
                                    if stripped.is_empty() {
                                        msg["isMeta"] = json!(true);
                                    } else {
                                        msg["message"]["content"] =
                                            json!([{ "type": "text", "text": stripped }]);
                                    }
                                }
                            }

                            // Attach ID if present.
                            if let Some(id) = payload.get("id") {
                                msg["message"]["id"] = id.clone();
                            }

                            messages.push(msg);
                        }
                    }
                    "reasoning" => {
                        // Keep every non-empty summary segment. Newer models can
                        // emit several; keeping only the first looked truncated.
                        let summary_text = payload
                            .get("summary")
                            .and_then(|s| s.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                                    .map(str::trim)
                                    .filter(|text| !text.is_empty())
                                    .collect::<Vec<_>>()
                                    .join("\n")
                            })
                            .unwrap_or_default();

                        let block = if summary_text.is_empty() {
                            json!({"type": "redacted_thinking", "reason": "summary_unavailable"})
                        } else {
                            json!({"type": "thinking", "thinking": summary_text})
                        };

                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [block]
                            },
                            "timestamp": timestamp
                        }));
                    }
                    "local_shell_call" => {
                        let action = payload.get("action");
                        let command = action
                            .and_then(|a| a.get("command"))
                            .and_then(|c| c.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str())
                                    .collect::<Vec<_>>()
                                    .join(" ")
                            })
                            .unwrap_or_default();
                        let status_str = payload
                            .get("status")
                            .and_then(|s| s.as_str())
                            .unwrap_or("completed");
                        let output = action
                            .and_then(|a| a.get("output"))
                            .and_then(|o| o.as_str())
                            .unwrap_or_default();
                        let call_id = payload
                            .get("call_id")
                            .and_then(|c| c.as_str())
                            .or_else(|| payload.get("id").and_then(|i| i.as_str()))
                            .unwrap_or("shell");

                        // Emit as tool_use + tool_result pair.
                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": "Bash",
                                    "input": {"command": command}
                                }]
                            },
                            "timestamp": timestamp
                        }));

                        if status_str == "completed" {
                            messages.push(json!({
                                "type": "tool_result",
                                "tool_use_id": call_id,
                                "content": output,
                                "timestamp": timestamp
                            }));
                        }
                    }
                    "function_call" => {
                        let name = payload
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("unknown");
                        let arguments = payload
                            .get("arguments")
                            .and_then(|a| a.as_str())
                            .unwrap_or("{}");
                        let call_id = payload
                            .get("call_id")
                            .and_then(|c| c.as_str())
                            .unwrap_or("fn");

                        // Try to parse arguments as JSON for display.
                        let input: Value =
                            serde_json::from_str(arguments).unwrap_or(json!({"raw": arguments}));

                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": name,
                                    "input": input
                                }]
                            },
                            "timestamp": timestamp
                        }));
                    }
                    "function_call_output" => {
                        let call_id = payload
                            .get("call_id")
                            .and_then(|c| c.as_str())
                            .unwrap_or("fn");
                        let output = payload
                            .get("output")
                            .and_then(|o| {
                                o.get("text")
                                    .and_then(|t| t.as_str())
                                    .or_else(|| o.as_str())
                            })
                            .unwrap_or("");

                        messages.push(json!({
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": output,
                            "timestamp": timestamp
                        }));
                    }
                    "custom_tool_call" => {
                        // Current Codex rollouts record tool invocations here
                        // (name="exec", `input` is a script string) instead of
                        // the older `function_call` / `local_shell_call` shape.
                        // `apply_patch` file edits ride *inside* these exec
                        // calls, so dropping the arm hid every change from the
                        // conversation — the session looked like it did nothing.
                        let name = payload
                            .get("name")
                            .and_then(|n| n.as_str())
                            .unwrap_or("tool");
                        let call_id = payload
                            .get("call_id")
                            .and_then(|c| c.as_str())
                            .or_else(|| payload.get("id").and_then(|i| i.as_str()))
                            .unwrap_or("tool");
                        // `input` is a raw script string; surface it under
                        // `command` so the generic tool card renders it as a
                        // one-liner. Fall back to structured JSON if a future
                        // custom tool ever sends an object.
                        //
                        // codex runs in "code mode": every exec is a JS/TS
                        // script with no per-call description. Rule 7 of the
                        // injected AGENTS.md asks the model to make the first
                        // line a `// ...` comment stating what the exec does;
                        // lift that into `exec_note` so the card can show a
                        // human-readable summary instead of raw code.
                        let input = match payload.get("input") {
                            Some(Value::String(s)) => {
                                let mut obj = json!({ "command": s });
                                if name == "exec" {
                                    if let Some(note) = exec_note_from_script(s) {
                                        obj["exec_note"] = Value::String(note);
                                    }
                                }
                                obj
                            }
                            Some(other) => other.clone(),
                            None => json!({}),
                        };

                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": name,
                                    "input": input
                                }]
                            },
                            "timestamp": timestamp
                        }));
                    }
                    "custom_tool_call_output" => {
                        let call_id = payload
                            .get("call_id")
                            .and_then(|c| c.as_str())
                            .unwrap_or("tool");
                        // `output` is usually an array of {type,text} blocks;
                        // older/simple rollouts use a bare string or {text}.
                        let output = match payload.get("output") {
                            Some(Value::String(s)) => s.clone(),
                            Some(Value::Array(blocks)) => blocks
                                .iter()
                                .filter_map(|b| {
                                    b.get("text")
                                        .and_then(|t| t.as_str())
                                        .or_else(|| b.as_str())
                                })
                                .collect::<Vec<_>>()
                                .join("\n"),
                            Some(obj) => obj
                                .get("text")
                                .and_then(|t| t.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            None => String::new(),
                        };

                        messages.push(json!({
                            "type": "tool_result",
                            "tool_use_id": call_id,
                            "content": output,
                            "timestamp": timestamp
                        }));
                    }
                    "web_search_call" => {
                        let query = payload
                            .get("query")
                            .and_then(|q| q.as_str())
                            .or_else(|| {
                                payload
                                    .get("action")
                                    .and_then(|a| a.get("query"))
                                    .and_then(|q| q.as_str())
                            })
                            .unwrap_or("(web search)");
                        let call_id = payload
                            .get("call_id")
                            .and_then(|c| c.as_str())
                            .or_else(|| payload.get("id").and_then(|i| i.as_str()))
                            .unwrap_or("web_search");
                        let status_str = payload
                            .get("status")
                            .and_then(|s| s.as_str())
                            .unwrap_or("completed");

                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": "WebSearch",
                                    "input": {"query": query}
                                }]
                            },
                            "timestamp": timestamp
                        }));

                        if status_str == "completed" {
                            let output = payload
                                .get("action")
                                .and_then(|a| a.get("output"))
                                .and_then(|o| o.as_str())
                                .unwrap_or("(search completed)");
                            messages.push(json!({
                                "type": "tool_result",
                                "tool_use_id": call_id,
                                "content": output,
                                "timestamp": timestamp
                            }));
                        }
                    }
                    "image_generation_call" => {
                        let prompt = payload
                            .get("action")
                            .and_then(|a| a.get("prompt"))
                            .and_then(|p| p.as_str())
                            .unwrap_or("(image generation)");
                        let call_id = payload
                            .get("call_id")
                            .and_then(|c| c.as_str())
                            .or_else(|| payload.get("id").and_then(|i| i.as_str()))
                            .unwrap_or("image_gen");

                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{
                                    "type": "tool_use",
                                    "id": call_id,
                                    "name": "ImageGeneration",
                                    "input": {"prompt": prompt}
                                }]
                            },
                            "timestamp": timestamp
                        }));
                    }
                    "compaction" => {
                        // Show context compaction as an informational message.
                        messages.push(json!({
                            "type": "assistant",
                            "message": {
                                "role": "assistant",
                                "content": [{"type": "text", "text": "📦 Context compacted"}]
                            },
                            "timestamp": timestamp
                        }));
                    }
                    _ => {
                        // Skip other response_item types (ghost_snapshot, etc.)
                    }
                }
            }
            "compacted" => {
                // Codex auto-compaction. A local compact first has the model
                // write a handoff-style summary as an ordinary assistant reply,
                // then records it (behind a fixed preamble) in `message`; shown
                // as-is it reads like the agent announcing a relay. Retag that
                // reply as the compaction marker; a remote compact (empty
                // `message`, no summary reply) gets a bare marker instead.
                let message = payload
                    .get("message")
                    .and_then(|m| m.as_str())
                    .unwrap_or_default();
                let prev_is_summary = messages.last().is_some_and(|m| {
                    let text = plain_text(m);
                    m.get("type").and_then(|t| t.as_str()) == Some("assistant")
                        && !text.trim().is_empty()
                        && message.contains(text.trim())
                });
                if prev_is_summary {
                    compact_summaries.push(messages.len() - 1);
                } else {
                    let summary = message
                        .split_once(CODEX_COMPACT_PREAMBLE_END)
                        .map_or(message, |(_, s)| s)
                        .trim();
                    messages.push(json!({
                        "type": "user",
                        "isCompactSummary": true,
                        "message": {
                            "role": "user",
                            "content": [{"type": "text", "text": summary}]
                        },
                        "timestamp": timestamp
                    }));
                }
            }
            _ => {
                // Skip session_meta, turn_context, etc.
            }
        }
    }

    messages.iter_mut().for_each(crate::fleet_event::annotate);
    assign_stable_uuids(&mut messages);
    // Retag after the uuids are stamped, so the summary keeps the uuid it had
    // as an assistant reply: the incremental tail may already have shipped it
    // in that form before the `compacted` line landed, and clients dedup on
    // uuid rather than adding a second row.
    for idx in compact_summaries {
        let m = &mut messages[idx];
        m["type"] = json!("user");
        m["isCompactSummary"] = json!(true);
        m["message"]["role"] = json!("user");
        if let Some(obj) = m["message"].as_object_mut() {
            obj.remove("stop_reason");
        }
    }
    messages
}

/// The end of the fixed preamble codex puts in front of the summary in a
/// `compacted` record's `message` (codex-cli 0.159.2).
const CODEX_COMPACT_PREAMBLE_END: &str = "use the information in this summary to assist with your own analysis:";

/// The concatenated `text` blocks of a normalized message.
fn plain_text(m: &Value) -> String {
    m.get("message")
        .and_then(|msg| msg.get("content"))
        .and_then(|c| c.as_array())
        .map(|blocks| {
            blocks
                .iter()
                .filter(|b| b.get("type").and_then(|t| t.as_str()) == Some("text"))
                .filter_map(|b| b.get("text").and_then(|t| t.as_str()))
                .collect::<String>()
        })
        .unwrap_or_default()
}

/// Stamp each normalized Codex message with a stable, position-independent
/// `uuid` derived from its content, so the incremental tail path (which
/// re-normalizes a growing window each poll — see `CodexSource::tail_incremental`)
/// and the initial full tail agree on message identity. Both the mobile
/// `appendUnique` and the desktop message store dedup on `uuid`.
///
/// Why content-derived and *not* timestamp/position-derived: Codex persists
/// every finalized reply twice — first an `event_msg/agent_message` mirror
/// (kept live while the turn is in flight), then the canonical
/// `response_item/message` copy that `normalize_messages` swaps in and suppresses
/// the event for. The two copies carry *different* timestamps and land at
/// different rollout offsets, but normalize to the *same* text. Hashing only
/// `type` + the `message` body (timestamp is a sibling field, excluded) gives
/// both copies the same uuid, so the live→persisted transition dedups on the
/// client instead of rendering the reply twice — the exact double-display this
/// fix exists to avoid. A per-hash occurrence counter disambiguates a turn that
/// genuinely repeats identical text, so those are not collapsed into one.
fn assign_stable_uuids(messages: &mut [Value]) {
    use std::hash::{Hash, Hasher};
    let mut seen: std::collections::HashMap<u64, u32> = std::collections::HashMap::new();
    for m in messages.iter_mut() {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        message_identity(m).hash(&mut h);
        let base = h.finish();
        let occ = seen.entry(base).or_insert(0);
        let uuid = format!("codex-{base:016x}-{occ}");
        *occ += 1;
        if let Some(obj) = m.as_object_mut() {
            obj.insert("uuid".to_string(), json!(uuid));
        }
    }
}

/// A canonical identity string for a normalized message: its `type`, role, and
/// the salient content (visible text, reasoning, tool name/id) — deliberately
/// excluding volatile decorations that differ between the two rollout copies of
/// one reply. The `agent_message` event copy always stamps `stop_reason` and the
/// `response_item` copy only does so when `end_turn` is set; the response_item
/// copy may also carry a `message.id`. Hashing the whole message body would make
/// those two copies diverge, defeating the dedup. So we hash only what makes a
/// message *the same message* to a reader.
fn message_identity(m: &Value) -> String {
    let mut parts: Vec<String> = Vec::new();
    parts.push(
        m.get("type")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string(),
    );
    // tool_result identity lives at the top level, not under `message`.
    if let Some(tid) = m.get("tool_use_id").and_then(Value::as_str) {
        parts.push(format!("tuid={tid}"));
    }
    if let Some(msg) = m.get("message") {
        if let Some(role) = msg.get("role").and_then(Value::as_str) {
            parts.push(format!("role={role}"));
        }
        if let Some(blocks) = msg.get("content").and_then(Value::as_array) {
            for b in blocks {
                let bt = b.get("type").and_then(Value::as_str).unwrap_or("");
                parts.push(format!("b={bt}"));
                for key in ["text", "thinking", "name", "id", "tool_use_id"] {
                    if let Some(v) = b.get(key).and_then(Value::as_str) {
                        parts.push(format!("{key}={v}"));
                    }
                }
                // tool_use input identifies the call beyond its name.
                if let Some(input) = b.get("input") {
                    parts.push(format!("input={input}"));
                }
            }
        } else if let Some(s) = msg.get("content").and_then(Value::as_str) {
            parts.push(format!("content={s}"));
        }
    }
    parts.join("\u{1f}")
}

// ── AgentSource implementation ──────────────────────────────────────────────

impl AgentSource for CodexSource {
    fn name(&self) -> &'static str {
        "codex"
    }

    fn uri_prefix(&self) -> &'static str {
        CODEX_URI_PREFIX
    }

    fn fork_ask(
        &self,
        spec: &crate::agent_source::ForkAskSpec,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<crate::agent_source::ForkAskOutcome, String> {
        crate::codex_explain::codex_fork_ask(spec, on_delta)
    }

    fn is_available(&self) -> bool {
        get_codex_dir().map(|d| d.is_dir()).unwrap_or(false)
    }

    fn scan_sessions(&self) -> Vec<SessionInfo> {
        // Only the threads Fleet started are listed; see `launch_spec::registry`.
        let registry = crate::launch_spec::registry();
        // Try SQLite first (fast path).
        let mut sessions = match self.scan_from_sqlite(&registry) {
            Some(sessions) => sessions,
            // Fallback: filesystem scan.
            None => self.scan_from_filesystem(),
        };
        crate::launch_spec::retain_registered(&mut sessions, &registry);
        drop_internal_threads(sessions)
    }

    fn get_messages(&self, path: &str) -> Result<Vec<Value>, String> {
        let file_path = self
            .resolve_file_path(path)
            .ok_or_else(|| format!("Invalid Codex URI: {path}"))?;

        let content = read_session_content(&file_path)?;

        let parsed: Vec<Value> = content
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect();

        // A subagent's rollout opens with the parent conversation replayed in
        // full; the meta is right here in `parsed[0]` (see `trim_forked_replay`).
        let meta = parsed.first().and_then(|l| l.get("payload")).cloned();
        let parsed = trim_forked_replay(parsed, meta.as_ref());

        Ok(normalize_messages(parsed))
    }

    fn get_messages_tail(&self, path: &str, n: usize) -> Result<Vec<Value>, String> {
        let file_path = self
            .resolve_file_path(path)
            .ok_or_else(|| format!("Invalid Codex URI: {path}"))?;
        let name = file_path
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let is_zst = name.ends_with(".jsonl.zst");

        // Read the last `k` raw rollout lines as parsed JSON. Plain `.jsonl`
        // uses the byte-level reverse-scan tail reader; the zstd variant must be
        // fully decompressed first, then we slice to the last `k` before parsing.
        let read_raw_tail = |k: usize| -> Result<Vec<Value>, String> {
            if is_zst {
                let content = read_zst_file(&file_path)?;
                let lines: Vec<&str> = content.lines().filter(|l| !l.trim().is_empty()).collect();
                let start = lines.len().saturating_sub(k);
                Ok(lines[start..]
                    .iter()
                    .filter_map(|l| serde_json::from_str(l).ok())
                    .collect())
            } else {
                crate::jsonl_tail::read_tail_lines_as_json(&file_path, k).map_err(|e| e.to_string())
            }
        };

        // Codex normalization COLLAPSES many raw rollout lines to zero output
        // (`token_count`, `exec_command_*` events, `session_meta`, and the
        // dedup'd assistant/user event mirrors), so a fixed window of the last
        // `n` raw lines can normalize to far fewer than `n` messages. The
        // frontend infers "whole transcript loaded" from `returned.len() < tail`
        // (honest for Claude, whose tail is 1:1 raw↔message); if we returned a
        // short normalized slice it would wrongly latch `fullyLoaded`, hide the
        // "load earlier" affordance, and strand the opening prompt + early turns
        // above an unreachable window (the "Codex cannot see earlier messages" bug).
        //
        // So grow the raw window until normalization yields at least `n`
        // messages or we've consumed the whole file, then return the last `n`.
        // This mirrors Claude's raw-record tail semantics in normalized space:
        // `len < n` ⟺ the entire file fit ⟺ genuinely fully loaded.
        // A subagent's rollout replays the whole parent conversation before its
        // own first row (see `trim_forked_replay`), so the fork marker lives in
        // line 1 — outside every tail window. Read it once, up front: it is a
        // few hundred bytes, and for a non-fork it just comes back `None`. An
        // archived rollout has no readable line 1 until it is decompressed, so
        // that variant pays one extra `read_zst_file`.
        let meta = if is_zst {
            read_zst_file(&file_path)
                .ok()
                .and_then(|c| session_meta_payload(c.lines().next().unwrap_or_default()))
        } else {
            read_rollout_meta_payload(&file_path)
        };

        let mut k = n.max(1);
        loop {
            let parsed = read_raw_tail(k)?;
            let whole_file = parsed.len() < k;
            let trimmed = trim_forked_replay(parsed, meta.as_ref());
            // Cutting the replay means the window already reaches this
            // subagent's first row: growing `k` can only re-read parent rows we
            // then drop again, so treat it as the start of the transcript.
            let reached_start = whole_file || trimmed.len() < k;
            let messages = normalize_messages(trimmed);
            if messages.len() >= n || reached_start {
                let start = messages.len().saturating_sub(n);
                return Ok(messages[start..].to_vec());
            }
            k = k.saturating_mul(4);
        }
    }

    fn resolve_file_path(&self, path: &str) -> Option<PathBuf> {
        // Clients address Codex sessions by `codex://` URI. The desktop
        // filesystem watcher, however, works in resolved real-path space (the
        // fs event and the stored watch path are the real rollout file), so
        // also accept a bare absolute path here — `tail_incremental` is driven
        // by the watcher on the desktop and by the URI on mobile.
        resolve_uri(path).or_else(|| {
            let p = PathBuf::from(path);
            p.is_absolute().then_some(p)
        })
    }

    /// Codex rollouts are folded (see `normalize_messages`): a reply spans an
    /// `event_msg` mirror plus a canonical `response_item`, and normalization
    /// dedups them using whole-file context. A raw byte slice from `offset` is
    /// therefore not a renderable message — the default byte-offset tail would
    /// hand the clients un-normalized `response_item`/`event_msg` records that
    /// render as nothing (the "sent OK but no reply shows" bug). So on any
    /// growth we re-normalize the last window and return those messages; the
    /// stable per-message `uuid` (see `assign_stable_uuids`) lets the client
    /// dedup the overlap with what it already holds and the live→persisted swap.
    /// `new_offset = size` means "caught up to EOF"; the next poll re-runs only
    /// when the file grows again, so a quiet session costs one `stat`.
    fn tail_incremental(&self, path: &str, offset: u64) -> Result<(Vec<Value>, u64), String> {
        let real = self
            .resolve_file_path(path)
            .ok_or_else(|| format!("Invalid Codex URI: {path}"))?;
        let size = std::fs::metadata(&real).map_err(|e| e.to_string())?.len();
        // No new bytes → nothing to re-render (also the initial "follow from
        // here" call, where the watcher seeds `offset` with the current size).
        if offset >= size {
            return Ok((Vec::new(), size));
        }
        let messages = self.get_messages_tail(path, CODEX_TAIL_FOLLOW_WINDOW)?;
        Ok((messages, size))
    }

    fn watch_strategy(&self) -> WatchStrategy {
        WatchStrategy::Filesystem
    }

    fn watch_paths(&self) -> Vec<PathBuf> {
        get_sessions_dir()
            .into_iter()
            .filter(|d| d.is_dir())
            .collect()
    }

    fn trigger_extensions(&self) -> Vec<&'static str> {
        vec!["zst", "jsonl"]
    }

    fn memory_watch_paths(&self) -> Vec<PathBuf> {
        let Some(home) = get_codex_dir() else {
            return vec![];
        };
        // Watching CODEX_HOME covers both `memories/` Markdown and SQLite's
        // WAL/SHM updates without requiring the database files to pre-exist.
        vec![home]
    }

    fn list_memories(&self) -> Vec<crate::memory::WorkspaceMemory> {
        crate::memory::scan_codex_memories()
    }

    fn get_memory_content(&self, path: &str) -> Result<String, String> {
        crate::memory::read_memory_file(path)
    }

    fn kill_pid(&self, pid: u32) -> Result<(), String> {
        crate::session::kill_pid_impl(pid)
    }

    fn fetch_account(&self) -> Result<Value, String> {
        Err(
            "Codex does not have a separate account endpoint; plan info is included in usage"
                .into(),
        )
    }

    fn fetch_usage(&self) -> Result<Value, String> {
        let info = fetch_codex_usage_blocking()?;
        serde_json::to_value(&info).map_err(|e| e.to_string())
    }

    fn usage_summary(&self) -> Option<SourceUsageSummary> {
        let info = fetch_codex_usage_blocking().ok()?;
        let val = serde_json::to_value(&info).ok()?;
        Some(SourceUsageSummary::from_codex(&val))
    }

    fn spawn(
        &self,
        spec: &crate::agent_source::SpawnSpec,
    ) -> Result<crate::session_launch::SpawnSessionResponse, String> {
        // Codex mints its own thread id (no --session-id) and has no entrypoint
        // env; session_id/entrypoint on the spec are ignored here. The
        // permission_mode → sandbox/approval mapping is a later milestone.
        let continues = crate::codex_launch::continuation();
        crate::codex_launch::spawn_new_codex_session(
            &spec.workspace_path,
            &spec.prompt,
            spec.model.as_deref(),
            spec.effort.as_deref(),
            &spec.images,
            &crate::prd_tasks::FreshSession {
                spawned_by: spec.spawned_by.as_deref(),
                preset_type: crate::codex_launch::split_preset(),
                continues: continues.as_deref(),
            },
        )
    }

    fn resume(
        &self,
        spec: &crate::agent_source::ResumeSpec,
        on_exit: Box<dyn FnOnce(bool) + Send>,
    ) -> Result<(), String> {
        // permission_mode is Claude's --permission-mode; Codex's sandbox/approval
        // mapping is a later milestone, so it's ignored here.
        crate::codex_launch::resume_codex_session(
            &spec.session_id,
            &spec.workspace_path,
            &spec.prompt,
            spec.model.as_deref(),
            spec.effort.as_deref(),
            &spec.images,
            on_exit,
        )
    }
}

// ── Codex usage via app-server protocol ──────────────────────────────────────

/// Rate-limit window from the Codex app-server `account/rateLimits/read` response.
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexRateLimitWindow {
    pub used_percent: i32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub window_duration_mins: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resets_at: Option<i64>,
}

/// One independently-metered Codex quota, carrying the provider's display
/// metadata and both windows. The legacy top-level pair remains on
/// [`CodexUsageItem`] as the canonical quota projection.
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexRateLimitBucket {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub normal_model_slug: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<CodexRateLimitWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secondary: Option<CodexRateLimitWindow>,
}

/// Credits snapshot from Codex.
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexCreditsSnapshot {
    pub has_credits: bool,
    pub unlimited: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub balance: Option<String>,
}

/// Full rate-limit snapshot returned to the frontend.
#[derive(serde::Serialize, serde::Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
pub struct CodexUsageItem {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub limit_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub plan_type: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub primary: Option<CodexRateLimitWindow>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub secondary: Option<CodexRateLimitWindow>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rate_limit_buckets: Vec<CodexRateLimitBucket>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credits: Option<CodexCreditsSnapshot>,
    /// Which ChatGPT account these numbers belong to, so the usage panel can
    /// name it the way the Claude card names its own (`AccountInfo::email`).
    /// Sourced from foxy's account row when foxy serves the snapshot, else
    /// decoded from `<CODEX_HOME>/auth.json`'s `id_token`. `None` when neither
    /// is readable (API-key auth writes no `id_token`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    /// Which window (if any) the account has actually hit: `"primary"` /
    /// `"secondary"`, or `None`/absent when not currently rate-limited. This is
    /// the authoritative "am I limited right now" signal from the app-server
    /// (per `account/rateLimits/read`), used to decide codex auto-resume
    /// eligibility rather than guessing from a per-session transcript line.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_reached_type: Option<String>,
    /// Where these numbers came from: [`USAGE_SOURCE_FOXY`] when read from a
    /// running foxy-switcher daemon, [`USAGE_SOURCE_APP_SERVER`] when queried
    /// from Codex itself. The Claude parallel is `AccountInfo::usage_source`.
    /// `#[serde(default)]` keeps older serialized payloads deserializable.
    #[serde(default)]
    pub usage_source: String,
}

/// `usage_source` when the snapshot came from foxy-switcher's local API. Matches
/// the string `AccountInfo::usage_source` uses, so the frontend can test both
/// providers' panels against one constant.
pub const USAGE_SOURCE_FOXY: &str = "foxy-switcher";

/// `usage_source` when the snapshot came from `codex app-server` directly.
pub const USAGE_SOURCE_APP_SERVER: &str = "codex-app-server";

/// Project a foxy-sourced Codex account onto the app-server's snapshot shape, so
/// every consumer downstream is source-agnostic.
///
/// Credits cannot be filled from foxy and are deliberately left unknown.
/// Current foxy versions preserve provider-reported window durations in their
/// dynamic buckets; legacy versions continue to leave them absent.
///
/// `plan_type` is normalised back to the app-server's spelling: foxy stores the
/// display label (`"Codex Team"`, built as `"Codex " + titlecase(plan_type)` in
/// its `pollCodex`), while Codex reports the bare `"team"`. Normalising here
/// keeps the plan badge identical whichever source served the panel.
fn codex_usage_from_foxy(a: crate::foxy::FoxyCodexAccount) -> CodexUsageItem {
    CodexUsageItem {
        plan_type: plan_type_from_foxy_label(&a.plan),
        email: (!a.email.is_empty()).then_some(a.email),
        rate_limit_reached_type: reached_window_from_percentages(&a.primary, &a.secondary),
        primary: a.primary,
        secondary: a.secondary,
        rate_limit_buckets: a.rate_limit_buckets,
        usage_source: USAGE_SOURCE_FOXY.to_string(),
        ..Default::default()
    }
}

/// The signed-in ChatGPT account's email, read from `<CODEX_HOME>/auth.json`.
///
/// Used to label the app-server-sourced usage snapshot; the foxy path gets the
/// email from foxy's own account row instead. Reading the file (rather than
/// spawning `codex login status`) matches how [`crate::harness_status`] probes
/// the same store.
fn codex_account_email() -> Option<String> {
    let home = crate::codex_launch::codex_home()?;
    let raw = std::fs::read_to_string(home.join("auth.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&raw).ok()?;
    codex_account_email_from_auth_json(&v)
}

/// Pure half of [`codex_account_email`]: pull the `email` claim out of the
/// `tokens.id_token` JWT.
///
/// The claim set is verified against this machine's live `auth.json` (fields
/// `email`, `name`, `https://api.openai.com/auth.chatgpt_plan_type`, …). The
/// signature is *not* checked — this is a display label read out of a file only
/// the local user can write, not an authorization decision.
fn codex_account_email_from_auth_json(v: &serde_json::Value) -> Option<String> {
    let token = v.pointer("/tokens/id_token")?.as_str()?;
    let payload = token.split('.').nth(1)?;
    let bytes = base64_url_decode(payload)?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let email = claims.get("email")?.as_str()?;
    (!email.is_empty()).then(|| email.to_string())
}

/// Decode one base64url JWT segment (no padding, per RFC 7515).
fn base64_url_decode(segment: &str) -> Option<Vec<u8>> {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(segment)
        .ok()
}

fn app_server_rate_limit_buckets(result: &Value) -> Vec<CodexRateLimitBucket> {
    let legacy = result.get("rateLimits").unwrap_or(result);
    let legacy_bucket = serde_json::from_value::<CodexRateLimitBucket>(legacy.clone()).ok();
    let mut entries: Vec<(String, CodexRateLimitBucket)> = result
        .get("rateLimitsByLimitId")
        .and_then(Value::as_object)
        .map(|buckets| {
            buckets
                .iter()
                .filter_map(|(id, value)| {
                    let mut bucket =
                        serde_json::from_value::<CodexRateLimitBucket>(value.clone()).ok()?;
                    if bucket.limit_id.is_none() {
                        bucket.limit_id = Some(id.clone());
                    }
                    Some((id.clone(), bucket))
                })
                .collect()
        })
        .unwrap_or_default();
    entries
        .sort_by(|(left, _), (right, _)| (left != "codex", left).cmp(&(right != "codex", right)));
    let mut buckets: Vec<CodexRateLimitBucket> =
        entries.into_iter().map(|(_, bucket)| bucket).collect();
    if let Some(bucket) = legacy_bucket {
        let legacy_id = bucket.limit_id.as_deref().unwrap_or("codex");
        if !buckets
            .iter()
            .any(|item| item.limit_id.as_deref() == Some(legacy_id))
        {
            buckets.insert(0, bucket);
        }
    }
    buckets
}

fn codex_usage_from_app_server_result(result: &Value) -> Result<CodexUsageItem, String> {
    let legacy = result.get("rateLimits").unwrap_or(result);
    let mut snapshot: CodexUsageItem =
        serde_json::from_value(legacy.clone()).map_err(|e| format!("parse rate-limit: {e}"))?;
    snapshot.rate_limit_buckets = app_server_rate_limit_buckets(result);
    snapshot.usage_source = USAGE_SOURCE_APP_SERVER.to_string();
    Ok(snapshot)
}

/// Derive Codex's `rateLimitReachedType` from the window percentages.
///
/// foxy re-serves usage numbers but not Codex's own "which window did I hit"
/// flag, so it is reconstructed here: a window at 100% is exhausted. Without
/// this, [`crate::llm_provider`]'s `codex_quota_state` — the only production
/// consumer of this field on a `fetch_codex_usage` snapshot — would report an
/// exhausted account as `Healthy`.
///
/// Codex reports at most one reached window, so primary is checked first; the
/// consumer only distinguishes limited from not, and codex auto-resume reads its
/// reached window from the session rollout
/// ([`codex_rate_limit_state_from_rollout`]) rather than from here, so the
/// choice between two simultaneously-full windows changes no behaviour.
fn reached_window_from_percentages(
    primary: &Option<CodexRateLimitWindow>,
    secondary: &Option<CodexRateLimitWindow>,
) -> Option<String> {
    let exhausted =
        |w: &Option<CodexRateLimitWindow>| w.as_ref().is_some_and(|w| w.used_percent >= 100);
    if exhausted(primary) {
        Some("primary".to_string())
    } else if exhausted(secondary) {
        Some("secondary".to_string())
    } else {
        None
    }
}

/// `"Codex Team"` → `"team"`; anything not carrying foxy's `"Codex "` prefix is
/// lowercased as-is. Empty label → `None`, matching a Codex response that omits
/// `planType`.
fn plan_type_from_foxy_label(label: &str) -> Option<String> {
    let bare = label.strip_prefix("Codex ").unwrap_or(label).trim();
    if bare.is_empty() {
        return None;
    }
    Some(bare.to_lowercase())
}

/// Build a Claude-shaped [`crate::session::RateLimitState`] from a Codex
/// account rate-limit snapshot, for feeding [`crate::auto_resume::should_auto_resume`].
///
/// Returns `None` unless the snapshot reports a window has actually been hit
/// (`rate_limit_reached_type` set) — Fleet only auto-resumes a codex session
/// that is genuinely limited.
///
/// Codex-specific semantics (all verified against codex-cli 0.144.4):
/// - `resetsAt` is Unix epoch **seconds** (Claude's parsed reset is a
///   `DateTime`), so it is converted with `from_timestamp(secs, 0)`.
/// - `error_timestamp` is set to `resets_at − windowDuration`, i.e. the window
///   *start*, NOT `now`. This makes `wait = resets_at − error_timestamp` equal
///   the window length, so the `max_wait_hours` safety valve treats a codex
///   **weekly** (10080-min) limit exactly like a Claude weekly limit — too long
///   to auto-resume unattended — while a short **secondary** window (e.g. 5h)
///   stays eligible once it resets. Unknown window duration → 7 days
///   (conservatively blocked).
/// - `limit_type` is `Unknown` so the Claude-metric recovery path
///   ([`crate::auto_resume::limit_recovered`]) is skipped (codex has no
///   five_hour/seven_day sample); recovery is purely the hinted `resetsAt` +
///   grace.
pub fn codex_rate_limit_state_from_usage(
    usage: &CodexUsageItem,
    _now: chrono::DateTime<chrono::Utc>,
) -> Option<crate::session::RateLimitState> {
    let reached = usage.rate_limit_reached_type.as_deref()?;
    let window = match reached {
        "secondary" => usage.secondary.as_ref().or(usage.primary.as_ref()),
        // "primary" or any other non-empty marker → the primary window.
        _ => usage.primary.as_ref(),
    }?;
    let resets_at_secs = window.resets_at?;
    let resets_at = chrono::DateTime::<chrono::Utc>::from_timestamp(resets_at_secs, 0)?;
    let window_dur = match window.window_duration_mins {
        Some(mins) if mins > 0 => chrono::Duration::minutes(mins),
        _ => chrono::Duration::days(7),
    };
    Some(crate::session::RateLimitState {
        resets_at,
        limit_type: crate::rate_limit_parser::RateLimitType::Unknown,
        parsed: true,
        error_timestamp: resets_at - window_dur,
    })
}

/// Build a [`crate::session::RateLimitState`] from a Codex session's **own
/// rollout** `token_count.rate_limits` object — the per-session view of the
/// shared account limit that Codex embeds in every `token_count` event.
///
/// The rollout shape differs from the app-server `account/rateLimits/read`
/// snapshot [`codex_rate_limit_state_from_usage`] consumes: it is snake_case and
/// names the window length `window_minutes` (the app-server spells it
/// `windowDurationMins`). We normalise it into a [`CodexUsageItem`] and delegate,
/// so the reset judgment (window pick, `resets_at`, `error_timestamp`,
/// `max_wait` semantics) lives in exactly one place.
///
/// Keyed off `rate_limit_reached_type` exactly like the app-server path
/// (verified against real rollouts: healthy turns carry
/// `rate_limit_reached_type: null`, older pre-0.14x rollouts omit the field
/// entirely). Both non-limited cases yield `None`; a genuinely rate-limited turn
/// carries `"primary"`/`"secondary"` and yields `Some`.
pub fn codex_rate_limit_state_from_rollout(
    rate_limits: &Value,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<crate::session::RateLimitState> {
    // Absent or null reached-type → not limited (or a legacy rollout without
    // the field). `.as_str()` on JSON null returns None, covering both.
    let reached = rate_limits
        .get("rate_limit_reached_type")?
        .as_str()?
        .to_string();
    let window_from = |key: &str| -> Option<CodexRateLimitWindow> {
        let w = rate_limits.get(key)?;
        if w.is_null() {
            return None;
        }
        Some(CodexRateLimitWindow {
            used_percent: w
                .get("used_percent")
                .and_then(|v| v.as_f64())
                .unwrap_or(0.0) as i32,
            // Rollout names it `window_minutes`; the app-server struct field is
            // `window_duration_mins` (camelCase `windowDurationMins`).
            window_duration_mins: w.get("window_minutes").and_then(|v| v.as_i64()),
            resets_at: w.get("resets_at").and_then(|v| v.as_i64()),
        })
    };
    let usage = CodexUsageItem {
        primary: window_from("primary"),
        secondary: window_from("secondary"),
        rate_limit_reached_type: Some(reached),
        ..Default::default()
    };
    codex_rate_limit_state_from_usage(&usage, now)
}

/// Find the most recent `token_count.rate_limits` object in a Codex rollout —
/// the session's latest view of the shared account limit (Codex embeds it in
/// every `token_count` event).
fn last_rollout_rate_limits(parsed: &[Value]) -> Option<&Value> {
    parsed.iter().rev().find_map(|v| {
        let p = v.get("payload")?;
        if p.get("type")?.as_str()? != "token_count" {
            return None;
        }
        p.get("rate_limits").filter(|rl| !rl.is_null())
    })
}

/// Whether a Codex rollout ends WITHOUT a clean turn completion — the analogue
/// of "the turn was cut off". A session that finished normally (last turn
/// boundary is `turn_complete`/`task_complete`) is NOT treated as rate-limited
/// even if its last usage snapshot happens to report a reached window; only a
/// session that stopped mid-work (last boundary is
/// `turn_started`/`turn_aborted`/`error`) is a resume candidate.
fn codex_last_turn_incomplete(parsed: &[Value]) -> bool {
    for v in parsed.iter().rev() {
        if v.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
            continue;
        }
        match v
            .get("payload")
            .and_then(|p| p.get("type"))
            .and_then(|t| t.as_str())
        {
            Some("turn_complete") | Some("task_complete") => return false,
            Some("turn_started") | Some("turn_aborted") | Some("error") => return true,
            _ => {}
        }
    }
    false
}

/// The `codex_error_info` discriminator Codex stamps on a turn error when the
/// account has no usage left to spend — as opposed to a *window* rate limit,
/// which never reaches this path (it arrives as `token_count.rate_limits`'
/// `rate_limit_reached_type` and is handled by [`codex_rollout_rate_limit`]).
///
/// Observed values across this machine's rollouts: `usage_limit_exceeded`,
/// `unauthorized`, `server_overloaded`, `other`. Only this one is a "refill and
/// carry on" failure, and it carries NO reset time — which is exactly why it
/// cannot be auto-resumed: the thing being waited on is a human topping the
/// account up, not a clock.
const CODEX_USAGE_LIMIT_ERROR: &str = "usage_limit_exceeded";

/// The message of a Codex turn that died of an exhausted account, when that is
/// still the session's *current* state.
///
/// Scans backwards for the newest turn boundary (`task_complete` /
/// `turn_complete` / standalone `error` / `stream_error`) or turn start, and
/// reports only if that newest marker is itself the usage-limit failure. A
/// later clean boundary or a later turn start means the session moved on (e.g.
/// the user refilled and resumed), so the chip must disappear.
///
/// Source-agnostic on purpose about *which* boundary carries it: the real
/// rollout puts it on `task_complete`'s `error` field
/// (`{"message": "Your workspace is out of credits…", "codex_error_info":
/// "usage_limit_exceeded"}`), but a standalone `error` event of the same shape
/// is treated identically.
fn codex_out_of_credits(parsed: &[Value]) -> Option<String> {
    for v in parsed.iter().rev() {
        if v.get("type").and_then(|t| t.as_str()) != Some("event_msg") {
            continue;
        }
        let Some(payload) = v.get("payload") else {
            continue;
        };
        let kind = payload.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if !matches!(
            kind,
            "task_complete"
                | "turn_complete"
                | "error"
                | "stream_error"
                | "task_started"
                | "turn_started"
        ) {
            continue;
        }
        let err = payload.get("error");
        let is_usage_limit = err
            .and_then(|e| e.get("codex_error_info"))
            .and_then(|i| i.as_str())
            == Some(CODEX_USAGE_LIMIT_ERROR);
        if !is_usage_limit {
            // The newest marker is something else — a clean finish, a different
            // failure, or a fresh turn. Either way the account-exhausted state
            // is no longer what this session is sitting in.
            return None;
        }
        let msg = err
            .and_then(|e| e.get("message"))
            .and_then(|m| m.as_str())
            .unwrap_or_default()
            .trim();
        return Some(if msg.is_empty() {
            CODEX_USAGE_LIMIT_ERROR.to_string()
        } else {
            msg.to_string()
        });
    }
    None
}

/// Decide the rate-limit state for a Codex session from its **own rollout**, for
/// [`crate::auto_resume`]. Returns `Some` only when ALL hold:
/// - the session is Fleet-owned (`originator == "fleet"`) — Fleet only resumes
///   sessions it launched, matching the Claude auto-resume gate;
/// - the last turn did not complete cleanly ([`codex_last_turn_incomplete`]);
/// - the latest `token_count.rate_limits` reports a reached window
///   ([`codex_rate_limit_state_from_rollout`]).
///
/// The auto-resume scheduler's own guards (reset grace, `max_wait_hours`,
/// backoff, concurrency cap) bound what actually gets re-spawned, so a
/// false-positive here is capped rather than a runaway.
fn codex_rollout_rate_limit(
    parsed: &[Value],
    entrypoint: Option<&str>,
    now: chrono::DateTime<chrono::Utc>,
) -> Option<crate::session::RateLimitState> {
    if !crate::session_launch::is_fleet_owned_entrypoint(entrypoint) {
        return None;
    }
    if !codex_last_turn_incomplete(parsed) {
        return None;
    }
    codex_rate_limit_state_from_rollout(last_rollout_rate_limits(parsed)?, now)
}

/// Locate a runnable Codex binary.
///
/// Search order (first hit wins):
///   1. The **standalone auto-update install** at
///      `<CODEX_HOME>/packages/standalone/current/bin/codex` — the binary the
///      `codex` CLI's own updater manages and the one the interactive TUI runs.
///      Its `current` symlink always points at the newest installed release.
///   2. The Codex binary shipped inside the OpenAI ChatGPT VSCode extension
///      (`~/.vscode/extensions/openai.chatgpt-*/bin/<platform>/codex`), newest
///      version first.
///   3. Bare `codex` on `PATH`.
///
/// The standalone install is tried first deliberately: on machines where the
/// only thing on `PATH` is a broken npm/homebrew `codex` wrapper (a JS shim
/// whose vendored binary is missing → `ENOENT` on exec), the `which codex`
/// fallback would hand back that broken shim. The standalone `current` binary
/// is a real executable, so preferring it fixes both the usage probe and
/// (P1+) session spawning without a per-call liveness check.
///
/// Shared by the rate-limit usage probe and the Codex session launcher
/// (`codex_launch`), so both agree on which binary to run.
pub fn find_codex_binary() -> Option<std::path::PathBuf> {
    let home = crate::session::real_home_dir()?;

    #[cfg(windows)]
    let exe = "codex.exe";
    #[cfg(not(windows))]
    let exe = "codex";

    // 1. Standalone auto-update install (`current` → newest release).
    if let Some(codex_dir) = get_codex_dir() {
        let standalone = codex_dir
            .join("packages")
            .join("standalone")
            .join("current")
            .join("bin")
            .join(exe);
        if standalone.exists() {
            return Some(standalone);
        }
    }

    // 2. Check VSCode extension directories
    let ext_dirs = [
        home.join(".vscode").join("extensions"),
        home.join(".vscode-insiders").join("extensions"),
    ];

    #[cfg(target_os = "macos")]
    let bin_subpath = "bin/macos-aarch64/codex";
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    let bin_subpath = "bin/linux-x64/codex";
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    let bin_subpath = "bin/linux-arm64/codex";
    #[cfg(target_os = "windows")]
    let bin_subpath = "bin/windows-x64/codex.exe";

    for ext_dir in &ext_dirs {
        if let Ok(entries) = std::fs::read_dir(ext_dir) {
            // Collect matching extension dirs and pick the latest version
            let mut candidates: Vec<std::path::PathBuf> = entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_name()
                        .to_str()
                        .map_or(false, |n| n.starts_with("openai.chatgpt-"))
                })
                .map(|e| e.path().join(bin_subpath))
                .filter(|p| p.exists())
                .collect();
            // Sort descending so the newest version comes first
            candidates.sort_by(|a, b| b.cmp(a));
            if let Some(bin) = candidates.into_iter().next() {
                return Some(bin);
            }
        }
    }

    // Fallback: `codex` in PATH
    #[cfg(unix)]
    {
        if std::process::Command::new("which")
            .arg("codex")
            .output()
            .map_or(false, |o| o.status.success())
        {
            return Some(std::path::PathBuf::from("codex"));
        }
    }

    None
}

/// Query Codex rate limits, preferring a running foxy-switcher daemon and
/// falling back to asking Codex itself.
///
/// **Why foxy wins when it's up.** The fallback spawns `codex app-server`, whose
/// every authenticated call runs `AuthManager::auth()` →
/// `should_refresh_proactively()`: within five minutes of the access token's
/// expiry (or eight days since the last refresh) it performs an OAuth refresh
/// and `persist_tokens()` writes the *rotated* refresh token back into
/// `auth.json`. OpenAI's refresh tokens are single-use, so that rotation
/// silently invalidates the copy foxy holds in its vault — after which foxy's
/// own poll, and any other device leasing the same account, get
/// `refresh_token_reused` / `token_expired` 401s. Because the usage panel polls
/// on a ~5-minute cadence, the fallback path is by far the most frequent local
/// refresh trigger on a foxy-managed machine. Reading foxy's cache instead means
/// zero local token rotations, and it is the same reasoning as Claude's
/// `account::fetch_account_info` (foxy already holds fresh numbers; a second
/// poll is redundant).
///
/// A snapshot is recorded for the 24h occupancy chart either way, so the chart
/// stays continuous across a source switch.
pub async fn fetch_codex_usage() -> Result<CodexUsageItem, String> {
    if let Some(account) = crate::foxy::fetch_in_use_codex_account().await {
        let item = codex_usage_from_foxy(account);
        crate::codex_usage_history::record_snapshot(&item);
        return Ok(item);
    }

    let bin = find_codex_binary().ok_or("Codex binary not found")?;

    // Run blocking I/O in a background thread to avoid blocking the async runtime.
    let result: Result<CodexUsageItem, String> =
        tokio::task::spawn_blocking(move || fetch_codex_usage_blocking_impl(&bin))
            .await
            .map_err(|e| format!("join error: {e}"))?;
    if let Ok(ref item) = result {
        crate::codex_usage_history::record_snapshot(item);
    }
    result
}

/// Blocking wrapper for use in fleet CLI (no tauri async runtime).
///
/// Same foxy-first ordering as [`fetch_codex_usage`] — see its doc comment for
/// why the fallback is the expensive one.
pub fn fetch_codex_usage_blocking() -> Result<CodexUsageItem, String> {
    if let Some(account) = crate::foxy::fetch_in_use_codex_account_blocking() {
        let item = codex_usage_from_foxy(account);
        crate::codex_usage_history::record_snapshot(&item);
        return Ok(item);
    }

    let bin = find_codex_binary().ok_or("Codex binary not found")?;
    let result = fetch_codex_usage_blocking_impl(&bin);
    if let Ok(ref item) = result {
        crate::codex_usage_history::record_snapshot(item);
    }
    result
}

/// Guards against spawning more than one codex sampler thread per process.
static CODEX_SAMPLER_STARTED: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// Spawn (once per process) a background thread that samples codex usage every
/// `interval` and records a snapshot as a side effect of
/// `fetch_codex_usage_blocking`. This gives the codex 24h occupancy chart
/// continuous coverage even when the desktop usage panel isn't polling — the
/// codex parallel of [`crate::account::start_background_sampler`].
///
/// Unlike the Claude sampler, each tick first checks `find_codex_binary`: a
/// user without codex installed never pays the cost of spawning `codex
/// app-server`, and a codex install that appears later is picked up on the next
/// tick. Idempotent per process; errors (not logged in, timeout) are swallowed
/// and retried next tick. The thread runs until process exit; no handle is kept.
pub fn start_codex_background_sampler(interval: std::time::Duration) {
    use std::sync::atomic::Ordering;
    if CODEX_SAMPLER_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    std::thread::spawn(move || loop {
        if find_codex_binary().is_some() {
            let _ = fetch_codex_usage_blocking();
        }
        std::thread::sleep(interval);
    });
}

/// Blocking implementation of the Codex app-server query.
///
/// Owns the child's lifetime so that *every* exit path reaps it. `Child::drop`
/// deliberately does not wait, and `kill` only delivers the signal — it does
/// not read the exit status — so a child that is killed and then dropped stays
/// a zombie for as long as the parent lives. That matters here more than
/// anywhere else: [`start_codex_background_sampler`] calls this every 10
/// minutes for the whole life of the process, so one unreaped child per call
/// meant a long-running `fleet serve` accumulating ~6 zombies an hour
/// (hundreds after a few days). Keep the kill/wait pair in this wrapper rather
/// than at each `return` inside the query, so a future early return can't
/// reintroduce the leak.
fn fetch_codex_usage_blocking_impl(bin: &std::path::Path) -> Result<CodexUsageItem, String> {
    let mut child = crate::process_util::command(bin)
        .arg("app-server")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Failed to spawn codex app-server: {e}"))?;

    let result = query_codex_rate_limits(&mut child);

    // The app-server has no shutdown request — killing it is the normal exit,
    // not just the error path. `kill` on an already-exited child is a no-op we
    // ignore; the `wait` is what actually clears the process table entry.
    let _ = child.kill();
    let _ = child.wait();

    result
}

/// Drive one `account/rateLimits/read` round-trip over the app-server's stdio.
///
/// Borrows the child instead of owning it: reaping is the caller's job (see
/// [`fetch_codex_usage_blocking_impl`]), which is why nothing in here kills.
fn query_codex_rate_limits(child: &mut std::process::Child) -> Result<CodexUsageItem, String> {
    use std::io::{BufRead, BufReader, Write};

    let mut stdin = child.stdin.take().ok_or("No stdin")?;
    let stdout = child.stdout.take().ok_or("No stdout")?;
    let mut reader = BufReader::new(stdout);

    let send =
        |stdin: &mut std::process::ChildStdin, msg: &serde_json::Value| -> Result<(), String> {
            let mut data = serde_json::to_vec(msg).unwrap();
            data.push(b'\n');
            stdin.write_all(&data).map_err(|e| format!("write: {e}"))
        };

    // 1. initialize
    send(
        &mut stdin,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 1,
            "method": "initialize",
            "params": {
                "clientInfo": { "name": "fleet", "version": "0.1" },
                "capabilities": { "experimentalApi": true }
            }
        }),
    )?;

    // Read init response (discard)
    let mut line = String::new();
    reader
        .read_line(&mut line)
        .map_err(|e| format!("read init: {e}"))?;

    // 2. initialized notification
    send(
        &mut stdin,
        &serde_json::json!({"jsonrpc":"2.0","method":"initialized"}),
    )?;

    // 3. account/rateLimits/read
    send(
        &mut stdin,
        &serde_json::json!({
            "jsonrpc": "2.0", "id": 2,
            "method": "account/rateLimits/read",
            "params": {}
        }),
    )?;

    // Read lines until we get the response with id=2, giving up after 10s. The
    // caller kills and reaps the child on every one of these exits.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    loop {
        if std::time::Instant::now() > deadline {
            return Err("Timeout waiting for rate-limit response".to_string());
        }

        let mut resp_line = String::new();
        match reader.read_line(&mut resp_line) {
            Ok(0) => {
                return Err("EOF waiting for rate-limit response".to_string());
            }
            Err(e) => {
                return Err(format!("read error: {e}"));
            }
            Ok(_) => {
                if let Ok(msg) = serde_json::from_str::<serde_json::Value>(resp_line.trim()) {
                    if msg.get("id").and_then(|v| v.as_i64()) == Some(2) {
                        if let Some(err) = msg.get("error") {
                            return Err(format!(
                                "Codex error: {}",
                                err.get("message")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("unknown")
                            ));
                        }
                        let result = msg.get("result").ok_or("Missing result in response")?;
                        let mut snapshot = codex_usage_from_app_server_result(result)?;
                        // `account/rateLimits/read` returns limits only, so the
                        // account label comes from auth.json — the same store
                        // the CLI itself reads.
                        snapshot.email = codex_account_email();
                        return Ok(snapshot);
                    }
                }
            }
        }
    }
}

impl CodexSource {
    /// Scan sessions using SQLite metadata (fast path).
    fn scan_from_sqlite(
        &self,
        registry: &std::collections::HashMap<String, crate::launch_spec::LaunchSpec>,
    ) -> Option<Vec<SessionInfo>> {
        let threads = read_threads_from_sqlite()?;

        // Skip threads Fleet did not start before building them: a thread is
        // kept when it has a note or descends from one that does (subagents).
        let parents: std::collections::HashMap<&str, Option<String>> = threads
            .iter()
            .map(|t| (t.id.as_str(), parse_source(&t.source).parent_thread_id))
            .collect();
        let registered = |id: &str| {
            let mut cur = Some(id.to_string());
            for _ in 0..16 {
                let Some(c) = cur else { return false };
                if registry.contains_key(&c) {
                    return true;
                }
                cur = parents.get(c.as_str()).cloned().flatten();
            }
            false
        };

        let mut sessions = Vec::new();
        for thread in threads.iter().filter(|t| registered(&t.id)) {
            if let Some(spec) = registry.get(&thread.id) {
                if !thread.rollout_path.is_empty()
                    && spec.transcript.as_deref() != Some(thread.rollout_path.as_str())
                {
                    crate::launch_spec::note_transcript(&thread.id, &thread.rollout_path);
                }
            }
            if let Some(info) = build_session_from_sqlite(thread) {
                sessions.push(info);
            }
        }

        Some(sessions)
    }

    /// Scan sessions by walking the filesystem (fallback when SQLite is unavailable).
    fn scan_from_filesystem(&self) -> Vec<SessionInfo> {
        let Some(sessions_dir) = get_sessions_dir() else {
            return vec![];
        };
        if !sessions_dir.is_dir() {
            return vec![];
        }

        let rollout_files = find_rollout_files(&sessions_dir);
        let mut sessions = Vec::new();
        let mut seen_ids: HashSet<String> = HashSet::new();

        // Process newest files first (they are more likely to be relevant).
        let mut files_with_mtime: Vec<_> = rollout_files
            .into_iter()
            .filter_map(|p| {
                let mtime = fs::metadata(&p).ok()?.modified().ok()?;
                Some((p, mtime))
            })
            .collect();
        files_with_mtime.sort_by(|a, b| b.1.cmp(&a.1));

        for (path, _) in files_with_mtime {
            if let Some(info) = parse_codex_session(&path) {
                if seen_ids.insert(info.id.clone()) {
                    sessions.push(info);
                }
            }
        }

        sessions
    }
}

