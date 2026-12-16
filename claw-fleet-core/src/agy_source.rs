//! Antigravity CLI (`agy`) agent source (Beta).
//!
//! `agy` is Google's closed-source Go CLI that replaced Gemini CLI for personal
//! (AI Pro / Ultra) subscriptions. What Fleet reads and drives:
//!
//! - **Session list** from `~/.gemini/antigravity-cli/conversation_summaries.db`
//!   (SQLite, written by agy in WAL mode). Read-only, never `immutable=1` (that
//!   reads torn pages while agy writes), and a 0-byte file is skipped without
//!   opening it: a reader's lock on a fresh rollback-journal file blocks agy's
//!   first write.
//! - **Message bodies and usage** from `conversations/<id>.db`, decoded by
//!   [`crate::agy_conv`] (see its docs for where every field number comes from
//!   and the caveat that no real non-empty conversation has been decoded yet).
//!   Conversations without readable steps fall back to agy's prompt history
//!   (`history.jsonl`) plus Fleet's own run records.
//! - **Launch / resume** through headless `agy -p … --output-format stream-json`
//!   (`--conversation <id>` to resume). agy mints the conversation id itself and
//!   prints it on the `init` event; there is no flag to pre-assign one.
//! - **Fleet run records** (`~/.fleet/agy-runs/<run_id>.{json,out,err}`): the
//!   stdout/stderr of every Fleet-started turn is kept. A launch that fails
//!   before agy creates a conversation — the eligibility check does exactly that,
//!   answering with a `result` whose `conversation_id` is empty — still gets a
//!   session row (`agy-run-<run_id>`) that carries the raw error.
//!
//! - **Quota, credits and account** from agy's `/usage` and `/credits` print-mode
//!   commands, in [`crate::agy_usage`].
//!
//! Out of scope: auto-resume and rate-limit handling.

use std::collections::HashMap;
use std::io::{BufRead as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::agent_source::{AgentSource, ResumeSpec, SpawnSpec, WatchStrategy};
use crate::session::{SessionInfo, SessionStatus, TurnEnd};
use crate::session_launch::SpawnSessionResponse;

mod run_cache;

/// Config / `agent_source` / api name of this source.
pub const SOURCE_NAME: &str = "agy";
/// URI scheme of an agy session's `jsonl_path` (there is no jsonl file).
pub const URI_PREFIX: &str = "agy://";
/// Explicit model prefix that routes any id to agy (`agy:claude-opus-5-5-high`).
pub const MODEL_PREFIX: &str = "agy:";
/// Session-id prefix of a Fleet launch that never got a conversation id.
pub const RUN_ID_PREFIX: &str = "agy-run-";

/// How long a launch waits for agy to name its conversation (or fail) before
/// returning with the run's own id. The eligibility failure answers in ~5s.
const CONVERSATION_ID_TIMEOUT: Duration = Duration::from_secs(30);
/// Run records older than this are pruned on the next launch.
const RUN_RECORD_TTL: Duration = Duration::from_secs(30 * 24 * 3600);
/// Prompt text kept in a run record (for the detail view), in chars.
const RUN_PROMPT_CAP: usize = 4000;

// ── paths & availability ─────────────────────────────────────────────────────

/// `~/.gemini/antigravity-cli` — agy's data directory.
pub fn agy_home() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".gemini").join("antigravity-cli"))
}

/// `~/.fleet/agy-runs` — Fleet's own record of the turns it started.
fn runs_dir() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join("agy-runs"))
}

/// Locate the `agy` binary. Well-known install paths are checked with a stat
/// first (a GUI-launched app has a minimal PATH, and a `which` subprocess on
/// every 5s poll is waste); `which` is the fallback, cached for a minute.
pub fn find_agy_binary() -> Option<PathBuf> {
    static CACHE: Mutex<Option<(Instant, Option<PathBuf>)>> = Mutex::new(None);
    if let Ok(guard) = CACHE.lock() {
        if let Some((at, hit)) = guard.as_ref() {
            if at.elapsed() < Duration::from_secs(60) {
                return hit.clone();
            }
        }
    }
    let found = probe_agy_binary();
    if let Ok(mut guard) = CACHE.lock() {
        *guard = Some((Instant::now(), found.clone()));
    }
    found
}

fn probe_agy_binary() -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = vec![
        PathBuf::from("/opt/homebrew/bin/agy"),
        PathBuf::from("/usr/local/bin/agy"),
    ];
    if let Some(home) = crate::session::real_home_dir() {
        candidates.push(home.join(".local").join("bin").join("agy"));
    }
    if let Some(hit) = candidates.into_iter().find(|p| p.is_file()) {
        return Some(hit);
    }
    crate::process_util::which("agy").map(PathBuf::from)
}

/// Whether this source can be offered: the binary is installed, or agy has
/// already left conversations on disk to list.
pub fn is_available() -> bool {
    find_agy_binary().is_some()
        || agy_home().is_some_and(|h| h.join("conversation_summaries.db").is_file())
}

// ── model routing ────────────────────────────────────────────────────────────

/// Strip an optional case-insensitive `agy:` prefix.
fn strip_agy_prefix(spec: &str) -> Option<&str> {
    if spec.len() >= MODEL_PREFIX.len() && spec[..MODEL_PREFIX.len()].eq_ignore_ascii_case(MODEL_PREFIX) {
        Some(&spec[MODEL_PREFIX.len()..])
    } else {
        None
    }
}

/// Whether a model spec names agy: the explicit `agy:` prefix, or a bare
/// `gemini-*` id (Gemini models are only reachable through agy). agy also serves
/// `claude-*` and `gpt-oss-*` ids; those keep routing to Claude Code / Codex
/// unless written with the prefix.
pub fn is_agy_model(spec: &str) -> bool {
    let m = spec.trim();
    strip_agy_prefix(m).is_some() || m.to_ascii_lowercase().starts_with("gemini-")
}

/// The value agy's `--model` takes: the spec without Fleet's `agy:` prefix.
/// Blank → `None` (agy picks its own default).
pub fn model_arg(spec: Option<&str>) -> Option<String> {
    let m = spec?.trim();
    let m = strip_agy_prefix(m).unwrap_or(m).trim();
    (!m.is_empty()).then(|| m.to_string())
}

// ── dynamic models (`agy models`) ────────────────────────────────────────────

/// One folded model entry parsed from `agy models`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyModel {
    /// Picker / `--model` id. Bare for `gemini-*`, `agy:`-prefixed for
    /// non-Gemini models (e.g. `agy:claude-opus-5-5`) so they never route to
    /// Claude Code or Codex.
    pub id: String,
    /// Human-readable display label (e.g. `"Gemini 4 Neon"`, `"Claude Opus 5.5"`).
    pub label: String,
    /// Effort levels accepted by this base model, weakest to strongest.
    /// Empty for models whose id has no effort suffix (e.g. Orchestrators).
    pub efforts: Vec<String>,
}

/// Effort suffixes recognized when folding `agy models` output, weakest first.
const AGY_EFFORT_ORDER: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// How long a successfully fetched `agy models` list stays fresh in memory.
const AGY_MODELS_CACHE_TTL: Duration = Duration::from_secs(600);
/// Cooldown after a failed/empty `agy models` fetch before retrying.
const AGY_MODELS_RETRY_COOLDOWN: Duration = Duration::from_secs(60);
/// Hard cap on `agy models` runtime so a hung CLI never stalls single-flight.
const AGY_MODELS_FETCH_TIMEOUT: Duration = Duration::from_secs(15);

/// Strip ANSI CSI escape sequences (e.g. `\x1b[2K`, `\x1b[32m`) from a line.
fn strip_ansi_csi(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b && bytes.get(i + 1) == Some(&b'[') {
            i += 2;
            while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                i += 1;
            }
            if i < bytes.len() {
                i += 1;
            }
            continue;
        }
        let ch = s[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }
    out
}

/// Split one cleaned `agy models` line into `(raw_id, raw_label)`.
///
/// `agy models` prints `<id>\t<label>` when stdout is piped and `<id>  <label>`
/// (two or more spaces) in some terminal modes. Spinner / status lines like
/// `Fetching available models...` have neither a valid id nor that separator.
fn split_agy_model_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return None;
    }
    let (id, label) = if let Some(tab) = trimmed.find('\t') {
        (trimmed[..tab].trim(), trimmed[tab + 1..].trim())
    } else if let Some(spaces) = trimmed.find("  ") {
        (trimmed[..spaces].trim(), trimmed[spaces + 2..].trim())
    } else {
        return None;
    };
    if id.is_empty() || label.is_empty() {
        return None;
    }
    // Model ids are ASCII slugs (`gemini-4-neon-high`, `claude-opus-5-5-low`);
    // rejecting spaces or non-slug characters filters out status/spinner lines.
    if !id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b':' | b'/'))
    {
        return None;
    }
    if !id.bytes().any(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    Some((id, label))
}

/// Split a trailing `-<effort>` suffix if it matches one of [`AGY_EFFORT_ORDER`].
fn split_effort_suffix(id: &str) -> Option<(&str, &'static str)> {
    let lower = id.to_ascii_lowercase();
    for &effort in &AGY_EFFORT_ORDER {
        let suffix_len = 1 + effort.len();
        if lower.len() > suffix_len
            && lower.as_bytes()[lower.len() - suffix_len] == b'-'
            && lower[lower.len() - effort.len()..] == *effort
        {
            let base = &id[..id.len() - suffix_len];
            if !base.is_empty() {
                return Some((base, effort));
            }
        }
    }
    None
}

/// Strip a trailing ` (<Effort>)` from a display label when it matches `effort`
/// case-insensitively (e.g. `"Gemini 4 Neon (XHigh)"` + `"xhigh"` → `"Gemini 4 Neon"`).
fn strip_label_effort_suffix(label: &str, effort: &str) -> String {
    let trimmed = label.trim();
    if let Some(without_close) = trimmed.strip_suffix(')') {
        if let Some(open) = without_close.rfind('(') {
            let inside = without_close[open + 1..].trim();
            if inside.eq_ignore_ascii_case(effort) {
                let prefix = without_close[..open].trim_end();
                if !prefix.is_empty() {
                    return prefix.to_string();
                }
            }
        }
    }
    trimmed.to_string()
}

/// Prefix non-`gemini-*` ids with `agy:` so bare `claude-*` / `gpt-*` ids do
/// not route to Claude Code or Codex.
fn picker_id_for_agy(base_id: &str) -> String {
    let trimmed = base_id.trim();
    if strip_agy_prefix(trimmed).is_some() || trimmed.to_ascii_lowercase().starts_with("gemini-") {
        trimmed.to_string()
    } else {
        format!("{MODEL_PREFIX}{trimmed}")
    }
}

/// Parse `agy models` stdout into folded base models with ordered effort ladders.
///
/// - Strips ANSI escapes and `\r` spinner updates.
/// - Folds entries ending in `-low`/`-medium`/`-high`/`-xhigh`/`-max` onto
///   their base model, removing the matching ` (<Effort>)` suffix from the label.
/// - Preserves first-seen model order and orders each model's `efforts` from
///   weakest to strongest.
/// - Keeps non-effort entries (e.g. Orchestrators) verbatim with empty `efforts`.
/// - Prefixes non-`gemini-*` picker ids with `agy:`.
pub fn parse_agy_models(output: &str) -> Vec<AgyModel> {
    let mut models: Vec<AgyModel> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();

    for raw_line in output.lines() {
        let cleaned = strip_ansi_csi(raw_line);
        // Spinner lines overwrite via `\r`; keep the last non-empty segment.
        let Some(visible) = cleaned
            .split('\r')
            .map(str::trim)
            .rfind(|seg| !seg.is_empty())
        else {
            continue;
        };
        let Some((raw_id, raw_label)) = split_agy_model_line(visible) else {
            continue;
        };
        let (base_id, effort, base_label) = match split_effort_suffix(raw_id) {
            Some((base, eff)) => (base, Some(eff), strip_label_effort_suffix(raw_label, eff)),
            None => (raw_id, None, raw_label.trim().to_string()),
        };
        let picker_id = picker_id_for_agy(base_id);
        let key = picker_id.to_ascii_lowercase();
        let entry = match index.get(&key).copied() {
            Some(i) => &mut models[i],
            None => {
                let i = models.len();
                index.insert(key, i);
                models.push(AgyModel {
                    id: picker_id,
                    label: base_label,
                    efforts: Vec::new(),
                });
                &mut models[i]
            }
        };
        if let Some(eff) = effort {
            if !entry.efforts.iter().any(|e| e == eff) {
                entry.efforts.push(eff.to_string());
            }
        }
    }

    for m in &mut models {
        m.efforts.sort_by_key(|e| {
            AGY_EFFORT_ORDER
                .iter()
                .position(|&k| k == e)
                .unwrap_or(usize::MAX)
        });
    }
    models
}

/// Run `agy models` with a bounded timeout and parse its output.
fn fetch_agy_models() -> Result<Vec<AgyModel>, String> {
    use std::io::Read as _;
    let bin = find_agy_binary().ok_or_else(|| "agy binary not found".to_string())?;
    let mut cmd = crate::process_util::command(&bin);
    cmd.arg("models")
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env_remove("FLEET_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    if let Some(home) = crate::session::real_home_dir() {
        cmd.env("HOME", home);
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn agy models: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("agy models stdout unavailable")?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let out = reader.join().unwrap_or_default();
                if !status.success() {
                    return Err(format!("agy models exited with {:?}", status.code()));
                }
                return Ok(parse_agy_models(&out));
            }
            Ok(None) if started.elapsed() > AGY_MODELS_FETCH_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "agy models timed out after {}s",
                    AGY_MODELS_FETCH_TIMEOUT.as_secs()
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(50)),
            Err(e) => return Err(format!("wait agy models: {e}")),
        }
    }
}

#[derive(Default)]
struct AgyModelsCacheState {
    models: Option<Vec<AgyModel>>,
    last_attempt: Option<Instant>,
    refreshing: bool,
}

impl AgyModelsCacheState {
    /// Return the currently cached models (if any) and whether the caller
    /// should spawn a single-flight background refresh.
    fn snapshot_and_maybe_refresh(&mut self, now: Instant) -> (Option<Vec<AgyModel>>, bool) {
        let ttl = if self.models.is_some() {
            AGY_MODELS_CACHE_TTL
        } else {
            AGY_MODELS_RETRY_COOLDOWN
        };
        let stale = self
            .last_attempt
            .map_or(true, |at| now.saturating_duration_since(at) >= ttl);
        let should_spawn = stale && !self.refreshing;
        if should_spawn {
            self.refreshing = true;
        }
        (self.models.clone(), should_spawn)
    }

    fn finish_refresh(&mut self, now: Instant, fresh: Option<Vec<AgyModel>>) {
        self.refreshing = false;
        self.last_attempt = Some(now);
        if let Some(list) = fresh.filter(|v| !v.is_empty()) {
            self.models = Some(list);
        }
    }
}

static AGY_MODELS_CACHE: Mutex<AgyModelsCacheState> = Mutex::new(AgyModelsCacheState {
    models: None,
    last_attempt: None,
    refreshing: false,
});

/// Return the cached dynamic `agy models` list immediately without blocking.
///
/// On cold start (returns `None`, so callers fall back to `models.toml`) or
/// after the 10-minute TTL expires (returns the last known list), spawns at
/// most one background thread (single-flight) to run `agy models` and refresh
/// the cache.
pub fn cached_models() -> Option<Vec<AgyModel>> {
    let (current, should_spawn) = {
        let mut state = AGY_MODELS_CACHE.lock().ok()?;
        state.snapshot_and_maybe_refresh(Instant::now())
    };
    if should_spawn {
        std::thread::spawn(|| {
            let fresh = match fetch_agy_models() {
                Ok(list) if !list.is_empty() => Some(list),
                Ok(_) => {
                    crate::log_debug("agy models: parsed zero entries, keeping fallback");
                    None
                }
                Err(e) => {
                    crate::log_debug(&format!("agy models refresh failed: {e}"));
                    None
                }
            };
            if let Ok(mut state) = AGY_MODELS_CACHE.lock() {
                state.finish_refresh(Instant::now(), fresh);
            }
        });
    }
    current
}

// ── conversation_summaries.db ────────────────────────────────────────────────

/// One row of agy's conversation index, as phase 1 uses it.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SummaryRow {
    pub conversation_id: String,
    pub title: String,
    pub preview: String,
    pub step_count: i64,
    /// `last_modified_time`, ms since epoch; `None` for agy's zero time
    /// (`0001-01-01 …`), which is what a conversation that never ran a step has.
    pub last_modified_ms: Option<u64>,
    pub workspace_path: Option<String>,
    pub status: String,
    pub parent_conversation_id: String,
    pub nesting_depth: i64,
    pub agent_name: String,
    pub killed: bool,
}

/// Read every row of `conversation_summaries`. A missing or 0-byte file is an
/// empty list, not an error (see the module docs for why 0 bytes is skipped).
pub fn read_summaries(db: &Path) -> Result<Vec<SummaryRow>, String> {
    match std::fs::metadata(db) {
        Ok(m) if m.len() == 0 => return Ok(Vec::new()),
        Ok(_) => {}
        Err(_) => return Ok(Vec::new()),
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open {}: {e}", db.display()))?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    let mut stmt = conn
        .prepare(
            "SELECT conversation_id, title, preview, step_count, \
             CAST(last_modified_time AS TEXT), workspace_uris, status, \
             parent_conversation_id, nesting_depth, agent_name, killed \
             FROM conversation_summaries",
        )
        .map_err(|e| format!("query {}: {e}", db.display()))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(SummaryRow {
                conversation_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                title: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                preview: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                step_count: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                last_modified_ms: r
                    .get::<_, Option<String>>(4)?
                    .as_deref()
                    .and_then(parse_agy_time),
                workspace_path: r
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .and_then(first_workspace_path),
                status: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                parent_conversation_id: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                nesting_depth: r.get::<_, Option<i64>>(8).ok().flatten().unwrap_or(0),
                agent_name: r.get::<_, Option<String>>(9).ok().flatten().unwrap_or_default(),
                killed: r.get::<_, Option<i64>>(10).ok().flatten().unwrap_or(0) != 0,
            })
        })
        .map_err(|e| format!("read {}: {e}", db.display()))?;
    Ok(rows
        .filter_map(Result::ok)
        .filter(|r| !r.conversation_id.is_empty())
        .collect())
}

/// Read one row of `conversation_summaries` by primary key.
fn read_summary_row(db: &Path, conversation_id: &str) -> Option<SummaryRow> {
    let meta = std::fs::metadata(db).ok()?;
    if meta.len() == 0 {
        return None;
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    let _ = conn.busy_timeout(Duration::from_millis(250));
    conn.query_row(
        "SELECT conversation_id, title, preview, step_count, \
         CAST(last_modified_time AS TEXT), workspace_uris, status, \
         parent_conversation_id, nesting_depth, agent_name, killed \
         FROM conversation_summaries WHERE conversation_id = ?1",
        rusqlite::params![conversation_id],
        |r| {
            Ok(SummaryRow {
                conversation_id: r.get::<_, Option<String>>(0)?.unwrap_or_default(),
                title: r.get::<_, Option<String>>(1)?.unwrap_or_default(),
                preview: r.get::<_, Option<String>>(2)?.unwrap_or_default(),
                step_count: r.get::<_, Option<i64>>(3)?.unwrap_or(0),
                last_modified_ms: r
                    .get::<_, Option<String>>(4)?
                    .as_deref()
                    .and_then(parse_agy_time),
                workspace_path: r
                    .get::<_, Option<String>>(5)?
                    .as_deref()
                    .and_then(first_workspace_path),
                status: r.get::<_, Option<String>>(6)?.unwrap_or_default(),
                parent_conversation_id: r.get::<_, Option<String>>(7)?.unwrap_or_default(),
                nesting_depth: r.get::<_, Option<i64>>(8).ok().flatten().unwrap_or(0),
                agent_name: r.get::<_, Option<String>>(9).ok().flatten().unwrap_or_default(),
                killed: r.get::<_, Option<i64>>(10).ok().flatten().unwrap_or(0) != 0,
            })
        },
    )
    .ok()
    .filter(|r| !r.conversation_id.is_empty())
}

/// Parse agy's `datetime` text (`2026-11-19 21:14:05.123+00:00`). Go's zero
/// time and anything before 2000 read as "unknown".
pub fn parse_agy_time(text: &str) -> Option<u64> {
    let t = text.trim();
    let parsed = chrono::DateTime::parse_from_str(t, "%Y-%m-%d %H:%M:%S%.f%:z")
        .or_else(|_| chrono::DateTime::parse_from_rfc3339(t))
        .ok()?;
    let ms = parsed.timestamp_millis();
    // 2000-01-01T00:00:00Z
    (ms >= 946_684_800_000).then_some(ms as u64)
}

/// The first `file://` entry of agy's `workspace_uris` JSON array, as a path.
pub fn first_workspace_path(uris: &str) -> Option<String> {
    let list: Vec<String> = serde_json::from_str(uris).ok()?;
    list.iter().find_map(|u| {
        let rest = u.strip_prefix("file://")?;
        let path = percent_decode(rest);
        (!path.is_empty()).then_some(path)
    })
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).unwrap_or("");
            if let Ok(b) = u8::from_str_radix(hex, 16) {
                out.push(b);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn mtime_ms(path: &Path) -> Option<u64> {
    let modified = std::fs::metadata(path).ok()?.modified().ok()?;
    Some(modified.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

fn created_ms(path: &Path) -> Option<u64> {
    let meta = std::fs::metadata(path).ok()?;
    let t = meta.created().or_else(|_| meta.modified()).ok()?;
    Some(t.duration_since(UNIX_EPOCH).ok()?.as_millis() as u64)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── conversation databases ───────────────────────────────────────────────────

/// `(len, mtime_ms)` of a file, `(0, 0)` when absent.
fn stat_pair(path: &Path) -> (u64, u64) {
    std::fs::metadata(path)
        .map(|m| {
            let mtime = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            (m.len(), mtime)
        })
        .unwrap_or((0, 0))
}

fn wal_path(db: &Path) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push("-wal");
    PathBuf::from(name)
}

/// Change fingerprint of a conversation database: its own and its WAL's stat.
/// agy's writes land in the WAL first, so the main file alone would miss them.
fn db_fingerprint(db: &Path) -> [(u64, u64); 2] {
    [stat_pair(db), stat_pair(&wal_path(db))]
}

type DbFingerprint = [(u64, u64); 2];

/// What the 5s scan, the stuck-turn probe and the usage fold read from a
/// conversation: everything except the decoded message bodies, which hold
/// base64 images and whole tool outputs and are only needed by the detail view.
#[derive(Clone, Debug, Default)]
pub struct ConvSummary {
    pub generations: crate::agy_conv::Generations,
    pub tail_turn_ended_ms: Option<u64>,
    /// [`message_preview`] of the newest message that has one.
    pub last_preview: Option<String>,
}

impl ConvSummary {
    fn of(conv: &crate::agy_conv::Conversation) -> Self {
        Self {
            generations: conv.generations.clone(),
            tail_turn_ended_ms: conv.tail_turn_ended_ms,
            last_preview: conv.messages.iter().rev().find_map(message_preview),
        }
    }
}

/// Full decoded conversations kept for this many databases (most recently
/// read first). Only the detail view and its follow read message bodies, so a
/// handful covers every open pane; everything else is decoded on demand.
const FULL_CONV_CACHE_CAP: usize = 8;

/// Decode caches keyed by database path and reused while the database's
/// fingerprint is unchanged — the scan polls every 5s and must not re-decode
/// every conversation on each beat. Summaries are kept for every database
/// (small: usage rows plus one preview); full conversations only in a short
/// LRU, so resident memory no longer grows with the number of agy sessions.
#[derive(Default)]
struct ConvCaches {
    summaries: HashMap<PathBuf, (DbFingerprint, std::sync::Arc<ConvSummary>)>,
    /// Front = most recently used.
    full: std::collections::VecDeque<(PathBuf, DbFingerprint, std::sync::Arc<crate::agy_conv::Conversation>)>,
}

impl ConvCaches {
    fn full_hit(&mut self, db: &Path, fp: DbFingerprint) -> Option<std::sync::Arc<crate::agy_conv::Conversation>> {
        let pos = self.full.iter().position(|(p, f, _)| p == db && *f == fp)?;
        let entry = self.full.remove(pos)?;
        let conv = entry.2.clone();
        self.full.push_front(entry);
        Some(conv)
    }

    fn put_full(&mut self, db: &Path, fp: DbFingerprint, conv: std::sync::Arc<crate::agy_conv::Conversation>) {
        self.full.retain(|(p, _, _)| p != db);
        self.full.push_front((db.to_path_buf(), fp, conv));
        self.full.truncate(FULL_CONV_CACHE_CAP);
    }

    /// Replace a stale full entry in place (no LRU promotion); false when the
    /// database is not in the full cache.
    fn refresh_full(&mut self, db: &Path, fp: DbFingerprint, conv: &std::sync::Arc<crate::agy_conv::Conversation>) -> bool {
        match self.full.iter_mut().find(|(p, _, _)| p == db) {
            Some(entry) => {
                entry.1 = fp;
                entry.2 = conv.clone();
                true
            }
            None => false,
        }
    }
}

static CONV_CACHES: Mutex<Option<ConvCaches>> = Mutex::new(None);

/// Decode one database. A decode error is logged and reads as an empty
/// conversation.
fn decode_conversation(db: &Path, conv: &str) -> crate::agy_conv::Conversation {
    let decoded = crate::agy_conv::read_conversation(db, conv).unwrap_or_else(|e| {
        crate::log_debug(&format!("agy: decode {}: {e}", db.display()));
        crate::agy_conv::Conversation::default()
    });
    if decoded.steps_skipped > 0 || decoded.generations.drifted > 0 {
        crate::log_debug(&format!(
            "agy: {conv}: {} step(s) in an unsupported shape, {} usage row(s) failed the self-check",
            decoded.steps_skipped, decoded.generations.drifted
        ));
    }
    decoded
}

/// Read (or reuse) one conversation's summary — usage, settled-turn time and
/// list preview — without keeping its message bodies resident. A change is
/// decoded once; if the full conversation is cached (an open detail pane), it
/// is refreshed from the same decode so the follow does not decode it again.
pub fn conversation_summary(db: &Path, conv: &str) -> std::sync::Arc<ConvSummary> {
    let fp = db_fingerprint(db);
    if let Ok(guard) = CONV_CACHES.lock() {
        if let Some((cached_fp, s)) = guard.as_ref().and_then(|c| c.summaries.get(db)) {
            if *cached_fp == fp {
                return s.clone();
            }
        }
    }
    let full = std::sync::Arc::new(decode_conversation(db, conv));
    let summary = std::sync::Arc::new(ConvSummary::of(&full));
    if let Ok(mut guard) = CONV_CACHES.lock() {
        let caches = guard.get_or_insert_with(ConvCaches::default);
        caches.summaries.insert(db.to_path_buf(), (fp, summary.clone()));
        caches.refresh_full(db, fp, &full);
    }
    summary
}

/// Read (or reuse) one conversation's decoded messages and usage, for the
/// detail view. Kept only in a short LRU; also refreshes the summary.
pub fn conversation(db: &Path, conv: &str) -> std::sync::Arc<crate::agy_conv::Conversation> {
    let fp = db_fingerprint(db);
    if let Ok(mut guard) = CONV_CACHES.lock() {
        if let Some(c) = guard.as_mut().and_then(|c| c.full_hit(db, fp)) {
            return c;
        }
    }
    let full = std::sync::Arc::new(decode_conversation(db, conv));
    if let Ok(mut guard) = CONV_CACHES.lock() {
        let caches = guard.get_or_insert_with(ConvCaches::default);
        caches
            .summaries
            .insert(db.to_path_buf(), (fp, std::sync::Arc::new(ConvSummary::of(&full))));
        caches.put_full(db, fp, full.clone());
    }
    full
}

/// `conversations/<id>.db` under agy's home.
fn conversation_db(conv: &str) -> Option<PathBuf> {
    agy_home().map(|h| h.join("conversations").join(format!("{conv}.db")))
}

// ── history.jsonl ────────────────────────────────────────────────────────────

/// One prompt from agy's `history.jsonl` (what the user typed, by
/// conversation). Real lines look like
/// `{"display":"hi","timestamp":1795…,"workspace":"/p","conversationId":"…"}`;
/// slash commands carry `"type":"slash_command"` and are not prompts.
#[derive(Clone, Debug, PartialEq)]
pub struct HistoryEntry {
    pub conversation_id: String,
    pub display: String,
    pub timestamp_ms: u64,
}

/// History lines kept from the tail of the file.
const HISTORY_TAIL_BYTES: u64 = 4 * 1024 * 1024;

pub fn read_history(path: &Path) -> Vec<HistoryEntry> {
    use std::io::{Read as _, Seek as _, SeekFrom};
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(HISTORY_TAIL_BYTES);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    let _ = f.read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    text.lines()
        // A tail read starts mid-line; that partial line fails to parse.
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v.get("type").and_then(Value::as_str).is_none_or(|t| t != "slash_command"))
        .filter_map(|v| {
            Some(HistoryEntry {
                conversation_id: v.get("conversationId")?.as_str()?.trim().to_string(),
                display: v.get("display")?.as_str()?.to_string(),
                timestamp_ms: v.get("timestamp").and_then(Value::as_u64).unwrap_or(0),
            })
        })
        .filter(|e| !e.conversation_id.is_empty() && !e.display.trim().is_empty())
        .collect()
}

fn history_path() -> Option<PathBuf> {
    agy_home().map(|h| h.join("history.jsonl"))
}

// ── Fleet run records ────────────────────────────────────────────────────────

/// The metadata half of a run record (`<run_id>.json`). The stdout sink
/// (`<run_id>.out`, agy's stream-json) and stderr (`<run_id>.err`) sit beside it.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct RunMeta {
    pub run_id: String,
    /// `"new"` or `"resume"`.
    pub kind: String,
    pub workspace: String,
    pub prompt: String,
    pub model: Option<String>,
    pub effort: Option<String>,
    pub started_ms: u64,
    pub pid: Option<u32>,
    /// The conversation being resumed, or the one agy named for a new turn.
    pub conversation_id: Option<String>,
    pub ended_ms: Option<u64>,
    pub exit_code: Option<i32>,
    /// The Fleet entrypoint the turn was started under (`claw-fleet-newsession`,
    /// …). Copied onto the row so clients' Fleet-owned filters (the task page,
    /// the phone's only list) include agy sessions Fleet started. `None` for a
    /// resume of a conversation the user opened in agy by hand.
    #[serde(default)]
    pub entrypoint: Option<String>,
    /// True when Fleet detected that the conversation DB already settled on a
    /// terminal assistant turn while the headless `agy` process hung after an
    /// upstream stream interruption, and closed the run out cleanly.
    #[serde(default)]
    pub settled_clean: bool,
}

/// What agy's stream-json said about a turn.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct RunOutcome {
    /// From `init` (top level) or a non-empty `result.conversation_id`.
    pub conversation_id: Option<String>,
    /// `result.status` (`"ERROR"`, …) — `None` while the turn has not ended.
    pub status: Option<String>,
    pub error: Option<String>,
    pub response: Option<String>,
    /// `result.finished_reason` (`"error"`, `"interrupted"`, …). agy reports
    /// both a Fleet SIGINT and an upstream stream break as "The stream was
    /// interrupted…" in `error`; only this field tells them apart.
    pub finished_reason: Option<String>,
    /// The structured `AGY_ERROR: {…}` line agy prints to stderr for API
    /// failures (quota, HTTP errors). Filled by [`RunOutcome::absorb_stderr`].
    pub api_error: Option<AgyApiError>,
    /// Number of `step_update` events this run streamed.
    pub step_count: usize,
    /// Whether any streamed step of this run failed (`state: ERROR` or an
    /// `error_message` step).
    pub saw_error_step: bool,
}

/// agy's machine-readable API error, from its `AGY_ERROR: {json}` stderr line.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgyApiError {
    /// gRPC-style status, e.g. `"RESOURCE_EXHAUSTED"`.
    pub status: Option<String>,
    pub error_code: Option<i64>,
    pub retryable: Option<bool>,
}

impl RunOutcome {
    /// Pick up the last `AGY_ERROR:` line of the run's stderr.
    pub fn absorb_stderr(&mut self, stderr: &str) {
        let Some(json) = stderr
            .lines()
            .rev()
            .find_map(|l| l.trim().strip_prefix("AGY_ERROR:"))
        else {
            return;
        };
        let Ok(v) = serde_json::from_str::<Value>(json.trim()) else {
            return;
        };
        self.api_error = Some(AgyApiError {
            status: v.get("status").and_then(Value::as_str).map(str::to_string),
            error_code: v.get("error_code").and_then(Value::as_i64),
            retryable: v.get("retryable").and_then(Value::as_bool),
        });
    }

    fn finished_with(&self, reason: &str) -> bool {
        self.finished_reason
            .as_deref()
            .is_some_and(|r| r.eq_ignore_ascii_case(reason))
    }

    fn result_says_failed(&self) -> bool {
        self.error.as_deref().is_some_and(|e| !e.is_empty())
            || self
                .status
                .as_deref()
                .is_some_and(|s| s.eq_ignore_ascii_case("error"))
    }

    /// agy's `result` event carries the conversation's last-ever error
    /// forward: once a conversation hit e.g. a quota error, every later
    /// resume ends with `status: ERROR` and that same error text (frozen
    /// "Resets in …" countdown included) even when the turn ran cleanly.
    /// Such a result is a carry-over when this run streamed steps, none of
    /// them failed, agy printed no `AGY_ERROR`, and it was not interrupted.
    pub fn carried_over_error(&self) -> bool {
        self.result_says_failed()
            && !self.finished_with("interrupted")
            && self.step_count > 0
            && !self.saw_error_step
            && self.api_error.is_none()
    }

    pub fn failed(&self) -> bool {
        self.result_says_failed() && !self.carried_over_error()
    }
}

/// Fold agy's stream-json stdout into a [`RunOutcome`]. Unknown events and
/// non-JSON lines are ignored, so a format addition does not break the fold.
pub fn parse_run_output(text: &str) -> RunOutcome {
    let mut out = RunOutcome::default();
    let non_empty = |v: Option<&Value>| {
        v.and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    for line in text.lines() {
        let Ok(v) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let event = v
            .get("event")
            .or_else(|| v.get("type"))
            .and_then(Value::as_str)
            .unwrap_or_default();
        if out.conversation_id.is_none() {
            out.conversation_id = non_empty(v.get("conversation_id"));
        }
        if let Some(step) = v.get("step_update") {
            out.step_count += 1;
            let field = |k: &str| step.get(k).and_then(Value::as_str).unwrap_or_default();
            if field("state").eq_ignore_ascii_case("error") || field("step_type") == "error_message" {
                out.saw_error_step = true;
            }
        }
        if event == "result" {
            let r = v.get("result").unwrap_or(&v);
            if let Some(id) = non_empty(r.get("conversation_id")) {
                out.conversation_id = Some(id);
            }
            out.status = non_empty(r.get("status")).or(Some(String::new()));
            out.error = non_empty(r.get("error"));
            out.response = non_empty(r.get("response"));
            out.finished_reason = non_empty(r.get("finished_reason"));
        }
    }
    out
}

/// One run record, loaded.
#[derive(Clone, Debug, Default)]
pub struct RunRecord {
    pub meta: RunMeta,
    pub outcome: RunOutcome,
    /// Last non-empty stderr line — the error of a turn that died without a
    /// `result` event.
    pub stderr_tail: Option<String>,
}

impl RunRecord {
    /// The conversation this run belongs to, when agy named one.
    pub fn conversation_id(&self) -> Option<&str> {
        self.outcome
            .conversation_id
            .as_deref()
            .or(self.meta.conversation_id.as_deref())
            .filter(|s| !s.is_empty())
    }

    /// The session key this run is listed under.
    pub fn session_key(&self) -> String {
        match self.conversation_id() {
            Some(id) => id.to_string(),
            None => format!("{RUN_ID_PREFIX}{}", self.meta.run_id),
        }
    }

    /// Raw error text of a failed turn, verbatim from agy.
    pub fn error_text(&self) -> Option<String> {
        if self.meta.settled_clean {
            return None;
        }
        if self.outcome.carried_over_error() && self.meta.exit_code.is_none_or(|c| c == 0) {
            return None;
        }
        if let Some(e) = self.outcome.error.as_deref().filter(|e| !e.is_empty()) {
            return Some(e.to_string());
        }
        let ended_badly = self.outcome.failed()
            || (self.outcome.status.is_none()
                && self.meta.ended_ms.is_some()
                && self.meta.exit_code != Some(0));
        if ended_badly {
            return Some(self.stderr_tail.clone().unwrap_or_else(|| {
                format!("agy exited with code {:?}", self.meta.exit_code)
            }));
        }
        None
    }

    pub(crate) fn ended(&self) -> bool {
        self.meta.settled_clean || self.outcome.status.is_some() || self.meta.ended_ms.is_some()
    }
}

pub(crate) fn last_non_empty_line(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty())
        .map(|l| l.strip_prefix("error: ").unwrap_or(l).to_string())
}

/// Load every run record under `dir`, oldest first.
pub fn load_runs(dir: &Path) -> Vec<RunRecord> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut runs: Vec<RunRecord> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .filter_map(|p| {
            let meta: RunMeta = serde_json::from_slice(&std::fs::read(&p).ok()?).ok()?;
            let out = std::fs::read_to_string(p.with_extension("out")).unwrap_or_default();
            let err = std::fs::read_to_string(p.with_extension("err")).unwrap_or_default();
            let mut outcome = parse_run_output(&out);
            outcome.absorb_stderr(&err);
            Some(RunRecord {
                meta,
                outcome,
                stderr_tail: last_non_empty_line(&err),
            })
        })
        .collect();
    runs.sort_by_key(|r| r.meta.started_ms);
    runs
}

fn write_meta(dir: &Path, meta: &RunMeta) -> Result<(), String> {
    let path = dir.join(format!("{}.json", meta.run_id));
    let tmp = dir.join(format!("{}.json.tmp", meta.run_id));
    let body = serde_json::to_vec_pretty(meta).map_err(|e| e.to_string())?;
    std::fs::write(&tmp, body).map_err(|e| format!("write {}: {e}", tmp.display()))?;
    std::fs::rename(&tmp, &path).map_err(|e| format!("rename {}: {e}", path.display()))
}

/// Serialises read-modify-write of run metadata between the launch thread and
/// the reaper thread of the same process.
static META_LOCK: Mutex<()> = Mutex::new(());

fn update_meta(dir: &Path, run_id: &str, edit: impl FnOnce(&mut RunMeta)) {
    let _g = META_LOCK.lock();
    let path = dir.join(format!("{run_id}.json"));
    let Some(mut meta) = std::fs::read(&path)
        .ok()
        .and_then(|b| serde_json::from_slice::<RunMeta>(&b).ok())
    else {
        return;
    };
    edit(&mut meta);
    if let Err(e) = write_meta(dir, &meta) {
        crate::log_debug(&format!("agy: update run meta {run_id}: {e}"));
    }
}

fn prune_runs(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let cutoff = SystemTime::now()
        .checked_sub(RUN_RECORD_TTL)
        .unwrap_or(UNIX_EPOCH);
    for p in entries.filter_map(Result::ok).map(|e| e.path()) {
        let old = std::fs::metadata(&p)
            .and_then(|m| m.modified())
            .is_ok_and(|t| t < cutoff);
        if old {
            let _ = std::fs::remove_file(&p);
        }
    }
}

// ── scan ─────────────────────────────────────────────────────────────────────

/// Current Unix timestamp in seconds.
fn now_secs() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

/// Output tokens/sec and USD/min over the trailing 5-minute window, matching
/// `session::stats::StatsAcc::finish_at` and `codex_source::compute_token_stats_at`.
///
/// Dividing by `now_secs - first_ts` (rather than `last_ts - first_ts`) lets
/// both rates decay smoothly as the idle tail grows instead of staying frozen
/// at a burst's peak until the oldest generation slides out of the window.
fn compute_rates_at(rows: &[crate::agy_conv::Generation], now_secs: f64) -> (f64, f64) {
    let window_start = now_secs - 300.0;
    let mut count = 0usize;
    let mut total_tokens = 0u64;
    let mut total_cost = 0.0f64;
    let mut first_ts = f64::INFINITY;

    for g in rows {
        if g.timestamp_ms == 0 {
            continue;
        }
        let ts = g.timestamp_ms as f64 / 1000.0;
        if ts > window_start {
            count += 1;
            total_tokens = total_tokens.saturating_add(g.output_tokens);
            if let Some(c) = generation_cost_usd(g) {
                total_cost += c;
            }
            if ts < first_ts {
                first_ts = ts;
            }
        }
    }

    if count < 2 {
        return (0.0, 0.0);
    }
    let duration = now_secs - first_ts;
    if duration > 0.0 {
        (total_tokens as f64 / duration, total_cost * 60.0 / duration)
    } else {
        (0.0, 0.0)
    }
}

/// Build the session list from agy's index plus Fleet's run records.
///
/// `conversations_dir` supplies a fallback activity time (the per-conversation
/// `.db` mtime) because agy leaves `last_modified_time` at Go's zero time until a
/// step lands. `is_alive` is injectable so tests decide which pids are running.
pub fn build_sessions(
    summaries: &[SummaryRow],
    conversations_dir: Option<&Path>,
    runs: &[RunRecord],
    is_alive: impl Fn(u32) -> bool,
) -> Vec<SessionInfo> {
    build_sessions_at(summaries, conversations_dir, runs, is_alive, now_secs())
}

/// Core of [`build_sessions`] with the wall clock injected so the trailing
/// 5-minute speed window and idle rate silencing are unit-testable.
fn build_sessions_at(
    summaries: &[SummaryRow],
    conversations_dir: Option<&Path>,
    runs: &[RunRecord],
    is_alive: impl Fn(u32) -> bool,
    now_secs: f64,
) -> Vec<SessionInfo> {
    let mut by_key: HashMap<String, Vec<&RunRecord>> = HashMap::new();
    for r in runs {
        by_key.entry(r.session_key()).or_default().push(r);
    }

    let mut sessions: Vec<SessionInfo> = Vec::new();
    for row in summaries {
        let db = conversations_dir.map(|d| d.join(format!("{}.db", row.conversation_id)));
        let file_mtime = db.as_deref().and_then(|p| {
            let wal = p.with_extension("db-wal");
            mtime_ms(p).max(mtime_ms(&wal))
        });
        let parent_session_id = Some(row.parent_conversation_id.trim().to_string())
            .filter(|p| !p.is_empty());
        let is_subagent = parent_session_id.is_some() || row.nesting_depth > 0;
        let agent_type = is_subagent
            .then(|| row.agent_name.trim().to_string())
            .filter(|a| !a.is_empty());
        let mut s = SessionInfo {
            id: row.conversation_id.clone(),
            workspace_path: row.workspace_path.clone().unwrap_or_default(),
            ai_title: Some(row.title.trim().to_string()).filter(|t| !t.is_empty()),
            last_message_preview: Some(row.preview.trim().to_string()).filter(|t| !t.is_empty()),
            last_activity_ms: row.last_modified_ms.or(file_mtime).unwrap_or(0),
            created_at_ms: db.as_deref().and_then(created_ms).unwrap_or(0),
            is_subagent,
            parent_session_id,
            agent_type,
            status: if row.status.contains("RUNNING") && !row.killed {
                SessionStatus::Active
            } else {
                SessionStatus::Idle
            },
            ..Default::default()
        };
        if let Some(db) = db.as_deref() {
            overlay_conversation(&mut s, &conversation_summary(db, &row.conversation_id), now_secs);
        }
        if let Some(rs) = by_key.remove(&row.conversation_id) {
            overlay_runs(&mut s, &rs, &is_alive, (now_secs * 1000.0) as u64);
        }
        sessions.push(s);
    }

    // Runs whose conversation is not (yet) in the index: a launch agy refused
    // before creating a conversation, or one whose row has not been flushed.
    for (key, rs) in by_key {
        let first = rs[0];
        let mut s = SessionInfo {
            id: key,
            workspace_path: first.meta.workspace.clone(),
            created_at_ms: first.meta.started_ms,
            last_activity_ms: first.meta.started_ms,
            ..Default::default()
        };
        overlay_runs(&mut s, &rs, &is_alive, (now_secs * 1000.0) as u64);
        sessions.push(s);
    }

    for s in &mut sessions {
        s.agent_source = SOURCE_NAME.to_string();
        s.jsonl_path = format!("{URI_PREFIX}{}", s.id);
        if s.workspace_name.is_empty() && !s.workspace_path.is_empty() {
            s.workspace_name = crate::session::workspace_name(&s.workspace_path);
        }
        if s.created_at_ms == 0 {
            s.created_at_ms = s.last_activity_ms;
        }
        // Drop live rates once a session is demonstrably idle or finished,
        // matching `session::scan::age_out_status` so ended turns never hold
        // phantom tok/s or $/min in fleet-wide totals.
        let age_secs = (now_secs - s.last_activity_ms as f64 / 1000.0).max(0.0);
        let silent = matches!(
            s.status,
            SessionStatus::Idle | SessionStatus::RateLimited | SessionStatus::ServerErrored
        ) || (matches!(
            s.status,
            SessionStatus::WaitingInput | SessionStatus::Delegating
        ) && age_secs >= 30.0);
        if silent {
            s.token_speed = 0.0;
            s.cost_speed_usd_per_min = 0.0;
        }
        s.agent_token_speed = s.token_speed;
        s.agent_last_activity_ms = s.last_activity_ms;
    }
    sessions.sort_by(|a, b| b.last_activity_ms.cmp(&a.last_activity_ms));
    sessions
}

/// Apply what the decoded conversation knows: token totals, cost, live speed
/// rates, the model of the latest generation, and the last decoded message as
/// the preview.
fn overlay_conversation(
    s: &mut SessionInfo,
    conv: &ConvSummary,
    now_secs: f64,
) {
    let (input, output) = conv.generations.totals();
    s.total_input_tokens = input;
    s.total_output_tokens = output;
    s.reasoning_output_tokens = conv.generations.rows.iter().map(|g| g.thinking_tokens).sum();
    s.total_cost_usd = conv
        .generations
        .rows
        .iter()
        .filter_map(generation_cost_usd)
        .sum();
    s.agent_total_cost_usd = s.total_cost_usd;
    let (token_speed, cost_speed_usd_per_min) =
        compute_rates_at(&conv.generations.rows, now_secs);
    s.token_speed = token_speed;
    s.agent_token_speed = token_speed;
    s.cost_speed_usd_per_min = cost_speed_usd_per_min;
    if let Some(m) = conv.generations.last_model() {
        s.model = Some(m.to_string());
    }
    if let Some(ms) = conv.generations.rows.iter().map(|g| g.timestamp_ms).max() {
        s.last_activity_ms = s.last_activity_ms.max(ms);
    }
    if let Some(preview) = conv.last_preview.clone() {
        s.last_message_preview = Some(preview);
    }
}

/// Plain text of a decoded message (user string content or assistant text
/// blocks), for the list preview.
fn message_preview(m: &Value) -> Option<String> {
    // Folded harness text (an injected SessionStart block) is not a preview.
    if m.get("isMeta").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let content = m.get("message")?.get("content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    let t = text.trim();
    (!t.is_empty()).then(|| t.chars().take(300).collect())
}

/// USD cost of one generation, `None` when its model has no known price
/// (unpriced is not free — callers must not fold it in as $0 silently).
pub fn generation_cost_usd(g: &crate::agy_conv::Generation) -> Option<f64> {
    let model = g.model.as_deref()?;
    crate::model_cost::agy_generation_cost_usd(
        model,
        g.timestamp_ms,
        g.input_tokens,
        g.output_tokens,
        g.cache_write_tokens,
        g.cache_read_tokens,
    )
}

/// Apply what Fleet's own runs know to a session row: liveness, model, and the
/// latest turn's outcome — its raw error verbatim on failure.
/// How long after a failed turn ends a retryable agy failure still marks the
/// session `ServerErrored` (and so eligible for auto-retry). Older failures stay
/// plain `Idle`: a conversation that broke days ago should not suddenly resume
/// itself the first time a build with this rule scans it.
const SERVER_ERROR_RETRY_WINDOW_MS: u64 = 6 * 3600 * 1000;

fn overlay_runs(
    s: &mut SessionInfo,
    runs: &[&RunRecord],
    is_alive: &impl Fn(u32) -> bool,
    now_ms: u64,
) {
    let Some(last) = runs.iter().max_by_key(|r| r.meta.started_ms) else {
        return;
    };
    s.fleet_spawned = true;
    if s.entrypoint.is_none() {
        let first = runs.iter().min_by_key(|r| r.meta.started_ms);
        s.entrypoint = first.and_then(|r| r.meta.entrypoint.clone()).or_else(|| {
            // Builds before the empty-entrypoint default recorded `None` for
            // every desktop/phone "new session" launch. A conversation whose
            // first turn Fleet started is Fleet's own either way.
            first
                .filter(|r| r.meta.kind == "new")
                .map(|_| crate::session_launch::NEW_SESSION_ENTRYPOINT.to_string())
        });
    }
    if s.model.is_none() {
        s.model = runs.iter().rev().find_map(|r| r.meta.model.clone());
    }
    if s.effort.is_none() {
        s.effort = runs.iter().rev().find_map(|r| r.meta.effort.clone());
    }
    let activity = last.meta.ended_ms.unwrap_or(last.meta.started_ms);
    s.last_activity_ms = s.last_activity_ms.max(activity);
    if s.workspace_path.is_empty() {
        s.workspace_path = last.meta.workspace.clone();
    }
    if s.ai_title.is_none() {
        let mut ordered: Vec<&RunRecord> = runs.to_vec();
        ordered.sort_by_key(|r| r.meta.started_ms);
        s.ai_title = ordered
            .into_iter()
            .map(|r| title_from_prompt(&r.meta.prompt))
            .find(|t| !t.is_empty());
    }

    let running = !last.ended() && last.meta.pid.is_some_and(is_alive);
    if running {
        s.pid = last.meta.pid;
        s.pid_precise = true;
        s.proc_alive = true;
        s.status = SessionStatus::Active;
        return;
    }
    if let Some(err) = last.error_text() {
        // A transient failure (stream cut, network drop, 5xx) hands the session
        // to the shared server-error retry scheduler; everything else stays Idle.
        let ended_ms = last.meta.ended_ms.unwrap_or(last.meta.started_ms);
        let retryable = agy_error_verdict(last, &err)
            == crate::session_probe::TailVerdict::ServerError;
        s.status = if retryable && now_ms.saturating_sub(ended_ms) < SERVER_ERROR_RETRY_WINDOW_MS {
            SessionStatus::ServerErrored
        } else {
            SessionStatus::Idle
        };
        s.last_turn_end = Some(TurnEnd::Failed);
        s.last_message_preview = Some(format_agy_error_preview(last, &err));
    } else if last.ended() {
        s.last_turn_end = Some(TurnEnd::Clean);
        if let Some(resp) = last.outcome.response.as_deref() {
            s.last_message_preview = Some(resp.chars().take(300).collect());
        }
        if !matches!(s.status, SessionStatus::Active) {
            s.status = SessionStatus::WaitingInput;
        }
    } else {
        // Not ended and the pid is gone: the turn died without a word.
        s.status = SessionStatus::Idle;
        s.last_turn_end = Some(TurnEnd::MidTurn);
    }
}

fn title_from_prompt(prompt: &str) -> String {
    let line = prompt.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("");
    line.chars().take(80).collect()
}

// ── detail messages ──────────────────────────────────────────────────────────

fn iso_ms(ms: u64) -> String {
    chrono::DateTime::from_timestamp_millis(ms as i64)
        .map(|t| t.to_rfc3339())
        .unwrap_or_default()
}

fn is_auth_error(err: &str) -> bool {
    let lower = err.to_ascii_lowercase();
    lower.contains("authentication failed")
        || lower.contains("authentication timed out")
        || lower.contains("authentication timeout")
        || lower.contains("authentication required")
        || lower.contains("unauthenticated")
        || lower.contains("not logged in")
}

/// What kind of failure an agy turn ended in. Structured signals
/// (`finished_reason`, the `AGY_ERROR` stderr JSON) win; error-text keywords
/// are only the fallback for turns that carry neither.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AgyFailure {
    /// Cut off by the user / Fleet (SIGINT, decision-card park).
    Interrupted,
    Auth,
    /// Quota / 429 / RESOURCE_EXHAUSTED.
    Quota,
    /// agy's model stream broke mid-turn ("The stream was interrupted…" with
    /// `finished_reason: error`).
    StreamBroken,
    /// The request never reached Google (DNS, refused, unreachable).
    Network,
    /// A transient server-side failure (5xx, overloaded, timeout).
    Server,
    Other,
}

fn agy_failure_kind(r: &RunRecord, err: &str) -> AgyFailure {
    let lower = err.trim().to_ascii_lowercase();
    let o = &r.outcome;
    let stream_broken_text = lower.contains("stream was interrupted");

    if o.finished_with("interrupted") || matches!(r.meta.exit_code, Some(130) | Some(-2)) {
        return AgyFailure::Interrupted;
    }
    if is_auth_error(&lower) {
        return AgyFailure::Auth;
    }
    if let Some(api) = &o.api_error {
        let status = api.status.as_deref().unwrap_or_default().to_ascii_uppercase();
        if api.error_code == Some(429) || status == "RESOURCE_EXHAUSTED" {
            return AgyFailure::Quota;
        }
        if api.error_code.is_some_and(|c| (500..600).contains(&c))
            || matches!(status.as_str(), "UNAVAILABLE" | "DEADLINE_EXCEEDED" | "INTERNAL")
            || api.retryable == Some(true)
        {
            return AgyFailure::Server;
        }
    }
    if stream_broken_text {
        // Without `finished_reason` (older agy) the same text is ambiguous;
        // only an explicit `error` reason proves the upstream broke.
        return if o.finished_with("error") {
            AgyFailure::StreamBroken
        } else {
            AgyFailure::Interrupted
        };
    }
    if lower == "interrupted"
        || lower.contains("cancelled")
        || lower.contains("canceled")
        || lower.contains("sigint")
    {
        return AgyFailure::Interrupted;
    }
    if lower.contains("rate limit")
        || lower.contains("resource_exhausted")
        || lower.contains("quota")
        || has_status_code(&lower, &[429])
    {
        return AgyFailure::Quota;
    }
    if lower.contains("no such host")
        || lower.contains("dial tcp")
        || lower.contains("connection refused")
        || lower.contains("network is unreachable")
        || lower.contains("no route to host")
        || lower.contains("tls handshake")
    {
        return AgyFailure::Network;
    }
    // Go net/http errors for a connection that dropped after it was
    // established (sleep/wake, Wi-Fi switch, proxy restart): the request died
    // mid-flight, so the turn is retryable just like a broken stream.
    if lower.contains("use of closed network connection")
        || lower.contains("write tcp")
        || lower.contains("read tcp")
        || lower.contains("broken pipe")
        || lower.contains("network is down")
        || lower.contains("client connection lost")
        || lower.contains("goaway")
        || lower.ends_with(": eof")
    {
        return AgyFailure::StreamBroken;
    }
    if has_status_code(&lower, &[500, 502, 503, 504])
        || lower.contains("overloaded")
        || lower.contains("unavailable")
        || lower.contains("timeout")
        || lower.contains("deadline exceeded")
        || lower.contains("stream closed")
        || lower.contains("connection reset")
        || lower.contains("unexpected eof")
    {
        return AgyFailure::Server;
    }
    AgyFailure::Other
}

/// Whether `text` holds one of `codes` as a standalone number — `code 503`,
/// `(503)`, `HTTP 503:` — not as a digit run inside an id like `…-8503-…`.
fn has_status_code(text: &str, codes: &[u16]) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let glued = |b: u8| b.is_ascii_alphanumeric() || b == b'-' || b == b'_';
        let before_ok = start == 0 || !glued(bytes[start - 1]);
        let after_ok = i == bytes.len() || !glued(bytes[i]);
        if before_ok && after_ok {
            if let Ok(n) = text[start..i].parse::<u16>() {
                if codes.contains(&n) {
                    return true;
                }
            }
        }
    }
    false
}

/// `Resets in 119h44m28s` → seconds.
fn parse_resets_in_secs(err: &str) -> Option<u64> {
    let rest = &err[err.find("Resets in ")? + "Resets in ".len()..];
    let mut total = 0u64;
    let mut num = 0u64;
    let mut seen = false;
    for c in rest.chars() {
        if let Some(d) = c.to_digit(10) {
            num = num * 10 + u64::from(d);
            continue;
        }
        let mult = match c {
            'd' => 86_400,
            'h' => 3_600,
            'm' => 60,
            's' => 1,
            _ => break,
        };
        total += num * mult;
        num = 0;
        seen = true;
    }
    seen.then_some(total)
}

/// One-line Chinese explanation of a failure, `None` when the raw text is the
/// best we have.
fn agy_failure_summary(r: &RunRecord, err: &str) -> Option<String> {
    Some(match agy_failure_kind(r, err) {
        AgyFailure::Auth => "agy 认证已失效，请运行 agy 重新登录".to_string(),
        AgyFailure::Quota => match parse_resets_in_secs(err) {
            Some(secs) => {
                let at_ms = r.meta.ended_ms.unwrap_or(r.meta.started_ms) + secs * 1000;
                let at = chrono::DateTime::from_timestamp_millis(at_ms as i64)
                    .map(|t| t.with_timezone(&chrono::Local).format("%m-%d %H:%M").to_string())
                    .unwrap_or_default();
                format!("agy 额度已用完，预计 {at} 恢复")
            }
            None => "agy 额度已用完或被限流".to_string(),
        },
        AgyFailure::StreamBroken => "agy 与模型服务的连接中途断开，可重试".to_string(),
        AgyFailure::Network => "agy 连不上 Google 服务（网络/DNS 失败），可重试".to_string(),
        AgyFailure::Server => "agy 模型服务暂时出错，可重试".to_string(),
        AgyFailure::Interrupted => "agy 本轮已被中断".to_string(),
        AgyFailure::Other => return None,
    })
}

fn format_agy_error_preview(r: &RunRecord, err: &str) -> String {
    agy_failure_summary(r, err).unwrap_or_else(|| format!("agy: {err}"))
}

fn format_agy_error_detail(r: &RunRecord, err: &str) -> String {
    match agy_failure_kind(r, err) {
        AgyFailure::Auth => format!(
            "agy 认证已失效或超时，请在终端运行 `agy` 完成 Google 账号登录后重试。\n\n原始错误：agy error: {err}"
        ),
        _ => match agy_failure_summary(r, err) {
            Some(summary) => format!("{summary}。\n\n原始错误：agy error: {err}"),
            None => format!("agy error: {err}"),
        },
    }
}

fn message_timestamp_ms(m: &Value) -> Option<u64> {
    let ts = m.get("timestamp").and_then(Value::as_str)?.trim();
    if ts.is_empty() {
        return None;
    }
    let dt = chrono::DateTime::parse_from_rfc3339(ts).ok()?;
    u64::try_from(dt.timestamp_millis()).ok()
}

fn run_result_message(r: &RunRecord) -> Option<Value> {
    let text = match r.error_text() {
        Some(err) => format_agy_error_detail(r, &err),
        None => r.outcome.response.clone()?,
    };
    let ts = iso_ms(r.meta.ended_ms.unwrap_or(r.meta.started_ms));
    Some(json!({
        "type": "assistant",
        "uuid": format!("agy-run:{}:result", r.meta.run_id),
        "timestamp": ts,
        "message": { "role": "assistant", "content": [{ "type": "text", "text": text }] },
    }))
}

/// The detail transcript of an agy session, Claude-shaped so every client
/// renders it as-is.
///
/// - With decoded steps (`conv`), they are the transcript; Fleet's run records
///   only add the error of a turn agy failed (those never become steps), placed
///   in timestamp order so an older failure never appears below a newer turn.
/// - Without steps — a conversation agy refused, or one whose database is
///   empty or in a shape the decoder skips — the transcript is rebuilt from
///   agy's prompt history plus Fleet's runs (prompt and raw outcome), so the
///   user still sees what was asked and what came back.
///
/// Rows Fleet itself wrote as prompts (a parked card's resume prompt, a watch
/// fire, a handoff) are tagged with `fleetEvent` exactly as the Claude, Codex
/// and dsh sources do, so they render as collapsed event cards instead of raw
/// user bubbles.
pub fn detail_messages(
    key: &str,
    conv: Option<&crate::agy_conv::Conversation>,
    history: &[HistoryEntry],
    runs: &[RunRecord],
) -> Vec<Value> {
    let mut out = assemble_detail(key, conv, history, runs);
    out.iter_mut().for_each(crate::fleet_event::annotate);
    out
}

fn assemble_detail(
    key: &str,
    conv: Option<&crate::agy_conv::Conversation>,
    history: &[HistoryEntry],
    runs: &[RunRecord],
) -> Vec<Value> {
    let runs: Vec<&RunRecord> = runs.iter().filter(|r| r.session_key() == key).collect();
    if let Some(c) = conv.filter(|c| !c.messages.is_empty()) {
        let mut out = c.messages.clone();
        let mut failed: Vec<(u64, Value)> = runs
            .iter()
            .filter(|r| r.error_text().is_some())
            .filter_map(|r| {
                let ts = r.meta.ended_ms.unwrap_or(r.meta.started_ms);
                run_result_message(r).map(|m| (ts, m))
            })
            .collect();
        failed.sort_by_key(|(ts, _)| *ts);
        for (err_ts, msg) in failed {
            let pos = out
                .iter()
                .position(|m| message_timestamp_ms(m).is_some_and(|t| t > err_ts));
            match pos {
                Some(idx) => out.insert(idx, msg),
                None => out.push(msg),
            }
        }
        return out;
    }

    // (timestamp, message) pairs, merged by time.
    let mut items: Vec<(u64, Value)> = Vec::new();
    let prompts: Vec<&HistoryEntry> = history.iter().filter(|h| h.conversation_id == key).collect();
    for h in &prompts {
        items.push((
            h.timestamp_ms,
            json!({
                "type": "user",
                "uuid": format!("agy:{key}:history:{}", h.timestamp_ms),
                "timestamp": iso_ms(h.timestamp_ms),
                "message": { "role": "user", "content": h.display },
            }),
        ));
    }
    for r in &runs {
        // agy may log a Fleet-sent prompt to its history too; show it once.
        let in_history = prompts.iter().any(|h| {
            h.display.trim() == r.meta.prompt.trim()
                && h.timestamp_ms.abs_diff(r.meta.started_ms) < 120_000
        });
        if !r.meta.prompt.is_empty() && !in_history {
            items.push((
                r.meta.started_ms,
                json!({
                    "type": "user",
                    "uuid": format!("agy-run:{}:prompt", r.meta.run_id),
                    "timestamp": iso_ms(r.meta.started_ms),
                    "message": { "role": "user", "content": r.meta.prompt },
                }),
            ));
        }
        if let Some(m) = run_result_message(r) {
            items.push((r.meta.ended_ms.unwrap_or(r.meta.started_ms) + 1, m));
        }
    }
    items.sort_by_key(|(t, _)| *t);
    let mut out: Vec<Value> = items.into_iter().map(|(_, m)| m).collect();
    if conv.is_some_and(|c| c.steps_skipped > 0) {
        out.insert(
            0,
            json!({
                "type": "assistant",
                "uuid": format!("agy:{key}:unsupported"),
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "text",
                        "text": "这个 agy 会话的步骤存储格式 Fleet 还读不懂，下面只列出提示词和 Fleet 发起轮次的结果。\n\n\
                                 This agy conversation stores its steps in a format Fleet cannot \
                                 decode yet; only the prompts and the outcome of Fleet-started turns \
                                 are shown.",
                    }],
                },
            }),
        );
    }
    out
}

/// Change fingerprint of everything the detail transcript is built from: the
/// conversation database (+WAL), agy's prompt history and Fleet's run records
/// for the session. Never 0 — 0 is the "start from the beginning" offset
/// clients seed poll-type sources with.
#[cfg(test)]
fn detail_fingerprint(key: &str, db: Option<&Path>, history: Option<&Path>, runs: &[RunRecord]) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(db) = db {
        db_fingerprint(db).hash(&mut h);
    }
    if let Some(p) = history {
        stat_pair(p).hash(&mut h);
    }
    for r in runs.iter().filter(|r| r.session_key() == key) {
        r.meta.run_id.hash(&mut h);
        r.meta.ended_ms.hash(&mut h);
        r.outcome.status.hash(&mut h);
        r.outcome.conversation_id.hash(&mut h);
    }
    (h.finish() & crate::agent_source::JS_SAFE_CURSOR_MASK) | 1
}

/// Fast change fingerprint for `tail_cursor`: hashes the conversation DB (+WAL),
/// `history.jsonl`, and only the run files belonging to `key` (statting `.json`
/// and `.out` instead of reading every unrelated run in `~/.fleet/agy-runs`).
fn fast_detail_fingerprint(
    key: &str,
    db: Option<&Path>,
    history: Option<&Path>,
    runs_dir: Option<&Path>,
) -> u64 {
    use std::hash::{Hash as _, Hasher as _};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    if let Some(db) = db {
        db_fingerprint(db).hash(&mut h);
    }
    if let Some(p) = history {
        stat_pair(p).hash(&mut h);
    }
    if let Some(dir) = runs_dir {
        let mut matched: Vec<(String, (u64, u64), (u64, u64))> = std::fs::read_dir(dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
            .map(|e| e.path())
            .filter(|p| p.extension().is_some_and(|x| x == "json"))
            .filter_map(|p| {
                let raw = std::fs::read(&p).ok()?;
                let meta: RunMeta = serde_json::from_slice(&raw).ok()?;
                let belongs = meta.conversation_id.as_deref() == Some(key)
                    || key
                        .strip_prefix(RUN_ID_PREFIX)
                        .is_some_and(|rid| rid == meta.run_id)
                    || meta.conversation_id.as_deref().is_none_or(str::is_empty);
                if !belongs {
                    return None;
                }
                Some((meta.run_id, stat_pair(&p), stat_pair(&p.with_extension("out"))))
            })
            .collect();
        matched.sort_by(|a, b| a.0.cmp(&b.0));
        matched.hash(&mut h);
    }
    (h.finish() & crate::agent_source::JS_SAFE_CURSOR_MASK) | 1
}

/// Tail window re-sent when the fingerprint changes; clients dedup by uuid.
const TAIL_WINDOW: usize = 60;

// ── launch ───────────────────────────────────────────────────────────────────

/// Build agy's headless argv. The prompt is `-p`'s value (Go's flag parser
/// takes the next argument verbatim, so a prompt starting with `-` is safe).
///
/// `--dangerously-skip-permissions` is passed (the user's call, 2026-12-01).
/// Headless agy cannot prompt, so every call that needs a permission with no
/// allow rule is auto-denied — and a denial ends the whole turn on the spot,
/// with no further model call, even when the prompt says to carry on after a
/// failure (measured on agy 1.5.12). In practice that was `read_file` outside
/// the workspace: pasted screenshots under `~/.fleet/user-attachments`, skills
/// under `~/.gemini/skills`. Five desktop-started sessions died that way in
/// one afternoon. The gate bought nothing in exchange: in agy's default mode a
/// headless turn already runs every shell command without asking — `ls`,
/// `sed -i` and an `rm` of a file outside the workspace all ran — so `cat`
/// reached anything `read_file` was refused.
/// The alternatives were measured the same day and rejected: `--mode auto`
/// (prompt on irreversible actions) is not available on every account and
/// silently falls back to the default mode; `--mode accept-edits` denies every
/// command, `ls` included, and ends the turn with no output. A per-launch
/// `permissions.deny` rule (`command(rm *)`) does block a command while the
/// turn goes on, so a deny list is possible; it is deliberately not used —
/// Fleet-run agy stays unrestricted and relies on the audit trail.
///
/// Why there is no guard hook (observed on agy 1.5.12, 2026-12-01): hooks only
/// come from the global `hooks.json` (no per-launch flag), and a `PreToolUse`
/// answer of `{}` is treated as a deny, not a pass — so a global gate would
/// change every agy session the user opens by hand. Shell commands are audited
/// after the fact from the decoded transcript instead (`audit.rs`,
/// `run_command`), which is what `fleet guard` amounts to in its default
/// audit-only mode.
pub fn build_args(
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    conversation: Option<&str>,
) -> Vec<String> {
    let mut args = vec![
        "-p".to_string(),
        prompt.to_string(),
        "--output-format".to_string(),
        "stream-json".to_string(),
        "--settings".to_string(),
        launch_settings().to_string(),
        "--dangerously-skip-permissions".to_string(),
    ];
    if let Some(m) = model_arg(model) {
        args.push("--model".to_string());
        args.push(m);
    }
    if let Some(e) = effort.map(str::trim).filter(|e| !e.is_empty()) {
        args.push("--effort".to_string());
        args.push(e.to_string());
    }
    if let Some(c) = conversation.map(str::trim).filter(|c| !c.is_empty()) {
        args.push("--conversation".to_string());
        args.push(c.to_string());
    }
    args
}

/// Per-launch agy settings (`--settings`, never saved to agy's settings.json,
/// so a hand-opened agy is untouched).
///
/// Headless agy cannot prompt, so every MCP call without an allow rule is
/// auto-denied — observed on agy 1.5.12: `fleet__set_session_title` came back
/// "user denied permission for mcp(fleet/fleet__set_session_title)", with agy's
/// own hint to add an allow rule under `permissions.allow`. Without this rule
/// no Fleet tool (decision cards, spawn, watch, handoff…) works in an agy turn
/// Fleet started. Only Fleet's own server is allowed.
fn launch_settings() -> Value {
    json!({
        "permissions": {
            "allow": [format!("mcp({}/*)", crate::agy_hooks::MCP_SERVER_KEY)]
        }
    })
}

struct Launch<'a> {
    kind: &'static str,
    workspace: &'a str,
    prompt: &'a str,
    model: Option<&'a str>,
    effort: Option<&'a str>,
    conversation: Option<&'a str>,
    entrypoint: Option<&'a str>,
}

/// Start one headless agy turn. Returns the pid and the session key the turn
/// is listed under, plus the reaper's join point via `on_exit`.
fn launch(
    l: Launch<'_>,
    on_exit: Box<dyn FnOnce(bool) + Send>,
) -> Result<SpawnSessionResponse, String> {
    let prompt = l.prompt.trim();
    if prompt.is_empty() {
        return Err("prompt is required".to_string());
    }
    let workspace = crate::session_launch::normalize_workspace_path(l.workspace)?;
    if !Path::new(&workspace).is_dir() {
        return Err(format!("Workspace directory not found: {workspace}"));
    }
    let agy = find_agy_binary()
        .ok_or_else(|| "Antigravity CLI (`agy`) not found on this machine".to_string())?;
    let dir = runs_dir().ok_or_else(|| "no fleet dir".to_string())?;
    std::fs::create_dir_all(&dir).map_err(|e| format!("create {}: {e}", dir.display()))?;
    prune_runs(&dir);

    let run_id = uuid::Uuid::new_v4().to_string();
    let mut meta = RunMeta {
        run_id: run_id.clone(),
        kind: l.kind.to_string(),
        workspace: workspace.clone(),
        prompt: prompt.chars().take(RUN_PROMPT_CAP).collect(),
        model: l.model.map(str::trim).filter(|m| !m.is_empty()).map(str::to_string),
        effort: l.effort.map(str::trim).filter(|e| !e.is_empty()).map(str::to_string),
        started_ms: now_ms(),
        pid: None,
        conversation_id: l.conversation.map(str::to_string),
        ended_ms: None,
        exit_code: None,
        entrypoint: l.entrypoint.map(str::to_string),
        settled_clean: false,
    };
    write_meta(&dir, &meta)?;
    let out_path = dir.join(format!("{run_id}.out"));
    let err_path = dir.join(format!("{run_id}.err"));
    let stdout = std::fs::File::create(&out_path)
        .map_err(|e| format!("create {}: {e}", out_path.display()))?;
    let stderr = std::fs::File::create(&err_path)
        .map_err(|e| format!("create {}: {e}", err_path.display()))?;

    let args = build_args(prompt, l.model, l.effort, l.conversation);
    crate::log_debug(&format!(
        "agy launch: {} {} (cwd={workspace}, run={run_id}, model={:?}, conversation={:?})",
        agy.display(),
        l.kind,
        l.model,
        l.conversation
    ));
    let mut cmd = crate::process_util::command(&agy);
    cmd.args(&args)
        .current_dir(&workspace)
        .stdin(std::process::Stdio::null())
        // Files, not pipes: the turn must survive the Fleet app quitting.
        .stdout(std::process::Stdio::from(stdout))
        .stderr(std::process::Stdio::from(stderr));
    crate::process_util::detach_process_group(&mut cmd);
    apply_launch_env(&mut cmd, &run_id, l.conversation);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = format!("spawn agy failed: {e}");
            if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&err_path) {
                let _ = writeln!(f, "{msg}");
            }
            meta.ended_ms = Some(now_ms());
            meta.exit_code = Some(-1);
            let _ = write_meta(&dir, &meta);
            return Err(msg);
        }
    };
    let pid = child.id();
    update_meta(&dir, &run_id, |m| m.pid = Some(pid));

    let reaper_dir = dir.clone();
    let reaper_run = run_id.clone();
    let reaper_out = out_path.clone();
    std::thread::spawn(move || {
        let status = child.wait();
        let code = status.as_ref().ok().and_then(|s| s.code());
        let outcome = std::fs::read_to_string(&reaper_out)
            .map(|t| parse_run_output(&t))
            .unwrap_or_default();
        let mut settled_clean = false;
        update_meta(&reaper_dir, &reaper_run, |m| {
            if m.settled_clean {
                settled_clean = true;
                return;
            }
            m.ended_ms = Some(now_ms());
            m.exit_code = code.or(Some(-1));
            if m.conversation_id.is_none() {
                m.conversation_id = outcome.conversation_id.clone();
            }
        });
        on_exit(settled_clean || (code == Some(0) && !outcome.failed()));
    });

    // Wait for agy to name the conversation, or to end the turn without one.
    let deadline = Instant::now() + CONVERSATION_ID_TIMEOUT;
    let mut key = l.conversation.map(str::to_string);
    while key.is_none() && Instant::now() < deadline {
        let outcome = read_outcome(&out_path);
        if let Some(id) = outcome.conversation_id {
            update_meta(&dir, &run_id, |m| m.conversation_id = Some(id.clone()));
            key = Some(id);
            break;
        }
        if outcome.status.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let session_id = key.unwrap_or_else(|| format!("{RUN_ID_PREFIX}{run_id}"));
    crate::launch_spec::record(&session_id, l.model, l.effort);
    Ok(SpawnSessionResponse {
        pid,
        session_id: Some(session_id),
    })
}

/// Identity and tool-discovery env for a Fleet-launched agy process.
///
/// Inherited session ids are cleared first (the spawner may itself be a Fleet
/// session, and its id would otherwise win in
/// [`crate::codex_launch::resolve_fleet_session_id_from_env`] inside agy's MCP
/// children). `HOME` is pinned and `PATH` is augmented with `~/.fleet/bin`,
/// Homebrew, and common user tool dirs — matching Claude and Codex launches so
/// a GUI-launched Fleet app's minimal `PATH` never strands `fleet`, `brew`, or
/// user-installed tools inside agy turns. The run id is always set — the
/// conversation id of a new turn does not exist yet — and a resume also carries
/// the conversation as `FLEET_SESSION_ID`.
fn apply_launch_env(cmd: &mut std::process::Command, run_id: &str, conversation: Option<&str>) {
    cmd.env_remove("FLEET_SESSION_ID");
    cmd.env_remove("CLAUDE_CODE_SESSION_ID");
    if let Some(home) = crate::session::real_home_dir() {
        cmd.env("HOME", home);
    }
    let front: Vec<PathBuf> = crate::fleet_cli::fleet_bin_dir().into_iter().collect();
    cmd.env(
        "PATH",
        crate::session_launch::augmented_path_with_front(&front),
    );
    cmd.env(crate::agy_hooks::RUN_ENV, run_id);
    cmd.env("FLEET_AGENT_SOURCE", SOURCE_NAME);
    if let Some(c) = conversation.map(str::trim).filter(|c| !c.is_empty()) {
        cmd.env("FLEET_SESSION_ID", c);
    }
}

/// Every Fleet run record on this machine, oldest first.
pub fn runs() -> Option<Vec<RunRecord>> {
    cached_runs().map(|r| r.records.clone())
}

/// [`runs`] without the copy, from the process-wide record cache.
fn cached_runs() -> Option<std::sync::Arc<run_cache::Runs>> {
    runs_dir().map(|d| run_cache::runs(&d))
}

/// The session a Fleet-launched agy process belongs to, from the run id Fleet
/// put in its env: the conversation once agy has named it, the run's own key
/// before that. `None` for an unknown run.
pub fn session_id_for_run(run_id: &str) -> Option<String> {
    if run_id.is_empty() || run_id.contains(['/', '\\']) || run_id.contains("..") {
        return None;
    }
    let dir = runs_dir()?;
    let meta: RunMeta =
        serde_json::from_slice(&std::fs::read(dir.join(format!("{run_id}.json"))).ok()?).ok()?;
    let out = std::fs::read_to_string(dir.join(format!("{run_id}.out"))).unwrap_or_default();
    let record = RunRecord {
        meta,
        outcome: parse_run_output(&out),
        stderr_tail: None,
    };
    Some(record.session_key())
}

/// Fleet's own turns of one agy session, oldest first.
fn runs_of(runs: &[RunRecord], session_id: &str) -> Vec<RunRecord> {
    runs.iter().filter(|r| r.session_key() == session_id).cloned().collect()
}

/// The workspace of an agy session Fleet has driven — started, or resumed at
/// least once — from its run records. `None` for a conversation Fleet never
/// ran a turn of (one the user only ever opened in agy's own TUI): that is the
/// Fleet-owned gate of follow-up queues and parked cards, and agy keeps no
/// other record Fleet can read ownership from.
pub fn fleet_owned_cwd(session_id: &str) -> Option<String> {
    fleet_owned_cwd_in(&cached_runs()?.records, session_id)
}

fn fleet_owned_cwd_in(runs: &[RunRecord], session_id: &str) -> Option<String> {
    if session_id.trim().is_empty() {
        return None;
    }
    runs_of(runs, session_id)
        .into_iter()
        .max_by_key(|r| r.meta.started_ms)
        .map(|r| r.meta.workspace)
        .filter(|w| !w.trim().is_empty())
}

/// Pid of a Fleet-started agy turn of this session that is still running.
/// agy turns carry no `--resume <id>` in their argv and are not in the launch
/// registry's pid column, so the Claude/Codex lookups never find them.
pub fn live_turn_pid(session_id: &str) -> Option<u32> {
    live_turn_pid_in(
        &cached_runs()?.records,
        session_id,
        &crate::session::is_process_alive,
    )
}

fn live_turn_pid_in(
    runs: &[RunRecord],
    session_id: &str,
    is_alive: &impl Fn(u32) -> bool,
) -> Option<u32> {
    runs_of(runs, session_id)
        .into_iter()
        .filter(|r| !r.ended())
        .filter_map(|r| r.meta.pid)
        .find(|pid| is_alive(*pid))
}

/// Probe result for a single agy session, consumed by [`crate::session_probe`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgyProbe {
    /// Whether the session has a turn currently in flight (a live Fleet run pid
    /// or agy's summary table reporting `RUNNING` and not killed).
    pub running: bool,
    /// How the latest turn ended (or `InFlight` while still running / crashed).
    pub tail: crate::session_probe::TailVerdict,
    /// Epoch ms of the latest activity / turn end.
    pub mtime_ms: Option<u64>,
}

/// Whether `session_id` names a known agy session (either a Fleet-launched run
/// or a conversation on disk under `~/.gemini/antigravity-cli`).
pub fn is_known_session(session_id: &str) -> bool {
    let id = session_id.trim();
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return false;
    }
    if agy_home().is_some_and(|h| {
        h.join("conversations").join(format!("{id}.db")).is_file()
            || read_summary_row(&h.join("conversation_summaries.db"), id).is_some()
    }) {
        return true;
    }
    runs_dir().is_some_and(|d| !load_runs_for_session(&d, id).is_empty())
}

/// How long a conversation DB and run `.out` must stay quiet after a terminal
/// `PLANNER_RESPONSE`/`FINISH` step before a still-alive `agy` process is
/// treated as a post-interrupt zombie that missed its own exit.
const STUCK_FINISH_GRACE_MS: u64 = 15_000;

/// Detect a Fleet-started `agy` run whose headless CLI process hung after an
/// upstream stream interruption while agy's backend finished the turn in the
/// conversation DB. Returns the terminal step's timestamp when all guards pass:
///
/// 1. The conversation's last step settled as a terminal assistant turn (no
///    pending tool calls) *after* this run started (not a prior turn's tail).
/// 2. Neither the DB/WAL nor the run's `.out` has been modified for at least
///    [`STUCK_FINISH_GRACE_MS`], so a normally exiting turn settles on its own.
fn stuck_finished_turn_ms(
    last: &RunRecord,
    conv_tail_end_ms: Option<u64>,
    db_mtime_ms: Option<u64>,
    out_mtime_ms: Option<u64>,
    now: u64,
) -> Option<u64> {
    let turn_end = conv_tail_end_ms?;
    if turn_end <= last.meta.started_ms {
        return None;
    }
    let newest = turn_end
        .max(db_mtime_ms.unwrap_or(0))
        .max(out_mtime_ms.unwrap_or(0));
    if now.saturating_sub(newest) < STUCK_FINISH_GRACE_MS {
        return None;
    }
    Some(turn_end)
}

/// True when a subagent of `conv_id` that was active during this run is still
/// mid-turn.
///
/// `invoke_subagent` children run inside the same `agy -p` process, which
/// stays alive after the main turn's final reply until every child reports
/// back (agy 1.5.0 changelog; measured on 1.5.31: 65s of silence on the main
/// conversation's DB and stdout, then the child's message and a SUCCESS
/// result). The children write only their own DBs, so the stuck-turn check
/// must not read that silence as a hung process — on 2026-12-16 it SIGTERMed
/// two runs of one session 25–30s after the main turn ended and every child
/// died mid-task.
///
/// agy's `subagents/*.json` state stays `SUBAGENT_STATE_ALIVE` even after a
/// child finishes, so the child's own conversation tail is the signal. A child
/// whose DB was last written before this run started is left over from an
/// earlier (killed) run and is ignored, so it cannot pin later runs forever.
fn has_unsettled_subagent(agy_home: &Path, conv_id: &str, run_started_ms: u64) -> bool {
    let dir = agy_home
        .join("brain")
        .join(conv_id)
        .join(".system_generated")
        .join("subagents");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return false;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let child = std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .and_then(|v| v.get("conversationId").and_then(Value::as_str).map(str::to_string))
            .or_else(|| path.file_stem().and_then(|s| s.to_str()).map(str::to_string));
        let Some(child) = child else { continue };
        if child.is_empty() || child.contains(['/', '\\']) || child.contains("..") {
            continue;
        }
        let db = agy_home.join("conversations").join(format!("{child}.db"));
        if !db.is_file() {
            continue;
        }
        let last_write = mtime_ms(&db).max(mtime_ms(&wal_path(&db))).unwrap_or(0);
        if last_write < run_started_ms {
            continue;
        }
        if conversation_summary(&db, &child).tail_turn_ended_ms.is_none() {
            return true;
        }
    }
    false
}

/// Persist a clean close-out for a stuck-but-finished run *before* killing its
/// hung CLI process so a trailing `error: interrupted` from SIGTERM/SIGKILL
/// never turns a completed turn into a failure.
fn settle_stuck_run_on_disk(
    runs_dir: &Path,
    run_id: &str,
    session_id: &str,
    pid: u32,
    turn_end_ms: u64,
) {
    update_meta(runs_dir, run_id, |m| {
        m.settled_clean = true;
        m.ended_ms.get_or_insert(turn_end_ms);
        m.exit_code = Some(0);
        if m.conversation_id.is_none() {
            m.conversation_id = Some(session_id.to_string());
        }
    });
    crate::log_debug(&format!(
        "agy: settling stuck finished run {run_id} (session {session_id}, pid {pid}, turn_end_ms={turn_end_ms})"
    ));
    let _ = crate::session::kill_pid_impl(pid);
}

/// Probe one agy session without running a full scan. Returns `None` when
/// `session_id` does not belong to agy.
pub fn probe_session(session_id: &str) -> Option<AgyProbe> {
    let id = session_id.trim();
    if id.is_empty() || id.contains(['/', '\\']) || id.contains("..") {
        return None;
    }
    let dir = runs_dir();
    let home = agy_home();
    let (probe, stuck) = probe_session_at(
        id,
        dir.as_deref(),
        home.as_deref(),
        &crate::session::is_process_alive,
        now_ms(),
        crate::codex_source::session_has_pending_decision(id),
    );
    if let (Some(d), Some((run_id, pid, turn_end_ms))) = (dir.as_deref(), stuck) {
        settle_stuck_run_on_disk(d, &run_id, id, pid, turn_end_ms);
    }
    probe
}

fn load_runs_for_session(dir: &Path, session_id: &str) -> Vec<(RunRecord, Option<u64>)> {
    let runs = run_cache::runs(dir);
    runs.records
        .iter()
        .zip(&runs.out_mtime_ms)
        .filter(|(r, _)| r.session_key() == session_id)
        .map(|(r, m)| (r.clone(), *m))
        .collect()
}

fn agy_error_verdict(r: &RunRecord, err: &str) -> crate::session_probe::TailVerdict {
    use crate::session_probe::TailVerdict;
    match agy_failure_kind(r, err) {
        AgyFailure::Interrupted => TailVerdict::Interrupted,
        AgyFailure::Quota => TailVerdict::RateLimited,
        AgyFailure::StreamBroken | AgyFailure::Network | AgyFailure::Server => {
            TailVerdict::ServerError
        }
        AgyFailure::Auth | AgyFailure::Other => {
            TailVerdict::Fatal(crate::process_util::truncate_chars(err.trim(), 200))
        }
    }
}

#[cfg(test)]
fn probe_session_in(
    session_id: &str,
    runs_dir: Option<&Path>,
    home: Option<&Path>,
    is_alive: &impl Fn(u32) -> bool,
) -> Option<AgyProbe> {
    probe_session_at(session_id, runs_dir, home, is_alive, now_ms(), false).0
}

fn probe_session_at(
    session_id: &str,
    runs_dir: Option<&Path>,
    home: Option<&Path>,
    is_alive: &impl Fn(u32) -> bool,
    now: u64,
    has_pending_decision: bool,
) -> (Option<AgyProbe>, Option<(String, u32, u64)>) {
    use crate::session_probe::TailVerdict;

    let matched_runs = runs_dir
        .map(|d| load_runs_for_session(d, session_id))
        .unwrap_or_default();
    let summary = home.and_then(|h| read_summary_row(&h.join("conversation_summaries.db"), session_id));
    let db_path = home
        .map(|h| h.join("conversations").join(format!("{session_id}.db")))
        .filter(|p| p.is_file());
    let db_mtime = db_path.as_deref().and_then(|p| {
        let wal = p.with_extension("db-wal");
        mtime_ms(p).max(mtime_ms(&wal))
    });

    if let Some((last, out_mtime)) = matched_runs.last() {
        let running = !last.ended() && last.meta.pid.is_some_and(is_alive);
        if running {
            if !has_pending_decision {
                let conv_tail_end_ms = db_path
                    .as_deref()
                    .and_then(|p| conversation_summary(p, session_id).tail_turn_ended_ms);
                if let Some(turn_end_ms) =
                    stuck_finished_turn_ms(last, conv_tail_end_ms, db_mtime, *out_mtime, now)
                        .filter(|_| {
                            !home.is_some_and(|h| {
                                has_unsettled_subagent(h, session_id, last.meta.started_ms)
                            })
                        })
                {
                    let stuck = last
                        .meta
                        .pid
                        .map(|pid| (last.meta.run_id.clone(), pid, turn_end_ms));
                    return (
                        Some(AgyProbe {
                            running: false,
                            tail: TailVerdict::Ended,
                            mtime_ms: Some(turn_end_ms),
                        }),
                        stuck,
                    );
                }
            }
            return (
                Some(AgyProbe {
                    running: true,
                    tail: TailVerdict::InFlight,
                    mtime_ms: out_mtime.or(Some(last.meta.started_ms)),
                }),
                None,
            );
        }
        let run_mtime = last
            .meta
            .ended_ms
            .or(*out_mtime)
            .or(Some(last.meta.started_ms));
        // If the user later continued this conversation in agy's own TUI and it
        // is actively running now, respect the newer summary state.
        if let Some(row) = summary.as_ref() {
            let summary_running = row.status.contains("RUNNING") && !row.killed;
            let summary_mtime = row.last_modified_ms.max(db_mtime);
            if summary_running && summary_mtime > run_mtime {
                return (
                    Some(AgyProbe {
                        running: true,
                        tail: TailVerdict::InFlight,
                        mtime_ms: summary_mtime,
                    }),
                    None,
                );
            }
        }
        if let Some(err) = last.error_text() {
            return (
                Some(AgyProbe {
                    running: false,
                    tail: agy_error_verdict(last, &err),
                    mtime_ms: run_mtime,
                }),
                None,
            );
        }
        if last.ended() {
            return (
                Some(AgyProbe {
                    running: false,
                    tail: TailVerdict::Ended,
                    mtime_ms: run_mtime,
                }),
                None,
            );
        }
        // Not ended and pid is gone: the turn died mid-flight without writing a result.
        return (
            Some(AgyProbe {
                running: false,
                tail: TailVerdict::InFlight,
                mtime_ms: run_mtime,
            }),
            None,
        );
    }

    // No Fleet run records (expired or started in agy's own TUI): fall back to
    // agy's conversation database and summary index.
    if summary.is_none() && db_path.is_none() {
        return (None, None);
    }
    let summary_running = summary
        .as_ref()
        .is_some_and(|r| r.status.contains("RUNNING") && !r.killed);
    let mtime = summary
        .as_ref()
        .and_then(|r| r.last_modified_ms)
        .max(db_mtime);
    (
        Some(AgyProbe {
            running: summary_running,
            tail: if summary_running {
                TailVerdict::InFlight
            } else {
                TailVerdict::Ended
            },
            mtime_ms: mtime,
        }),
        None,
    )
}

/// Close out run records whose process is gone but whose end was never
/// written. The reaper thread lives in the process that launched the turn, so a
/// turn started by a short-lived `fleet` CLI loses its reaper the moment the CLI
/// exits. The end time is the output file's mtime (the last thing agy wrote);
/// the exit code is inferred from the stream — 0 for a clean `result`, 1 for a
/// failed one, -1 when agy died without one — since the real code is
/// unrecoverable once nobody waited on the process.
fn settle_orphan_runs(dir: &Path, runs: &mut [RunRecord], is_alive: &impl Fn(u32) -> bool) {
    for r in runs.iter_mut() {
        let Some(pid) = r.meta.pid else { continue };
        if r.meta.ended_ms.is_some() || is_alive(pid) {
            continue;
        }
        let ended = mtime_ms(&dir.join(format!("{}.out", r.meta.run_id))).unwrap_or_else(now_ms);
        let code = match &r.outcome {
            o if o.status.is_none() => -1,
            o if o.failed() => 1,
            _ => 0,
        };
        let conv = r.outcome.conversation_id.clone();
        update_meta(dir, &r.meta.run_id, |m| {
            m.ended_ms.get_or_insert(ended);
            m.exit_code.get_or_insert(code);
            if m.conversation_id.is_none() {
                m.conversation_id = conv.clone();
            }
        });
        r.meta.ended_ms = Some(ended);
        r.meta.exit_code = Some(code);
        if r.meta.conversation_id.is_none() {
            r.meta.conversation_id = conv;
        }
    }
}

/// Close out still-alive Fleet runs whose conversation DB has already settled
/// on a terminal assistant turn and stayed quiet past [`STUCK_FINISH_GRACE_MS`].
/// This recovers from headless `agy` processes that hang after an upstream
/// stream interruption while agy's backend finishes the turn.
fn settle_stuck_runs(
    dir: &Path,
    conversations_dir: &Path,
    runs: &mut [RunRecord],
    is_alive: &impl Fn(u32) -> bool,
    now: u64,
) {
    for r in runs.iter_mut() {
        if r.ended() {
            continue;
        }
        let Some(pid) = r.meta.pid else { continue };
        if !is_alive(pid) {
            continue;
        }
        let Some(conv_id) = r.conversation_id().map(str::to_string) else {
            continue;
        };
        if crate::codex_source::session_has_pending_decision(&conv_id) {
            continue;
        }
        let db = conversations_dir.join(format!("{conv_id}.db"));
        if !db.is_file() {
            continue;
        }
        let db_mtime = mtime_ms(&db).max(mtime_ms(&wal_path(&db)));
        let out_mtime = mtime_ms(&dir.join(format!("{}.out", r.meta.run_id)));
        let conv = conversation_summary(&db, &conv_id);
        let Some(turn_end_ms) =
            stuck_finished_turn_ms(r, conv.tail_turn_ended_ms, db_mtime, out_mtime, now)
        else {
            continue;
        };
        if conversations_dir
            .parent()
            .is_some_and(|h| has_unsettled_subagent(h, &conv_id, r.meta.started_ms))
        {
            continue;
        }
        settle_stuck_run_on_disk(dir, &r.meta.run_id, &conv_id, pid, turn_end_ms);
        r.meta.settled_clean = true;
        r.meta.ended_ms = Some(turn_end_ms);
        r.meta.exit_code = Some(0);
        if r.meta.conversation_id.is_none() {
            r.meta.conversation_id = Some(conv_id);
        }
    }
}

fn read_outcome(path: &Path) -> RunOutcome {
    let Ok(f) = std::fs::File::open(path) else {
        return RunOutcome::default();
    };
    // Only complete lines: a half-written trailing event is ignored.
    let mut text = String::new();
    for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
        text.push_str(&line);
        text.push('\n');
    }
    parse_run_output(&text)
}

// ── AgentSource ──────────────────────────────────────────────────────────────

pub struct AgySource;

impl AgySource {
    pub fn new() -> Self {
        Self
    }
}

impl Default for AgySource {
    fn default() -> Self {
        Self::new()
    }
}

fn key_of(path: &str) -> &str {
    path.strip_prefix(URI_PREFIX).unwrap_or(path)
}

/// Drop conversations Fleet created internally (e.g. `agy_image` turns) so they
/// do not pollute the regular `agy` session list.
fn drop_internal_conversations(sessions: Vec<SessionInfo>) -> Vec<SessionInfo> {
    sessions
        .into_iter()
        .filter(|s| !crate::agy_image::is_internal_conversation(&s.id))
        .collect()
}

impl AgentSource for AgySource {
    fn name(&self) -> &'static str {
        SOURCE_NAME
    }

    fn uri_prefix(&self) -> &'static str {
        URI_PREFIX
    }

    fn is_available(&self) -> bool {
        is_available()
    }

    fn scan_sessions(&self) -> Vec<SessionInfo> {
        let home = agy_home();
        let summaries = match home.as_ref() {
            Some(h) => read_summaries(&h.join("conversation_summaries.db")).unwrap_or_else(|e| {
                crate::log_debug(&format!("agy scan: {e}"));
                Vec::new()
            }),
            None => Vec::new(),
        };
        let runs = match runs_dir() {
            Some(d) => {
                let mut runs = run_cache::runs(&d).records.clone();
                settle_orphan_runs(&d, &mut runs, &crate::session::is_process_alive);
                if let Some(conv_dir) = home.as_ref().map(|h| h.join("conversations")) {
                    settle_stuck_runs(
                        &d,
                        &conv_dir,
                        &mut runs,
                        &crate::session::is_process_alive,
                        now_ms(),
                    );
                }
                runs
            }
            None => Vec::new(),
        };
        let conversations = home.map(|h| h.join("conversations"));
        let sessions = drop_internal_conversations(build_sessions(
            &summaries,
            conversations.as_deref(),
            &runs,
            crate::session::is_process_alive,
        ));
        crate::agent_source::drop_aged_out_now(sessions)
    }

    fn get_messages(&self, path: &str) -> Result<Vec<Value>, String> {
        let key = key_of(path);
        let runs = runs().unwrap_or_default();
        let conv = (!key.starts_with(RUN_ID_PREFIX))
            .then(|| conversation_db(key))
            .flatten()
            .map(|db| conversation(&db, key));
        let history = history_path().map(|p| read_history(&p)).unwrap_or_default();
        Ok(detail_messages(key, conv.as_deref(), &history, &runs))
    }

    /// The transcript is rebuilt from several stores, so the offset is a
    /// change fingerprint rather than a byte position: unchanged → nothing;
    /// changed → the last [`TAIL_WINDOW`] messages, which clients dedup by
    /// their stable uuids (the Codex follow model).
    fn tail_incremental(&self, path: &str, offset: u64) -> Result<(Vec<Value>, u64), String> {
        let fp = self.tail_cursor(path)?;
        if fp == offset {
            return Ok((Vec::new(), fp));
        }
        let all = self.get_messages(path)?;
        let start = all.len().saturating_sub(TAIL_WINDOW);
        Ok((all[start..].to_vec(), fp))
    }

    /// Only the fingerprint: no message is decoded to start a follow.
    fn tail_cursor(&self, path: &str) -> Result<u64, String> {
        let key = key_of(path);
        let db = (!key.starts_with(RUN_ID_PREFIX)).then(|| conversation_db(key)).flatten();
        Ok(fast_detail_fingerprint(
            key,
            db.as_deref(),
            history_path().as_deref(),
            runs_dir().as_deref(),
        ))
    }

    fn watch_strategy(&self) -> WatchStrategy {
        WatchStrategy::Poll(Duration::from_secs(5))
    }

    fn resolve_file_path(&self, _path: &str) -> Option<PathBuf> {
        None
    }

    /// Quota windows, G1 credits and the signed-in account, from agy's own
    /// `/usage` and `/credits` commands — see [`crate::agy_usage`].
    fn fetch_usage(&self) -> Result<Value, String> {
        serde_json::to_value(crate::agy_usage::summary()?).map_err(|e| e.to_string())
    }

    fn usage_summary(&self) -> Option<crate::ui_types::SourceUsageSummary> {
        crate::agy_usage::summary().ok()
    }

    fn kill_pid(&self, pid: u32) -> Result<(), String> {
        crate::session::kill_pid_impl(pid)
    }

    fn spawn(&self, spec: &SpawnSpec) -> Result<SpawnSessionResponse, String> {
        launch(
            Launch {
                kind: "new",
                workspace: &spec.workspace_path,
                prompt: &spec.prompt,
                model: spec.model.as_deref(),
                effort: spec.effort.as_deref(),
                conversation: None,
                // `SpawnSpec` contract: empty means the source's default. The
                // desktop and phone "new session" forms pass it empty; leaving
                // it `None` hid those sessions from the task page.
                entrypoint: Some(spec.entrypoint.as_str())
                    .filter(|e| !e.is_empty())
                    .or(Some(crate::session_launch::NEW_SESSION_ENTRYPOINT)),
            },
            Box::new(|_| {}),
        )
    }

    fn resume(&self, spec: &ResumeSpec, on_exit: Box<dyn FnOnce(bool) + Send>) -> Result<(), String> {
        let prompt = if spec.prompt.trim().is_empty() {
            "continue"
        } else {
            spec.prompt.as_str()
        };
        // A launch agy refused never got a conversation; "resuming" it is a
        // retry of the same prompt as a fresh conversation.
        let conversation = Some(spec.session_id.as_str()).filter(|id| !id.starts_with(RUN_ID_PREFIX));
        launch(
            Launch {
                kind: if conversation.is_some() { "resume" } else { "new" },
                workspace: &spec.workspace_path,
                prompt,
                model: spec.model.as_deref(),
                effort: spec.effort.as_deref(),
                conversation,
                // A retried refusal is a new Fleet-started conversation; a
                // resume keeps whatever the conversation already was.
                entrypoint: conversation
                    .is_none()
                    .then_some(crate::session_launch::NEW_SESSION_ENTRYPOINT),
            },
            on_exit,
        )
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The schema agy 1.5.12 creates (copied from a real
    /// `conversation_summaries.db`; FTS tables omitted).
    const SCHEMA: &str = r#"CREATE TABLE `conversation_summaries` (`conversation_id` text,`title` text NOT NULL DEFAULT "",`preview` text NOT NULL DEFAULT "",`step_count` integer NOT NULL DEFAULT 0,`last_modified_time` datetime NOT NULL,`workspace_uris` text NOT NULL,`status` text NOT NULL DEFAULT "",`source` text NOT NULL DEFAULT "",`project_id` text NOT NULL DEFAULT "",`agent_name` text NOT NULL DEFAULT "",`parent_conversation_id` text NOT NULL DEFAULT "",`nesting_depth` integer NOT NULL DEFAULT 0,`battle_id` text NOT NULL DEFAULT "",`winning_conversation_id` text NOT NULL DEFAULT "",`not_fully_idle` numeric NOT NULL DEFAULT false,`killed` numeric NOT NULL DEFAULT false,`last_user_input_time` datetime NOT NULL,`last_user_input_step_index` integer NOT NULL DEFAULT -1,`app_data_dir` text NOT NULL DEFAULT "",`raw_summary` blob,`group_id` text NOT NULL DEFAULT "",PRIMARY KEY (`conversation_id`));"#;

    fn fixture_db(dir: &Path, rows: &[(&str, &str, &str, &str)]) -> PathBuf {
        let path = dir.join("conversation_summaries.db");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("PRAGMA journal_mode=WAL;").unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        for (id, title, modified, uris) in rows {
            conn.execute(
                "INSERT INTO conversation_summaries (conversation_id, title, last_modified_time, \
                 workspace_uris, status, last_user_input_time, app_data_dir) \
                 VALUES (?1, ?2, ?3, ?4, 'CASCADE_RUN_STATUS_IDLE', '0001-01-01 00:00:00+00:00', 'antigravity-cli')",
                rusqlite::params![id, title, modified, uris],
            )
            .unwrap();
        }
        path
    }

    #[test]
    fn reads_summaries_from_an_agy_shaped_database() {
        let tmp = tempfile::tempdir().unwrap();
        let db = fixture_db(
            tmp.path(),
            &[
                ("c-1", "", "0001-01-01 00:00:00+00:00", r#"["file:///tmp/my%20proj"]"#),
                ("c-2", "Fix the build", "2026-11-19 21:14:05.5+00:00", r#"["file:///tmp/other"]"#),
            ],
        );
        let mut rows = read_summaries(&db).unwrap();
        rows.sort_by(|a, b| a.conversation_id.cmp(&b.conversation_id));
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].last_modified_ms, None, "Go zero time is unknown");
        assert_eq!(rows[0].workspace_path.as_deref(), Some("/tmp/my proj"));
        assert_eq!(rows[1].title, "Fix the build");
        assert_eq!(rows[1].last_modified_ms, Some(1_795_122_845_500));
        assert_eq!(rows[1].status, "CASCADE_RUN_STATUS_IDLE");
    }

    fn orphan_meta(run_id: &str, pid: u32) -> RunMeta {
        RunMeta {
            run_id: run_id.to_string(),
            kind: "new".to_string(),
            workspace: "/w".to_string(),
            prompt: "hi".to_string(),
            started_ms: 1,
            pid: Some(pid),
            ..Default::default()
        }
    }

    #[test]
    fn orphan_runs_get_an_end_and_an_inferred_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let cases = [
            ("ok", 11, r#"{"type":"init","conversation_id":"c-ok"}
{"type":"result","status":"SUCCESS","conversation_id":"c-ok","response":"done"}"#),
            ("bad", 12, r#"{"type":"result","status":"ERROR","conversation_id":"","error":"not eligible"}"#),
            ("died", 13, r#"{"type":"init","conversation_id":"c-died"}"#),
            ("alive", 14, ""),
        ];
        for (id, pid, out) in cases {
            write_meta(dir, &orphan_meta(id, pid)).unwrap();
            std::fs::write(dir.join(format!("{id}.out")), out).unwrap();
        }
        let mut runs = load_runs(dir);
        settle_orphan_runs(dir, &mut runs, &|pid| pid == 14);

        let reloaded = load_runs(dir);
        let by = |id: &str| reloaded.iter().find(|r| r.meta.run_id == id).unwrap().meta.clone();
        assert_eq!(by("ok").exit_code, Some(0));
        assert_eq!(by("ok").conversation_id.as_deref(), Some("c-ok"));
        assert_eq!(by("bad").exit_code, Some(1));
        assert_eq!(by("died").exit_code, Some(-1));
        assert_eq!(by("died").conversation_id.as_deref(), Some("c-died"));
        for id in ["ok", "bad", "died"] {
            assert!(by(id).ended_ms.is_some(), "{id} must be closed out on disk");
        }
        assert_eq!(by("alive").ended_ms, None, "a live pid is left to its reaper");
        assert!(runs.iter().all(|r| r.meta.run_id == "alive" || r.meta.ended_ms.is_some()));
    }

    #[test]
    fn settled_runs_keep_a_reaper_written_exit_code() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let mut meta = orphan_meta("r", 21);
        meta.ended_ms = Some(5);
        meta.exit_code = Some(3);
        write_meta(dir, &meta).unwrap();
        let mut runs = load_runs(dir);
        settle_orphan_runs(dir, &mut runs, &|_| false);
        assert_eq!(load_runs(dir)[0].meta.exit_code, Some(3));
    }

    #[test]
    fn launch_env_carries_the_run_and_drops_inherited_ids() {
        let probe = "printf '%s|%s|%s' \"${FLEET_AGY_RUN:-E}\" \"${FLEET_SESSION_ID:-E}\" \"${CLAUDE_CODE_SESSION_ID:-E}\"";
        let run = |conv: Option<&str>| {
            let mut cmd = std::process::Command::new("/bin/sh");
            cmd.arg("-c").arg(probe);
            cmd.env("FLEET_SESSION_ID", "leaked").env("CLAUDE_CODE_SESSION_ID", "leaked");
            apply_launch_env(&mut cmd, "run-1", conv);
            String::from_utf8(cmd.output().unwrap().stdout).unwrap()
        };
        assert_eq!(run(None), "run-1|E|E");
        assert_eq!(run(Some("conv-9")), "run-1|conv-9|E");
    }

    #[test]
    fn launch_env_pins_home_and_augments_path() {
        let _lock = crate::paths::fleet_home_lock();
        let mut cmd = std::process::Command::new("/bin/sh");
        cmd.arg("-c").arg("printf '%s\n%s' \"$HOME\" \"$PATH\"");
        cmd.env("HOME", "/tmp/polluted-home");
        cmd.env("PATH", "/usr/bin:/bin");
        apply_launch_env(&mut cmd, "run-1", None);
        let out = String::from_utf8(cmd.output().unwrap().stdout).unwrap();
        let (home, path) = out.split_once('\n').unwrap();
        if let Some(expected_home) = crate::session::real_home_dir() {
            assert_eq!(PathBuf::from(home), expected_home);
        }
        let entries: Vec<PathBuf> = std::env::split_paths(path).collect();
        if let Some(fleet_bin) = crate::fleet_cli::fleet_bin_dir() {
            assert_eq!(
                entries.first(),
                Some(&fleet_bin),
                "~/.fleet/bin must be prepended to agy PATH, got: {path}"
            );
        }
        assert!(
            entries.contains(&PathBuf::from("/opt/homebrew/bin")),
            "agy PATH must include /opt/homebrew/bin, got: {path}"
        );
        assert!(
            entries.contains(&PathBuf::from("/usr/local/bin")),
            "agy PATH must include /usr/local/bin, got: {path}"
        );
    }

    #[test]
    fn missing_and_empty_databases_are_empty_lists() {
        let tmp = tempfile::tempdir().unwrap();
        let missing = tmp.path().join("nope.db");
        assert!(read_summaries(&missing).unwrap().is_empty());
        let empty = tmp.path().join("empty.db");
        std::fs::write(&empty, b"").unwrap();
        assert!(read_summaries(&empty).unwrap().is_empty());
        assert_eq!(std::fs::metadata(&empty).unwrap().len(), 0, "must not be initialised");
    }

    #[test]
    fn scan_lists_conversations_with_file_mtime_fallback() {
        let tmp = tempfile::tempdir().unwrap();
        let db = fixture_db(
            tmp.path(),
            &[("c-1", "", "0001-01-01 00:00:00+00:00", r#"["file:///tmp/ws"]"#)],
        );
        let conv = tmp.path().join("conversations");
        std::fs::create_dir_all(&conv).unwrap();
        std::fs::write(conv.join("c-1.db"), b"x").unwrap();
        let rows = read_summaries(&db).unwrap();
        let sessions = build_sessions(&rows, Some(&conv), &[], |_| false);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.id, "c-1");
        assert_eq!(s.agent_source, "agy");
        assert_eq!(s.jsonl_path, "agy://c-1");
        assert_eq!(s.workspace_path, "/tmp/ws");
        assert_eq!(s.workspace_name, "ws");
        assert!(s.last_activity_ms > 0, "falls back to the conversation file mtime");
        assert!(matches!(s.status, SessionStatus::Idle));
    }

    /// Verbatim stdout of `agy -p … --output-format stream-json` on an
    /// account outside the supported regions (agy 1.5.12, 2026-11-19).
    const INELIGIBLE: &str = r#"{"event":"result","result":{"conversation_id":"","status":"ERROR","response":"","error":"Eligibility check failed: Your current account is not eligible for Antigravity, because it is not currently available in your location.","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"finished_reason":"error"}}"#;

    fn run(id: &str, started: u64, out: &str) -> RunRecord {
        RunRecord {
            meta: RunMeta {
                run_id: id.into(),
                kind: "new".into(),
                workspace: "/tmp/ws".into(),
                prompt: "say hi".into(),
                model: Some("gemini-4-neon-high".into()),
                started_ms: started,
                pid: Some(4242),
                ended_ms: Some(started + 5000),
                exit_code: Some(1),
                ..Default::default()
            },
            outcome: parse_run_output(out),
            stderr_tail: None,
        }
    }

    /// A Fleet-run conversation is Fleet-owned (so `fleet send`, the desktop
    /// composer and parked cards can resume it) and its running turn has a pid;
    /// a conversation Fleet never ran is neither.
    #[test]
    fn fleet_runs_make_a_conversation_owned_and_expose_the_live_turn() {
        let mut first = run("r1", 1_000, "");
        first.meta.conversation_id = Some("conv-a".into());
        first.meta.workspace = "/ws/old".into();
        let mut live = run("r2", 2_000, "");
        live.meta.conversation_id = Some("conv-a".into());
        live.meta.workspace = "/ws/new".into();
        live.meta.pid = Some(777);
        live.meta.ended_ms = None;
        let runs = vec![first, live];

        assert_eq!(fleet_owned_cwd_in(&runs, "conv-a").as_deref(), Some("/ws/new"));
        assert_eq!(fleet_owned_cwd_in(&runs, "conv-hand-opened"), None);
        assert_eq!(fleet_owned_cwd_in(&runs, ""), None);

        assert_eq!(live_turn_pid_in(&runs, "conv-a", &|p| p == 777), Some(777));
        // The pid is gone: no live turn, even though the record never ended.
        assert_eq!(live_turn_pid_in(&runs, "conv-a", &|_| false), None);
        // Ended runs never count, whatever their pid is doing now (reuse).
        assert_eq!(live_turn_pid_in(&runs[..1], "conv-a", &|_| true), None);
    }

    #[test]
    fn a_new_launch_recorded_without_entrypoint_is_still_fleet_owned() {
        let r = run("r1", 1_000, INELIGIBLE);
        assert_eq!(r.meta.entrypoint, None);
        let sessions = build_sessions(&[], None, &[r], |_| false);
        assert_eq!(sessions[0].entrypoint.as_deref(), Some("claw-fleet-newsession"));

        let mut resumed = run("r2", 1_000, INELIGIBLE);
        resumed.meta.kind = "resume".into();
        let sessions = build_sessions(&[], None, &[resumed], |_| false);
        assert_eq!(sessions[0].entrypoint, None);
    }

    #[test]
    fn fallback_title_keeps_first_prompt_after_followup_runs() {
        let mut first = run("r1", 1_000, "");
        first.meta.conversation_id = Some("conv-title".into());
        first.meta.prompt = "帮我排查 agy 会话标题问题".into();

        let mut followup = run("r2", 2_000, "");
        followup.meta.kind = "resume".into();
        followup.meta.conversation_id = Some("conv-title".into());
        followup.meta.prompt = "继续".into();

        // Pass out of chronological order to verify sorting by started_ms.
        let sessions = build_sessions(&[], None, &[followup, first], |_| false);
        assert_eq!(sessions.len(), 1);
        assert_eq!(
            sessions[0].ai_title.as_deref(),
            Some("帮我排查 agy 会话标题问题")
        );
    }

    #[test]
    fn a_refused_launch_is_listed_with_the_raw_error() {
        let mut r = run("r1", 1_000, INELIGIBLE);
        r.meta.entrypoint = Some(crate::session_launch::NEW_SESSION_ENTRYPOINT.into());
        assert_eq!(r.conversation_id(), None);
        let sessions = build_sessions(&[], None, &[r.clone()], |_| false);
        assert_eq!(sessions.len(), 1);
        let s = &sessions[0];
        assert_eq!(s.id, "agy-run-r1");
        assert_eq!(s.agent_source, "agy");
        assert_eq!(s.last_turn_end, Some(TurnEnd::Failed));
        let preview = s.last_message_preview.as_deref().unwrap();
        assert!(preview.contains("Eligibility check failed"), "{preview}");
        assert_eq!(s.model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(s.ai_title.as_deref(), Some("say hi"));
        // Without the Fleet entrypoint the task page (and the phone) hide it.
        assert_eq!(s.entrypoint.as_deref(), Some("claw-fleet-newsession"));

        let msgs = detail_messages("agy-run-r1", None, &[], &[r]);
        let text = serde_json::to_string(&msgs).unwrap();
        assert!(!text.contains("暂不支持"), "the phase-1 placeholder is gone");
        assert_eq!(msgs.len(), 2, "prompt + raw outcome: {text}");
        assert_eq!(msgs[0]["message"]["content"], "say hi");
        assert!(text.contains("Eligibility check failed"), "raw error in detail");
    }

    fn conv_fixture(dir: &Path, id: &str) -> PathBuf {
        use crate::agy_conv::fixture::*;
        let conv = dir.join("conversations");
        std::fs::create_dir_all(&conv).unwrap();
        let db = conv.join(format!("{id}.db"));
        conversation_db(
            &db,
            &[
                (0, 3, step(3, 1_795_000_000_000, 19, &sf(1, "fix the build"), &[])),
                (1, 3, step(3, 1_795_000_005_000, 20, &sf(1, "Done, it builds."), &[])),
            ],
            &[generation(
                None,
                Some("gemini-4-neon-high"),
                1_000_000,
                0,
                1_000_000,
                1_000_000,
                0,
                "resp-1",
                Some(1_795_000_004_000),
            )],
        );
        db
    }

    #[test]
    fn scan_overlays_tokens_cost_model_and_preview_from_the_conversation_db() {
        let tmp = tempfile::tempdir().unwrap();
        conv_fixture(tmp.path(), "c-tok");
        let row = SummaryRow {
            conversation_id: "c-tok".into(),
            workspace_path: Some("/tmp/ws".into()),
            ..Default::default()
        };
        let sessions = build_sessions(&[row], Some(&tmp.path().join("conversations")), &[], |_| false);
        let s = &sessions[0];
        assert_eq!(s.total_input_tokens, 1_000_000);
        assert_eq!(s.total_output_tokens, 1_000_000);
        assert_eq!(s.model.as_deref(), Some("gemini-4-neon-high"));
        assert!((s.total_cost_usd - 18.0).abs() < 1e-9, "neon $3 + $15: {}", s.total_cost_usd);
        assert_eq!(s.last_message_preview.as_deref(), Some("Done, it builds."));
        assert!(s.last_activity_ms >= 1_795_000_004_000);
    }

    #[test]
    fn detail_prefers_decoded_steps_and_keeps_fleet_run_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let db = conv_fixture(tmp.path(), "c-steps");
        let conv = conversation(&db, "c-steps");
        let mut failed = run("r9", 1_795_000_010_000, INELIGIBLE);
        failed.meta.conversation_id = Some("c-steps".into());
        let msgs = detail_messages("c-steps", Some(&conv), &[], &[failed]);
        assert_eq!(msgs.len(), 3, "{msgs:#?}");
        assert_eq!(msgs[0]["uuid"], "agy:c-steps:step:0");
        assert_eq!(msgs[1]["message"]["content"][0]["text"], "Done, it builds.");
        assert!(msgs[2]["message"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Eligibility"));
    }

    #[test]
    fn summary_matches_full_and_is_reused_while_unchanged() {
        let tmp = tempfile::tempdir().unwrap();
        let db = conv_fixture(tmp.path(), "c-sum");
        // The first read-only open creates the WAL sidecar, which moves the
        // fingerprint once; the reuse contract starts from there.
        let _ = conversation_summary(&db, "c-sum");
        let a = conversation_summary(&db, "c-sum");
        let b = conversation_summary(&db, "c-sum");
        assert!(std::sync::Arc::ptr_eq(&a, &b), "unchanged database must not be re-decoded");
        let full = conversation(&db, "c-sum");
        assert_eq!(a.last_preview.as_deref(), Some("Done, it builds."));
        assert_eq!(a.tail_turn_ended_ms, full.tail_turn_ended_ms);
        assert_eq!(a.generations.rows, full.generations.rows);
        let again = conversation(&db, "c-sum");
        assert!(std::sync::Arc::ptr_eq(&full, &again));
    }

    #[test]
    fn full_conversation_cache_is_bounded_lru() {
        let mut caches = ConvCaches::default();
        let fp = [(1, 1), (0, 0)];
        let conv = std::sync::Arc::new(crate::agy_conv::Conversation::default());
        for i in 0..FULL_CONV_CACHE_CAP + 3 {
            caches.put_full(Path::new(&format!("/x/{i}.db")), fp, conv.clone());
        }
        assert_eq!(caches.full.len(), FULL_CONV_CACHE_CAP);
        assert!(caches.full_hit(Path::new("/x/0.db"), fp).is_none(), "oldest evicted");
        let newest = format!("/x/{}.db", FULL_CONV_CACHE_CAP + 2);
        assert!(caches.full_hit(Path::new(&newest), fp).is_some());
        assert!(caches.full_hit(Path::new(&newest), [(2, 2), (0, 0)]).is_none(), "fingerprint gates hits");
        // A hit promotes: the oldest survivor becomes newest and survives the next insert.
        let oldest = format!("/x/{}.db", 3);
        assert!(caches.full_hit(Path::new(&oldest), fp).is_some());
        caches.put_full(Path::new("/x/new.db"), fp, conv.clone());
        assert!(caches.full_hit(Path::new(&oldest), fp).is_some());
        // Refresh replaces in place and only for cached databases.
        assert!(caches.refresh_full(Path::new(&oldest), [(9, 9), (0, 0)], &conv));
        assert!(caches.full_hit(Path::new(&oldest), [(9, 9), (0, 0)]).is_some());
        assert!(!caches.refresh_full(Path::new("/x/absent.db"), fp, &conv));
    }

    #[test]
    fn without_steps_the_detail_merges_history_and_runs_once() {
        let tmp = tempfile::tempdir().unwrap();
        let hist = tmp.path().join("history.jsonl");
        std::fs::write(
            &hist,
            concat!(
                r#"{"display":"/model","timestamp":1,"type":"slash_command"}"#, "\n",
                r#"{"display":"say hi","timestamp":1500,"workspace":"/tmp/ws","conversationId":"c-h"}"#, "\n",
                r#"{"display":"older","timestamp":500,"workspace":"/tmp/ws","conversationId":"c-h"}"#, "\n",
                r#"{"display":"other conv","timestamp":600,"conversationId":"c-x"}"#, "\n",
                r#"{"display":"no conv","timestamp":700}"#, "\n",
            ),
        )
        .unwrap();
        let history = read_history(&hist);
        assert_eq!(history.len(), 3, "slash commands and conversation-less lines dropped");
        let mut r = run("r10", 1_000, INELIGIBLE);
        r.meta.conversation_id = Some("c-h".into());
        let msgs = detail_messages("c-h", None, &history, &[r]);
        let texts: Vec<String> = msgs
            .iter()
            .map(|m| m["message"]["content"].to_string())
            .collect();
        assert_eq!(msgs.len(), 3, "{texts:?}");
        assert!(texts[0].contains("older"));
        assert!(texts[1].contains("say hi"), "the run prompt duplicates history and shows once");
        assert!(texts[2].contains("Eligibility"));
    }

    #[test]
    fn resume_prompt_rows_are_tagged_as_decision_events() {
        let mut r = run("r-park", 1_000, "");
        r.meta.prompt = format!("{}【问题 1】ok", crate::parked::RESUME_PROMPT_HEADER);
        let msgs = detail_messages("agy-run-r-park", None, &[], &[r]);
        let prompt = msgs.iter().find(|m| m["type"] == "user").expect("prompt row");
        assert_eq!(prompt["fleetEvent"]["kind"], "decision", "{prompt}");
    }

    #[test]
    fn tail_fingerprint_changes_with_the_wal_and_is_never_zero() {
        let tmp = tempfile::tempdir().unwrap();
        let db = conv_fixture(tmp.path(), "c-fp");
        let a = detail_fingerprint("c-fp", Some(&db), None, &[]);
        assert_ne!(a, 0);
        assert_eq!(a, detail_fingerprint("c-fp", Some(&db), None, &[]));
        std::fs::write(wal_path(&db), b"grown").unwrap();
        assert_ne!(a, detail_fingerprint("c-fp", Some(&db), None, &[]));
        let r = run("r11", 1, "");
        assert_ne!(
            detail_fingerprint("agy-run-r11", None, None, &[]),
            detail_fingerprint("agy-run-r11", None, None, &[r])
        );
    }

    #[test]
    fn init_names_the_conversation_and_joins_its_index_row() {
        let out = concat!(
            r#"{"event":"init","conversation_id":"c-9","init":{"model":"gemini-4-neon-high"}}"#,
            "\n",
            r#"{"event":"step_update","conversation_id":"c-9","step_index":0,"text_delta":"hi"}"#,
            "\n",
        );
        let mut r = run("r2", 2_000, out);
        r.meta.ended_ms = None;
        r.meta.exit_code = None;
        assert_eq!(r.session_key(), "c-9");
        let row = SummaryRow {
            conversation_id: "c-9".into(),
            workspace_path: Some("/tmp/ws".into()),
            ..Default::default()
        };
        let sessions = build_sessions(&[row], None, &[r], |pid| pid == 4242);
        assert_eq!(sessions.len(), 1, "the run merges into the conversation row");
        assert!(sessions[0].proc_alive);
        assert_eq!(sessions[0].pid, Some(4242));
        assert!(matches!(sessions[0].status, SessionStatus::Active));
    }

    #[test]
    fn a_turn_that_died_without_a_result_uses_stderr() {
        let mut r = run("r3", 3_000, "");
        r.stderr_tail = Some("keyring: access denied".into());
        assert_eq!(r.error_text().as_deref(), Some("keyring: access denied"));
    }

    #[test]
    fn model_specs_and_argv() {
        assert!(is_agy_model("agy:claude-opus-5-5-high"));
        assert!(is_agy_model("gemini-4-neon-high"));
        assert!(!is_agy_model("claude-opus-5-5-high"));
        assert!(!is_agy_model("gpt-oss-120b-medium"));
        assert_eq!(model_arg(Some("agy:gpt-oss-120b-medium")).as_deref(), Some("gpt-oss-120b-medium"));
        assert_eq!(model_arg(Some("  ")), None);
        let args = build_args("-x hi", Some("agy:gemini-3.8-flash-low"), Some("high"), Some("c-1"));
        assert_eq!(
            args,
            vec![
                "-p", "-x hi", "--output-format", "stream-json",
                "--settings", r#"{"permissions":{"allow":["mcp(fleet/*)"]}}"#,
                "--dangerously-skip-permissions", "--model",
                "gemini-3.8-flash-low", "--effort", "high", "--conversation", "c-1"
            ]
        );
    }

    #[test]
    fn run_records_round_trip_through_disk() {
        let tmp = tempfile::tempdir().unwrap();
        let meta = RunMeta {
            run_id: "r4".into(),
            kind: "new".into(),
            workspace: "/tmp/ws".into(),
            prompt: "p".into(),
            started_ms: 10,
            ..Default::default()
        };
        write_meta(tmp.path(), &meta).unwrap();
        std::fs::write(tmp.path().join("r4.out"), INELIGIBLE).unwrap();
        std::fs::write(tmp.path().join("r4.err"), "error: boom\n\n").unwrap();
        update_meta(tmp.path(), "r4", |m| m.exit_code = Some(1));
        let runs = load_runs(tmp.path());
        assert_eq!(runs.len(), 1);
        assert_eq!(runs[0].meta.exit_code, Some(1));
        // Records written before `entrypoint` existed still load.
        let legacy = r#"{"runId":"r5","kind":"new","workspace":"/w","prompt":"p","startedMs":1}"#;
        let m: RunMeta = serde_json::from_str(legacy).unwrap();
        assert_eq!(m.entrypoint, None);
        assert_eq!(runs[0].stderr_tail.as_deref(), Some("boom"));
        assert!(runs[0].outcome.failed());
    }

    #[test]
    fn subagent_summary_sets_is_subagent_parent_and_type() {
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("conversation_summaries.db");
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries \
             (conversation_id, title, last_modified_time, last_user_input_time, workspace_uris, status, agent_name, parent_conversation_id, nesting_depth) \
             VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                "main-1",
                "Main Session",
                "2026-12-01 10:00:00+00:00",
                r#"["file:///tmp/ws"]"#,
                "CASCADE_RUN_STATUS_IDLE",
                "",
                "",
                0i64
            ],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries \
             (conversation_id, title, last_modified_time, last_user_input_time, workspace_uris, status, agent_name, parent_conversation_id, nesting_depth) \
             VALUES (?1, ?2, ?3, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![
                "sub-1",
                "",
                "2026-12-01 10:01:00+00:00",
                r#"["file:///tmp/ws"]"#,
                "CASCADE_RUN_STATUS_RUNNING",
                "research",
                "main-1",
                1i64
            ],
        )
        .unwrap();
        drop(conn);

        let rows = read_summaries(&db).unwrap();
        let mut sessions = build_sessions(&rows, None, &[], |_| false);
        crate::session::aggregate_subagent_rollup(&mut sessions);

        let main = sessions.iter().find(|s| s.id == "main-1").unwrap();
        let sub = sessions.iter().find(|s| s.id == "sub-1").unwrap();
        assert!(!main.is_subagent);
        assert_eq!(main.parent_session_id, None);
        assert_eq!(main.agent_type, None);
        assert_eq!(main.running_subagent_count, 1);

        assert!(sub.is_subagent);
        assert_eq!(sub.parent_session_id.as_deref(), Some("main-1"));
        assert_eq!(sub.agent_type.as_deref(), Some("research"));
        assert!(matches!(sub.status, SessionStatus::Active));
    }

    #[test]
    fn probe_session_covers_fleet_runs_and_tui_summaries() {
        use crate::session_probe::{classify, Facts, Phase, TailVerdict};

        let tmp = tempfile::tempdir().unwrap();
        let runs_dir = tmp.path().join("agy-runs");
        let agy_home = tmp.path().join("agy-home");
        std::fs::create_dir_all(&runs_dir).unwrap();
        std::fs::create_dir_all(agy_home.join("conversations")).unwrap();

        // 1. Running Fleet-launched agy subtask (pid alive, no result yet).
        let meta_running = RunMeta {
            run_id: "r-run".into(),
            kind: "new".into(),
            workspace: "/tmp/ws".into(),
            prompt: "step 1".into(),
            started_ms: 1_000,
            pid: Some(4242),
            ..Default::default()
        };
        write_meta(&runs_dir, &meta_running).unwrap();
        std::fs::write(
            runs_dir.join("r-run.out"),
            r#"{"event":"init","conversation_id":"conv-running"}"#,
        )
        .unwrap();

        let p = probe_session_in("conv-running", Some(&runs_dir), Some(&agy_home), &|pid| pid == 4242)
            .expect("running agy run should be located");
        assert!(p.running);
        assert_eq!(p.tail, TailVerdict::InFlight);

        // 2. Completed Fleet-launched agy subtask (SUCCESS result, pid gone).
        let meta_done = RunMeta {
            run_id: "r-done".into(),
            kind: "new".into(),
            workspace: "/tmp/ws".into(),
            prompt: "step 1".into(),
            started_ms: 1_000,
            ended_ms: Some(5_000),
            exit_code: Some(0),
            pid: Some(5151),
            conversation_id: Some("conv-done".into()),
            ..Default::default()
        };
        write_meta(&runs_dir, &meta_done).unwrap();
        std::fs::write(
            runs_dir.join("r-done.out"),
            concat!(
                r#"{"event":"init","conversation_id":"conv-done"}"#,
                "\n",
                r#"{"event":"result","result":{"conversation_id":"conv-done","status":"SUCCESS","response":"all done"}}"#,
            ),
        )
        .unwrap();

        let p = probe_session_in("conv-done", Some(&runs_dir), Some(&agy_home), &|_| false)
            .expect("completed agy run should be located");
        assert!(!p.running);
        assert_eq!(p.tail, TailVerdict::Ended);
        let probe = classify(
            &Facts {
                target_id: "conv-done".into(),
                effective_id: "conv-done".into(),
                source: Some(SOURCE_NAME.into()),
                located: true,
                proc_alive: p.running,
                tail: Some(p.tail),
                tail_mtime_ms: p.mtime_ms,
                ..Default::default()
            },
            10_000,
        );
        assert_eq!(probe.phase, Phase::Done);

        // 3. Crashed mid-turn (no result, no ended_ms, pid dead) -> InFlight.
        let p = probe_session_in("conv-running", Some(&runs_dir), Some(&agy_home), &|_| false)
            .expect("crashed agy run should be located");
        assert!(!p.running);
        assert_eq!(p.tail, TailVerdict::InFlight);

        // 4. Error classification.
        let r1 = failed_run(Some(1), None, "");
        assert_eq!(
            agy_error_verdict(&r1, "HTTP 429 RESOURCE_EXHAUSTED"),
            TailVerdict::RateLimited
        );
        assert_eq!(
            agy_error_verdict(&r1, "503 Service Unavailable"),
            TailVerdict::ServerError
        );
        assert_eq!(
            agy_error_verdict(&failed_run(Some(130), None, ""), "killed by signal"),
            TailVerdict::Interrupted
        );
        assert!(matches!(
            agy_error_verdict(&r1, "Account ineligible"),
            TailVerdict::Fatal(_)
        ));

        // 5. External TUI conversation via conversation_summaries.db.
        let db = fixture_db(
            &agy_home,
            &[
                ("tui-idle", "Idle conv", "2026-12-01 10:00:00+00:00", "file:///ws"),
                ("tui-run", "Run conv", "2026-12-01 10:05:00+00:00", "file:///ws"),
            ],
        );
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_RUNNING' WHERE conversation_id = 'tui-run'",
            [],
        )
        .unwrap();

        let idle = probe_session_in("tui-idle", Some(&runs_dir), Some(&agy_home), &|_| false)
            .expect("tui idle should be located");
        assert!(!idle.running);
        assert_eq!(idle.tail, TailVerdict::Ended);

        let run = probe_session_in("tui-run", Some(&runs_dir), Some(&agy_home), &|_| false)
            .expect("tui running should be located");
        assert!(run.running);
        assert_eq!(run.tail, TailVerdict::InFlight);

        // 6. Unknown session returns None.
        assert!(probe_session_in("no-such-conv", Some(&runs_dir), Some(&agy_home), &|_| false).is_none());
    }

    #[test]
    fn internal_image_conversations_are_dropped_from_session_list() {
        let home = crate::paths::fleet_home_guard_with(|| {
            let dir = std::env::temp_dir().join(format!(
                "fleet-agy-src-filter-{}-{}",
                std::process::id(),
                uuid::Uuid::new_v4()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            dir
        });
        let rows = vec![
            SummaryRow {
                conversation_id: "conv-keep".into(),
                title: "real session".into(),
                ..Default::default()
            },
            SummaryRow {
                conversation_id: "conv-img".into(),
                title: "internal image turn".into(),
                ..Default::default()
            },
        ];
        crate::agy_image::mark_internal_conversation("conv-img");
        let built = build_sessions(&rows, None, &[], |_| false);
        let filtered = drop_internal_conversations(built);
        let ids: Vec<&str> = filtered.iter().map(|s| s.id.as_str()).collect();
        assert_eq!(ids, vec!["conv-keep"]);
        let _ = std::fs::remove_dir_all(home.home());
    }

    #[test]
    fn failed_run_error_is_inserted_in_timestamp_order_not_appended_at_end() {
        let conv = crate::agy_conv::Conversation {
            messages: vec![
                json!({
                    "type": "user",
                    "uuid": "agy:c1:step:1",
                    "timestamp": iso_ms(1_000),
                    "message": { "role": "user", "content": "first" },
                }),
                json!({
                    "type": "assistant",
                    "uuid": "agy:c1:step:2",
                    "timestamp": iso_ms(2_000),
                    "message": { "role": "assistant", "content": [{ "type": "text", "text": "ok" }] },
                }),
                json!({
                    "type": "user",
                    "uuid": "agy:c1:step:3",
                    "timestamp": iso_ms(5_000),
                    "message": { "role": "user", "content": "继续" },
                }),
            ],
            ..Default::default()
        };
        let failed = RunRecord {
            meta: RunMeta {
                run_id: "r-auth".into(),
                kind: "resume".into(),
                workspace: "/tmp/ws".into(),
                prompt: "watch timeout".into(),
                started_ms: 3_000,
                ended_ms: Some(4_000),
                exit_code: Some(1),
                conversation_id: Some("c1".into()),
                ..Default::default()
            },
            outcome: RunOutcome {
                status: Some("ERROR".into()),
                error: Some("authentication failed or timed out".into()),
                ..Default::default()
            },
            stderr_tail: None,
        };

        let msgs = detail_messages("c1", Some(&conv), &[], &[failed]);
        let uuids: Vec<&str> = msgs
            .iter()
            .filter_map(|m| m["uuid"].as_str())
            .collect();
        assert_eq!(
            uuids,
            vec![
                "agy:c1:step:1",
                "agy:c1:step:2",
                "agy-run:r-auth:result",
                "agy:c1:step:3",
            ]
        );
        let err_text = msgs[2]["message"]["content"][0]["text"].as_str().unwrap();
        assert!(err_text.contains("agy 认证已失效或超时"));
        assert!(err_text.contains("agy error: authentication failed or timed out"));
    }

    #[test]
    fn auth_errors_are_fatal_never_server_error_and_preview_is_clear() {
        for err in [
            "authentication failed or timed out",
            "authentication timeout",
            "Authentication required",
        ] {
            let r = failed_run(Some(1), Some("error"), "");
            assert!(
                matches!(
                    agy_error_verdict(&r, err),
                    crate::session_probe::TailVerdict::Fatal(_)
                ),
                "{err} must be Fatal, not retryable ServerError"
            );
            assert!(format_agy_error_preview(&r, err).contains("重新登录"));
        }
    }

    /// A failed run as agy leaves it: `result.finished_reason` plus stderr.
    fn failed_run(exit_code: Option<i32>, finished_reason: Option<&str>, stderr: &str) -> RunRecord {
        let mut outcome = RunOutcome {
            status: Some("ERROR".into()),
            finished_reason: finished_reason.map(str::to_string),
            ..Default::default()
        };
        outcome.absorb_stderr(stderr);
        RunRecord {
            meta: RunMeta {
                run_id: "r".into(),
                started_ms: 1_796_000_000_000,
                ended_ms: Some(1_796_000_000_000),
                exit_code,
                ..Default::default()
            },
            outcome,
            stderr_tail: last_non_empty_line(stderr),
        }
    }

    // Samples below are verbatim from real `~/.fleet/agy-runs` records.
    const STREAM_BROKE: &str =
        "The stream was interrupted. Please continue the task you were working on.";
    const DNS_FAIL: &str = r#"API error (attempt 5): request failed: Post "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse": dial tcp: lookup daily-cloudcode-pa.googleapis.com: no such host"#;
    const QUOTA: &str = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h27m51s.";
    const QUOTA_STDERR: &str = r#"error: Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 1h27m51s.
AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached.","status":"RESOURCE_EXHAUSTED","error_code":429,"code_kind":"http","retryable":true,"error_id":"869760b2-b0d8-475d-8681-636c60839753-504"}"#;

    // Verbatim from run 8f209645 (2026-12-07): the connection dropped mid-request.
    const CLOSED_CONN: &str = r#"API error (attempt 2): request failed: Post "https://daily-cloudcode-pa.googleapis.com/v1internal:streamGenerateContent?alt=sse": write tcp 192.168.3.199:56797->172.217.118.4:443: use of closed network connection"#;

    #[test]
    fn dropped_connection_mid_request_is_retryable() {
        use crate::session_probe::TailVerdict;
        let r = failed_run(Some(1), Some("error"), "");
        assert_eq!(agy_error_verdict(&r, CLOSED_CONN), TailVerdict::ServerError);
        assert!(format_agy_error_preview(&r, CLOSED_CONN).contains("可重试"));
        for err in [
            "request failed: Post \"https://x\": read tcp 1.2.3.4:5->6.7.8.9:443: read: connection timed out",
            "request failed: Post \"https://x\": write: broken pipe",
            "request failed: Post \"https://x\": http2: client connection lost",
            "request failed: Post \"https://x\": EOF",
        ] {
            assert_eq!(agy_error_verdict(&r, err), TailVerdict::ServerError, "{err}");
        }
    }

    #[test]
    fn recent_retryable_failure_marks_session_server_errored_old_one_stays_idle() {
        let mut run = failed_run(Some(1), Some("error"), "");
        run.outcome.error = Some(CLOSED_CONN.into());
        run.meta.pid = Some(1);
        let ended_secs = run.meta.ended_ms.unwrap() as f64 / 1000.0;
        let status_at = |now_secs: f64| {
            build_sessions_at(&[], None, std::slice::from_ref(&run), |_| false, now_secs)[0]
                .status
                .clone()
        };
        assert_eq!(status_at(ended_secs + 60.0), SessionStatus::ServerErrored);
        assert_eq!(status_at(ended_secs + 7.0 * 3600.0), SessionStatus::Idle);

        // A fatal failure never becomes eligible for auto-retry.
        let mut fatal = run.clone();
        fatal.outcome.error = Some("Account ineligible".into());
        let s = build_sessions_at(&[], None, &[fatal], |_| false, ended_secs + 60.0);
        assert_eq!(s[0].status, SessionStatus::Idle);
    }

    #[test]
    fn stream_break_is_split_by_finished_reason() {
        use crate::session_probe::TailVerdict;
        let upstream = failed_run(Some(0), Some("error"), "");
        assert_eq!(agy_error_verdict(&upstream, STREAM_BROKE), TailVerdict::ServerError);
        assert!(format_agy_error_preview(&upstream, STREAM_BROKE).contains("可重试"));

        let parked = failed_run(Some(1), Some("interrupted"), "error: interrupted");
        assert_eq!(agy_error_verdict(&parked, STREAM_BROKE), TailVerdict::Interrupted);
        assert_eq!(agy_error_verdict(&parked, "interrupted"), TailVerdict::Interrupted);

        // Older agy without finished_reason: keep reading it as an interrupt.
        let legacy = failed_run(Some(1), None, "");
        assert_eq!(agy_error_verdict(&legacy, STREAM_BROKE), TailVerdict::Interrupted);
    }

    #[test]
    fn dns_failure_is_retryable_and_hides_the_url_in_the_preview() {
        use crate::session_probe::TailVerdict;
        let r = failed_run(Some(1), Some("error"), "");
        assert_eq!(agy_error_verdict(&r, DNS_FAIL), TailVerdict::ServerError);
        let preview = format_agy_error_preview(&r, DNS_FAIL);
        assert!(preview.contains("网络"), "{preview}");
        assert!(!preview.contains("googleapis"), "{preview}");
        assert!(format_agy_error_detail(&r, DNS_FAIL).contains(DNS_FAIL));
    }

    #[test]
    fn quota_reads_agy_error_json_and_reset_time() {
        use crate::session_probe::TailVerdict;
        let r = failed_run(Some(1), Some("error"), QUOTA_STDERR);
        let api = r.outcome.api_error.as_ref().expect("AGY_ERROR parsed");
        assert_eq!(api.error_code, Some(429));
        assert_eq!(api.retryable, Some(true));
        assert_eq!(agy_error_verdict(&r, QUOTA), TailVerdict::RateLimited);
        assert_eq!(parse_resets_in_secs(QUOTA), Some(3600 + 27 * 60 + 51));
        assert_eq!(
            parse_resets_in_secs("Resets in 119h44m28s. (response may be truncated)"),
            Some(119 * 3600 + 44 * 60 + 28)
        );
        assert!(format_agy_error_preview(&r, QUOTA).contains("恢复"));
    }

    /// Shape of a real resume (run e417e046, 2026-12-06): every step DONE,
    /// exit 0, empty stderr — yet `result` repeats a quota error the
    /// conversation hit three days earlier, frozen countdown and all.
    fn resume_stream(steps: &[&str], error: &str) -> String {
        let mut out: Vec<String> = steps
            .iter()
            .enumerate()
            .map(|(i, s)| {
                format!(r#"{{"event":"step_update","step_update":{{"conversation_id":"c1","step_index":{i},{s}}}}}"#)
            })
            .collect();
        out.push(format!(
            r#"{{"event":"result","result":{{"conversation_id":"c1","status":"ERROR","response":"done","error":"{error}","finished_reason":"error"}}}}"#
        ));
        out.join("\n")
    }

    fn record(stdout: &str, exit_code: Option<i32>, stderr: &str) -> RunRecord {
        let mut outcome = parse_run_output(stdout);
        outcome.absorb_stderr(stderr);
        RunRecord {
            meta: RunMeta {
                run_id: "r".into(),
                started_ms: 1_796_000_000_000,
                ended_ms: Some(1_796_000_000_000),
                exit_code,
                ..Default::default()
            },
            outcome,
            stderr_tail: last_non_empty_line(stderr),
        }
    }

    const STALE_QUOTA: &str = "Individual quota reached. Please upgrade your subscription to increase your limits. Resets in 119h44m28s.";

    #[test]
    fn carried_over_result_error_on_a_clean_resume_is_not_a_failure() {
        let clean = resume_stream(
            &[
                r#""state":"DONE","step_type":"tool","tool_name":"call_mcp_tool""#,
                r#""state":"DONE","step_type":"agent_response","text_delta":"ok""#,
            ],
            STALE_QUOTA,
        );
        let r = record(&clean, Some(0), "");
        assert!(r.outcome.carried_over_error());
        assert!(!r.outcome.failed());
        assert_eq!(r.error_text(), None);
    }

    #[test]
    fn a_failure_inside_this_run_still_counts() {
        use crate::session_probe::TailVerdict;
        // An error_message step in this run's stream.
        let with_error_step = resume_stream(
            &[
                r#""state":"DONE","step_type":"agent_response""#,
                r#""state":"DONE","step_type":"error_message""#,
            ],
            STALE_QUOTA,
        );
        let r = record(&with_error_step, Some(0), "");
        assert!(r.outcome.failed());
        assert_eq!(r.error_text().as_deref(), Some(STALE_QUOTA));

        // A clean-looking stream but agy printed AGY_ERROR and exited non-zero.
        let clean = resume_stream(&[r#""state":"DONE","step_type":"agent_response""#], QUOTA);
        let r = record(&clean, Some(3), QUOTA_STDERR);
        assert!(r.outcome.failed());
        assert_eq!(agy_error_verdict(&r, QUOTA), TailVerdict::RateLimited);

        // No steps at all (eligibility failure shape): nothing to vouch for the turn.
        let r = record(&resume_stream(&[], STALE_QUOTA), Some(0), "");
        assert!(r.outcome.failed());

        // A parked (interrupted) turn keeps its interrupt reading.
        let mut parked = record(
            &resume_stream(&[r#""state":"DONE","step_type":"agent_response""#], "interrupted"),
            Some(0),
            "",
        );
        parked.outcome.finished_reason = Some("interrupted".into());
        assert!(!parked.outcome.carried_over_error());
        assert!(parked.error_text().is_some());
    }

    #[test]
    fn status_codes_must_stand_alone() {
        assert!(has_status_code("code 503: unavailable", &[503]));
        assert!(has_status_code("(503)", &[503]));
        assert!(!has_status_code("error_id 869760b2-8504-x", &[504]));
        assert!(!has_status_code("ab-504", &[504]));
        assert!(!has_status_code("15003", &[500]));
        let r = failed_run(Some(1), Some("error"), "");
        assert!(matches!(
            agy_error_verdict(&r, "invalid argument, id 1-504"),
            crate::session_probe::TailVerdict::Fatal(_)
        ));
    }

    #[test]
    fn parse_agy_models_folds_efforts_strips_spinner_and_prefixes_non_gemini() {
        let sample = concat!(
            "\r⠋ Fetching available models...\r\x1b[2KFetching available models...\n",
            "gemini-4-neon-high\tGemini 4 Neon (High)\n",
            "gemini-4-neon-xhigh\tGemini 4 Neon (XHigh)\n",
            "gemini-4-neon-medium\tGemini 4 Neon (Medium)\n",
            "gemini-4-neon-low\tGemini 4 Neon (Low)\n",
            "gemini-4-carbon-medium   Gemini 4 Carbon (Medium)\n",
            "gemini-4-carbon-high     Gemini 4 Carbon (High)\n",
            "gemini-4-carbon-low      Gemini 4 Carbon (Low)\n",
            "gemini-4-hydrogen-high\tGemini 4 Hydrogen (High)\n",
            "gemini-4-hydrogen-xhigh\tGemini 4 Hydrogen (XHigh)\n",
            "gemini-4-hydrogen-medium\tGemini 4 Hydrogen (Medium)\n",
            "gemini-4-hydrogen-low\tGemini 4 Hydrogen (Low)\n",
            "gemini-pro-orchestrator-neon\tOrchestrator (Neon)\n",
            "gemini-pro-orchestrator\tOrchestrator (Carbon)\n",
            "gemini-pro-orchestrator-argon\tOrchestrator (Argon)\n",
            "claude-opus-5-5-low\tClaude Opus 5.5 (Low)\n",
            "claude-opus-5-5-medium\tClaude Opus 5.5 (Medium)\n",
            "claude-opus-5-5-high\tClaude Opus 5.5 (High)\n",
            "claude-sonnet-5-5-low     Claude Sonnet 5.5 (Low)\n",
            "claude-sonnet-5-5-medium  Claude Sonnet 5.5 (Medium)\n",
            "claude-sonnet-5-5-high    Claude Sonnet 5.5 (High)\n",
            "\r\x1b[2Kgemini-4-neon-max  Gemini 4 Neon (Max)\n",
        );

        let parsed = parse_agy_models(sample);
        assert_eq!(
            parsed,
            vec![
                AgyModel {
                    id: "gemini-4-neon".into(),
                    label: "Gemini 4 Neon".into(),
                    efforts: vec![
                        "low".into(),
                        "medium".into(),
                        "high".into(),
                        "xhigh".into(),
                        "max".into(),
                    ],
                },
                AgyModel {
                    id: "gemini-4-carbon".into(),
                    label: "Gemini 4 Carbon".into(),
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                },
                AgyModel {
                    id: "gemini-4-hydrogen".into(),
                    label: "Gemini 4 Hydrogen".into(),
                    efforts: vec![
                        "low".into(),
                        "medium".into(),
                        "high".into(),
                        "xhigh".into(),
                    ],
                },
                AgyModel {
                    id: "gemini-pro-orchestrator-neon".into(),
                    label: "Orchestrator (Neon)".into(),
                    efforts: vec![],
                },
                AgyModel {
                    id: "gemini-pro-orchestrator".into(),
                    label: "Orchestrator (Carbon)".into(),
                    efforts: vec![],
                },
                AgyModel {
                    id: "gemini-pro-orchestrator-argon".into(),
                    label: "Orchestrator (Argon)".into(),
                    efforts: vec![],
                },
                AgyModel {
                    id: "agy:claude-opus-5-5".into(),
                    label: "Claude Opus 5.5".into(),
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                },
                AgyModel {
                    id: "agy:claude-sonnet-5-5".into(),
                    label: "Claude Sonnet 5.5".into(),
                    efforts: vec!["low".into(), "medium".into(), "high".into()],
                },
            ]
        );
    }

    #[test]
    fn parse_agy_models_skips_noise_and_deduplicates_efforts() {
        let noisy = concat!(
            "\n",
            "   \n",
            "⠋ Fetching available models...\n",
            "Fetching available models...   still loading\n",
            "gemini-4-neon-high\tGemini 4 Neon (High)\n",
            "gemini-4-neon-high\tGemini 4 Neon (High)\n",
            "gpt-oss-120b-medium  GPT OSS 120B (Medium)\n",
        );
        let parsed = parse_agy_models(noisy);
        assert_eq!(
            parsed,
            vec![
                AgyModel {
                    id: "gemini-4-neon".into(),
                    label: "Gemini 4 Neon".into(),
                    efforts: vec!["high".into()],
                },
                AgyModel {
                    id: "agy:gpt-oss-120b".into(),
                    label: "GPT OSS 120B".into(),
                    efforts: vec!["medium".into()],
                },
            ]
        );
    }

    #[test]
    fn agy_models_cache_is_single_flight_and_keeps_stale_on_failure() {
        let mut cache = AgyModelsCacheState::default();
        let t0 = Instant::now();

        // Cold start: returns None and triggers a single refresh.
        let (cur, spawn1) = cache.snapshot_and_maybe_refresh(t0);
        assert!(cur.is_none());
        assert!(spawn1);

        // Concurrent caller while refreshing: returns None, does NOT spawn a second time.
        let (cur2, spawn2) = cache.snapshot_and_maybe_refresh(t0 + Duration::from_secs(1));
        assert!(cur2.is_none());
        assert!(!spawn2);

        // First refresh succeeds.
        let v1 = vec![AgyModel {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            efforts: vec!["low".into(), "high".into()],
        }];
        cache.finish_refresh(t0 + Duration::from_secs(4), Some(v1.clone()));

        // Within TTL: returns cached list and does not refresh.
        let (hit, spawn3) = cache.snapshot_and_maybe_refresh(t0 + Duration::from_secs(300));
        assert_eq!(hit, Some(v1.clone()));
        assert!(!spawn3);

        // Past 10-minute TTL: immediately returns stale list and triggers one refresh.
        let t_expired = t0 + Duration::from_secs(605);
        let (stale, spawn4) = cache.snapshot_and_maybe_refresh(t_expired);
        assert_eq!(stale, Some(v1.clone()));
        assert!(spawn4);

        // Concurrent caller while stale refresh is in flight: no duplicate spawn.
        let (_, spawn5) = cache.snapshot_and_maybe_refresh(t_expired + Duration::from_secs(1));
        assert!(!spawn5);

        // Refresh fails (None): keeps previous list intact.
        cache.finish_refresh(t_expired + Duration::from_secs(5), None);
        let (kept, spawn6) = cache.snapshot_and_maybe_refresh(t_expired + Duration::from_secs(10));
        assert_eq!(kept, Some(v1));
        assert!(!spawn6);
    }

    #[test]
    fn compute_rates_at_uses_trailing_5min_window_and_decays_against_now() {
        use crate::agy_conv::Generation;

        let base_ms = 1_795_000_000_000u64; // 2026-11-18, neon = $3/M in, $15/M out
        let mk = |offset_secs: i64, out_tokens: u64| Generation {
            key: format!("g-{offset_secs}"),
            timestamp_ms: (base_ms as i64 + offset_secs * 1000) as u64,
            model: Some("gemini-4-neon-high".into()),
            input_tokens: 0,
            output_tokens: out_tokens,
            ..Default::default()
        };

        // Fewer than 2 generations in window → (0, 0).
        let now = base_ms as f64 / 1000.0 + 60.0;
        assert_eq!(compute_rates_at(&[mk(10, 1000)], now), (0.0, 0.0));

        // Out-of-window generation (-400s) is excluded; two in-window rows at +0s and +30s
        // measured at +60s → duration = 60s, tokens = 6000 → 100 tok/s.
        // Cost = 6000 * $15 / 1e6 = $0.09 over 60s → $0.09/min.
        let rows = [mk(-400, 999_999), mk(30, 4_000), mk(0, 2_000)];
        let (tok_s, usd_min) = compute_rates_at(&rows, now);
        assert!((tok_s - 100.0).abs() < 1e-6, "got {tok_s}");
        assert!((usd_min - 0.09).abs() < 1e-9, "got {usd_min}");

        // Measuring 60s later (+120s) decays both rates smoothly by half.
        let (tok_s_later, usd_min_later) = compute_rates_at(&rows, now + 60.0);
        assert!((tok_s_later - 50.0).abs() < 1e-6, "got {tok_s_later}");
        assert!((usd_min_later - 0.045).abs() < 1e-9, "got {usd_min_later}");
    }

    #[test]
    fn build_sessions_at_populates_speed_for_active_and_zeros_for_idle_or_stale_waiting() {
        use crate::agy_conv::fixture::*;

        let tmp = tempfile::tempdir().unwrap();
        let conv_dir = tmp.path().join("conversations");
        std::fs::create_dir_all(&conv_dir).unwrap();
        let db = conv_dir.join("c-spd.db");
        // Two generations at +0s and +4s totalling 1_000_000 output tokens and $18.00 (neon).
        conversation_db(
            &db,
            &[],
            &[
                generation(
                    None,
                    Some("gemini-4-neon-high"),
                    500_000,
                    0,
                    500_000,
                    500_000,
                    0,
                    "resp-1",
                    Some(1_795_000_000_000),
                ),
                generation(
                    None,
                    Some("gemini-4-neon-high"),
                    500_000,
                    0,
                    500_000,
                    500_000,
                    0,
                    "resp-2",
                    Some(1_795_000_004_000),
                ),
            ],
        );

        let running_row = SummaryRow {
            conversation_id: "c-spd".into(),
            workspace_path: Some("/tmp/ws".into()),
            status: "CASCADE_RUN_STATUS_RUNNING".into(),
            last_modified_ms: Some(1_795_000_004_000),
            ..Default::default()
        };
        // At +10s from the first gen (6s after the second), an Active session reports live speed.
        let now_active = 1_795_000_010.0;
        let active = build_sessions_at(&[running_row.clone()], Some(&conv_dir), &[], |_| false, now_active);
        assert_eq!(active[0].status, SessionStatus::Active);
        assert!((active[0].token_speed - 100_000.0).abs() < 1.0, "got {}", active[0].token_speed);
        assert_eq!(active[0].agent_token_speed, active[0].token_speed);
        assert!((active[0].cost_speed_usd_per_min - 108.0).abs() < 1e-3, "got {}", active[0].cost_speed_usd_per_min);

        // An Idle session with the exact same recent generations must silence both rates.
        let idle_row = SummaryRow {
            status: "CASCADE_RUN_STATUS_IDLE".into(),
            ..running_row.clone()
        };
        let idle = build_sessions_at(&[idle_row.clone()], Some(&conv_dir), &[], |_| false, now_active);
        assert_eq!(idle[0].status, SessionStatus::Idle);
        assert_eq!(idle[0].token_speed, 0.0);
        assert_eq!(idle[0].agent_token_speed, 0.0);
        assert_eq!(idle[0].cost_speed_usd_per_min, 0.0);

        // A WaitingInput session keeps speed within 30s, then zeros at >= 30s idle.
        let ended_run = RunRecord {
            meta: RunMeta {
                run_id: "r-done".into(),
                kind: "new".into(),
                workspace: "/tmp/ws".into(),
                prompt: "hi".into(),
                started_ms: 1_795_000_000_000,
                ended_ms: Some(1_795_000_004_000),
                exit_code: Some(0),
                conversation_id: Some("c-spd".into()),
                ..Default::default()
            },
            outcome: RunOutcome { status: Some("DONE".into()), ..Default::default() },
            stderr_tail: None,
        };
        let fresh_wait = build_sessions_at(&[idle_row.clone()], Some(&conv_dir), &[ended_run.clone()], |_| false, 1_795_000_020.0);
        assert_eq!(fresh_wait[0].status, SessionStatus::WaitingInput);
        assert!(fresh_wait[0].token_speed > 0.0);
        let stale_wait = build_sessions_at(&[idle_row], Some(&conv_dir), &[ended_run], |_| false, 1_795_000_040.0);
        assert_eq!(stale_wait[0].status, SessionStatus::WaitingInput);
        assert_eq!(stale_wait[0].token_speed, 0.0);
        assert_eq!(stale_wait[0].cost_speed_usd_per_min, 0.0);
    }

    #[test]
    fn probe_session_treats_stuck_finished_run_as_ended_after_grace_period() {
        use crate::agy_conv::fixture::{sf, step};
        use crate::session_probe::TailVerdict;

        let tmp = tempfile::tempdir().unwrap();
        let runs_dir = tmp.path().join("runs");
        let agy_home = tmp.path().join("agy");
        let conv_dir = agy_home.join("conversations");
        std::fs::create_dir_all(&runs_dir).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();

        // Build a conversation DB with an abandoned PENDING step followed by a
        // DONE terminal planner response (matching post-interrupt recovery).
        let conv_id = "conv-stuck";
        let db = conv_dir.join(format!("{conv_id}.db"));
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER, has_subtrajectory INTEGER, step_format INTEGER, step_payload BLOB, metadata BLOB)",
            [],
        )
        .unwrap();
        let turn_end_ms: u64 = 1_796_192_000_000;
        let p_pending = step(1, turn_end_ms - 60_000, 23, &sf(1, "a.rs"), &[]);
        let p_done = step(3, turn_end_ms, 20, &sf(1, "all done"), &[]);
        conn.execute(
            "INSERT INTO steps VALUES (0, 1, 0, 0, ?1, X'')",
            [&p_pending],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps VALUES (1, 3, 0, 0, ?1, X'')",
            [&p_done],
        )
        .unwrap();
        drop(conn);

        let meta = RunMeta {
            run_id: "r-stuck".into(),
            kind: "new".into(),
            workspace: "/tmp/ws".into(),
            prompt: "do task".into(),
            started_ms: turn_end_ms - 120_000,
            pid: Some(7777),
            conversation_id: Some(conv_id.into()),
            ..Default::default()
        };
        write_meta(&runs_dir, &meta).unwrap();
        std::fs::write(
            runs_dir.join("r-stuck.out"),
            format!(r#"{{"event":"init","conversation_id":"{conv_id}"}}"#),
        )
        .unwrap();

        // Use a `now` well past both turn_end_ms and the temp files' real mtime.
        let file_mtime = mtime_ms(&db)
            .unwrap_or(0)
            .max(mtime_ms(&runs_dir.join("r-stuck.out")).unwrap_or(0));
        let quiet_base = turn_end_ms.max(file_mtime);

        // 1. Within grace window: still treated as running so normal exit wins.
        let (within, stuck_within) = probe_session_at(
            conv_id,
            Some(&runs_dir),
            Some(&agy_home),
            &|pid| pid == 7777,
            quiet_base + STUCK_FINISH_GRACE_MS - 1_000,
            false,
        );
        assert_eq!(within.as_ref().map(|p| (p.running, &p.tail)), Some((true, &TailVerdict::InFlight)));
        assert!(stuck_within.is_none());

        // 2. Past grace window: detected as cleanly ended and flagged to settle.
        let (past, stuck_past) = probe_session_at(
            conv_id,
            Some(&runs_dir),
            Some(&agy_home),
            &|pid| pid == 7777,
            quiet_base + STUCK_FINISH_GRACE_MS + 1_000,
            false,
        );
        let p = past.expect("must probe stuck conversation");
        assert!(!p.running);
        assert_eq!(p.tail, TailVerdict::Ended);
        assert_eq!(p.mtime_ms, Some(turn_end_ms));
        assert_eq!(stuck_past, Some(("r-stuck".to_string(), 7777, turn_end_ms)));

        // 3. Pending decision card protects the live process from settling.
        let (parked, stuck_parked) = probe_session_at(
            conv_id,
            Some(&runs_dir),
            Some(&agy_home),
            &|pid| pid == 7777,
            quiet_base + STUCK_FINISH_GRACE_MS + 1_000,
            true,
        );
        assert_eq!(parked.as_ref().map(|p| p.running), Some(true));
        assert!(stuck_parked.is_none());

        // 4. Previous turn's tail (turn_end_ms <= started_ms) must never close a newer resume run.
        let newer = RunMeta {
            run_id: "r-newer".into(),
            kind: "resume".into(),
            workspace: "/tmp/ws".into(),
            prompt: "follow up".into(),
            started_ms: turn_end_ms + 5_000,
            pid: Some(8888),
            conversation_id: Some(conv_id.into()),
            ..Default::default()
        };
        write_meta(&runs_dir, &newer).unwrap();
        let (resumed, stuck_resumed) = probe_session_at(
            conv_id,
            Some(&runs_dir),
            Some(&agy_home),
            &|pid| pid == 8888,
            quiet_base + STUCK_FINISH_GRACE_MS + 60_000,
            false,
        );
        assert_eq!(resumed.as_ref().map(|p| p.running), Some(true));
        assert!(stuck_resumed.is_none());
    }

    /// Write a conversation DB holding exactly one step.
    fn write_one_step_conv(db: &Path, status: u64, created_ms: u64, body_field: u64, text: &str) {
        use crate::agy_conv::fixture::{sf, step};
        let conn = rusqlite::Connection::open(db).unwrap();
        conn.execute(
            "CREATE TABLE steps (idx INTEGER PRIMARY KEY, status INTEGER, has_subtrajectory INTEGER, step_format INTEGER, step_payload BLOB, metadata BLOB)",
            [],
        )
        .unwrap();
        let payload = step(status, created_ms, body_field, &sf(1, text), &[]);
        conn.execute(
            "INSERT INTO steps VALUES (0, ?1, 0, 0, ?2, X'')",
            rusqlite::params![status as i64, payload],
        )
        .unwrap();
    }

    /// Lay out a main conversation whose turn has settled, plus one subagent
    /// (registered the way agy registers it) and a still-alive run; return
    /// `(runs_dir, agy_home, now_past_grace)`.
    fn stuck_run_with_subagent(
        tmp: &Path,
        child_in_flight: bool,
        child_predates_run: bool,
    ) -> (PathBuf, PathBuf, u64) {
        let runs_dir = tmp.join("runs");
        let agy_home = tmp.join("agy");
        let conv_dir = agy_home.join("conversations");
        let sub_dir = agy_home.join("brain/conv-main/.system_generated/subagents");
        std::fs::create_dir_all(&runs_dir).unwrap();
        std::fs::create_dir_all(&conv_dir).unwrap();
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(
            sub_dir.join("conv-child.json"),
            r#"{"conversationId":"conv-child","state":"SUBAGENT_STATE_ALIVE","spawnStepIndex":3}"#,
        )
        .unwrap();

        let child_db = conv_dir.join("conv-child.db");
        let base = now_ms();
        if child_in_flight {
            // A tool call still pending: the child is mid-turn.
            write_one_step_conv(&child_db, 1, base, 23, "a.rs");
        } else {
            write_one_step_conv(&child_db, 3, base, 20, "child report");
        }
        let child_mtime = mtime_ms(&child_db).unwrap();
        let started_ms = if child_predates_run { child_mtime + 1_000 } else { child_mtime - 10_000 };
        let turn_end_ms = started_ms.max(child_mtime) + 2_000;
        write_one_step_conv(&conv_dir.join("conv-main.db"), 3, turn_end_ms, 20, "dispatched");

        write_meta(
            &runs_dir,
            &RunMeta {
                run_id: "r-sub".into(),
                kind: "new".into(),
                workspace: "/tmp/ws".into(),
                prompt: "dispatch a subagent".into(),
                started_ms,
                pid: Some(4242),
                conversation_id: Some("conv-main".into()),
                ..Default::default()
            },
        )
        .unwrap();
        std::fs::write(runs_dir.join("r-sub.out"), r#"{"event":"init","conversation_id":"conv-main"}"#)
            .unwrap();
        let quiet_base = turn_end_ms
            .max(mtime_ms(&conv_dir.join("conv-main.db")).unwrap_or(0))
            .max(mtime_ms(&runs_dir.join("r-sub.out")).unwrap_or(0));
        (runs_dir, agy_home, quiet_base + STUCK_FINISH_GRACE_MS + 1_000)
    }

    #[test]
    fn stuck_check_spares_run_waiting_on_in_flight_subagent() {
        let tmp = tempfile::tempdir().unwrap();
        let (runs_dir, agy_home, now) = stuck_run_with_subagent(tmp.path(), true, false);
        assert!(has_unsettled_subagent(&agy_home, "conv-main", now - 60_000));

        let (probe, stuck) =
            probe_session_at("conv-main", Some(&runs_dir), Some(&agy_home), &|pid| pid == 4242, now, false);
        assert_eq!(probe.map(|p| p.running), Some(true));
        assert!(stuck.is_none(), "a run waiting on its subagent must not be killed");

        let meta: RunMeta =
            serde_json::from_slice(&std::fs::read(runs_dir.join("r-sub.json")).unwrap()).unwrap();
        let mut runs = vec![RunRecord {
            meta,
            outcome: RunOutcome::default(),
            stderr_tail: None,
        }];
        settle_stuck_runs(&runs_dir, &agy_home.join("conversations"), &mut runs, &|pid| pid == 4242, now);
        assert!(runs[0].meta.ended_ms.is_none(), "settle_stuck_runs must spare it too");
    }

    #[test]
    fn stuck_check_still_settles_once_subagent_has_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let (runs_dir, agy_home, now) = stuck_run_with_subagent(tmp.path(), false, false);
        let (probe, stuck) =
            probe_session_at("conv-main", Some(&runs_dir), Some(&agy_home), &|pid| pid == 4242, now, false);
        assert_eq!(probe.map(|p| p.running), Some(false));
        assert!(stuck.is_some());
    }

    #[test]
    fn stuck_check_ignores_dead_subagent_left_from_an_earlier_run() {
        let tmp = tempfile::tempdir().unwrap();
        let (runs_dir, agy_home, now) = stuck_run_with_subagent(tmp.path(), true, true);
        let (_, stuck) =
            probe_session_at("conv-main", Some(&runs_dir), Some(&agy_home), &|pid| pid == 4242, now, false);
        assert!(stuck.is_some(), "a child last written before this run must not pin it");
    }

    #[test]
    fn settled_clean_run_ignores_trailing_interrupted_error() {
        let r = RunRecord {
            meta: RunMeta {
                run_id: "r-clean".into(),
                kind: "new".into(),
                workspace: "/tmp/ws".into(),
                prompt: "hi".into(),
                started_ms: 1_000,
                ended_ms: Some(5_000),
                exit_code: Some(0),
                settled_clean: true,
                ..Default::default()
            },
            outcome: RunOutcome {
                status: Some("ERROR".into()),
                error: Some("interrupted".into()),
                ..Default::default()
            },
            stderr_tail: Some("interrupted".into()),
        };
        assert!(r.ended());
        assert_eq!(r.error_text(), None);
    }
}
