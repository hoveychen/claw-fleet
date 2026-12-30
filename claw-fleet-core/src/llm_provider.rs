//! LLM provider abstraction — trait + CLI implementations for Claude, Codex and dsh.
//!
//! Each provider wraps its respective CLI tool for non-interactive text completion.
//! The trait is used by `claude_analyze` and `daily_report` modules so that any
//! supported CLI can power session analysis, report summaries, and lesson extraction.

use std::process::Stdio;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::log_debug;

// ── Types ────────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LlmModel {
    pub id: String,
    pub display_name: String,
    /// Short display name of the cross-engine sibling at the same tier
    /// (e.g. Claude "Haiku" pairs with Codex "Luna"). Populated by
    /// `all_provider_infos`; the UI shows it as a `Haiku / Luna` suffix when
    /// both engines are active so the tier alignment is visible. `None` when
    /// there is no other engine to align against.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub aligned_display: Option<String>,
}

impl LlmModel {
    fn new(id: impl Into<String>, display_name: impl Into<String>) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
            aligned_display: None,
        }
    }
}

/// Snapshot of a provider's identity + available models (for UI display).
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LlmProviderInfo {
    pub name: String,
    pub display_name: String,
    pub available: bool,
    pub models: Vec<LlmModel>,
    pub default_fast_model: String,
    pub default_standard_model: String,
}

/// Persisted user config: which provider + models to use for analysis tasks.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct LlmConfig {
    pub provider: String,
    pub fast_model: String,
    pub standard_model: String,
    /// Preferred provider for daily-report AI work. Reports automatically use
    /// the other monitored provider when this one is rate-limited. `None`
    /// preserves legacy configs by inheriting `provider`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub daily_report_preference: Option<String>,
    /// Whether the nightly report pass distills lessons on its own. Off unless
    /// the user turns it on: each run reads every transcript active that day in
    /// full (5.8 GB measured on a busy machine), and again for each provider it
    /// falls back to. Explicit requests (`fleet report --lessons`) ignore it.
    #[serde(default)]
    pub daily_report_lessons: bool,
}

impl Default for LlmConfig {
    fn default() -> Self {
        Self {
            provider: "claude".into(),
            fast_model: "haiku".into(),
            standard_model: "sonnet".into(),
            daily_report_preference: Some("claude".into()),
            daily_report_lessons: false,
        }
    }
}

impl LlmConfig {
    pub fn load() -> Self {
        let Some(path) = config_path() else {
            return Self::default();
        };
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path().ok_or_else(|| "cannot determine home dir".to_string())?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let json = serde_json::to_string_pretty(self).map_err(|e| e.to_string())?;
        std::fs::write(path, json).map_err(|e| e.to_string())
    }

    pub fn effective_daily_report_preference(&self) -> &str {
        self.daily_report_preference
            .as_deref()
            .filter(|name| matches!(*name, "claude" | "codex" | "dsh"))
            .or_else(|| {
                matches!(self.provider.as_str(), "claude" | "codex" | "dsh")
                    .then_some(self.provider.as_str())
            })
            .unwrap_or("claude")
    }
}

fn config_path() -> Option<std::path::PathBuf> {
    crate::session::real_home_dir().map(|home| home.join(".fleet").join("llm-config.json"))
}

/// Process-wide current config, for callers with no handle on the owning
/// state (the mobile relay's `guard_analyze`). The desktop backend and the
/// `fleet serve` `/llm/config` handler mirror their updates here; readers fall
/// back to `LlmConfig::default()` until the first update — the same effective
/// behavior both hosts already have at boot.
static SHARED_CONFIG: std::sync::Mutex<Option<LlmConfig>> = std::sync::Mutex::new(None);

pub fn set_shared_config(cfg: LlmConfig) {
    *SHARED_CONFIG.lock().unwrap() = Some(cfg);
}

pub fn shared_config() -> LlmConfig {
    SHARED_CONFIG.lock().unwrap().clone().unwrap_or_default()
}

// ── Trait ─────────────────────────────────────────────────────────────────────

/// Real token + cost numbers as reported by the underlying provider.
/// Present only when the CLI emits structured usage (Claude `--output-format json`);
/// `None` for providers that return text only.
#[derive(Clone, Debug, Default)]
pub struct CompletionUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_creation_tokens: u64,
    /// The 1-hour-TTL subset of `cache_creation_tokens`; the CLI reports it under
    /// `usage.cache_creation.ephemeral_1h_input_tokens`.
    pub cache_creation_1h_tokens: u64,
    pub cache_read_tokens: u64,
    pub total_cost_usd: f64,
}

/// Result of a `complete` call — always has text, may have real usage.
#[derive(Clone, Debug)]
pub struct Completion {
    pub text: String,
    pub usage: Option<CompletionUsage>,
}

pub trait LlmProvider: Send + Sync {
    /// Short identifier: "claude", "codex", "dsh".
    fn name(&self) -> &str;
    /// Human-readable display name.
    fn display_name(&self) -> &str;
    /// Whether the CLI binary is found on this machine.
    fn is_available(&self) -> bool;
    /// List models this provider supports.
    fn list_models(&self) -> Vec<LlmModel>;
    /// Recommended model for quick / cheap tasks (e.g. outcome classification).
    fn default_fast_model(&self) -> &str;
    /// Recommended model for complex tasks (e.g. report summaries, lessons).
    fn default_standard_model(&self) -> &str;
    /// Send a prompt and return the completion. Blocks up to `timeout`.
    /// When available, `Completion.usage` carries provider-reported token/cost
    /// numbers; otherwise callers fall back to character-based estimation.
    fn complete(&self, prompt: &str, model: &str, timeout: Duration) -> Option<Completion>;
}

// ── Shared helpers ───────────────────────────────────────────────────────────

/// Kill a process by PID in a cross-platform way.
pub fn kill_process(pid: u32) {
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGKILL);
    }
    #[cfg(windows)]
    {
        let _ = crate::process_util::command("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Resolve a binary name to its full path, checking `which`/`where` and common
/// install locations.
fn resolve_binary(name: &str, extra_paths: &[&str]) -> Option<String> {
    #[cfg(unix)]
    let which = "which";
    #[cfg(not(unix))]
    let which = "where";

    if let Ok(output) = crate::process_util::command(which).arg(name).output() {
        if output.status.success() {
            let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !path.is_empty() {
                return Some(path);
            }
        }
    }

    for tpl in extra_paths {
        let expanded = if tpl.starts_with("~/") {
            if let Some(home) = crate::session::real_home_dir() {
                home.join(&tpl[2..]).to_string_lossy().to_string()
            } else {
                continue;
            }
        } else {
            tpl.to_string()
        };
        if std::path::Path::new(&expanded).exists() {
            return Some(expanded);
        }
    }

    None
}

/// Spawn a CLI process with piped stdout, suppressed stderr/stdin, and a
/// timeout.  Returns the stdout content on success, or None on failure/timeout.
fn run_cli(
    bin: &str,
    args: &[&str],
    envs: &[(String, String)],
    timeout: Duration,
    tag: &str,
) -> Option<String> {
    run_cli_in(bin, args, envs, None, timeout, tag)
}

/// [`run_cli`] with an explicit working directory.
fn run_cli_in(
    bin: &str,
    args: &[&str],
    envs: &[(String, String)],
    cwd: Option<&std::path::Path>,
    timeout: Duration,
    tag: &str,
) -> Option<String> {
    // Only log the binary and flag names, not prompt content (which can be huge).
    let safe_args: Vec<&str> = args
        .iter()
        .map(|a| if a.len() > 80 { "<prompt…>" } else { a })
        .collect();
    log_debug(&format!("[{tag}] spawning: {bin} {}", safe_args.join(" ")));
    let mut cmd = crate::process_util::command(bin);
    for (key, value) in envs {
        cmd.env(key, value);
    }
    if let Some(dir) = cwd {
        cmd.current_dir(dir);
    }
    let child = match cmd
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(Stdio::null())
        .spawn()
    {
        Ok(c) => c,
        Err(e) => {
            log_debug(&format!("[{tag}] failed to spawn: {e}"));
            return None;
        }
    };

    let (tx, rx) = mpsc::channel();
    let child_id = child.id();
    std::thread::spawn(move || {
        let result = child.wait_with_output();
        let _ = tx.send(result);
    });

    let output = match rx.recv_timeout(timeout) {
        Ok(Ok(output)) if output.status.success() => output,
        Ok(Ok(output)) => {
            log_debug(&format!("[{tag}] exited with status {}", output.status));
            return None;
        }
        Ok(Err(e)) => {
            log_debug(&format!("[{tag}] wait error: {e}"));
            return None;
        }
        Err(_) => {
            log_debug(&format!(
                "[{tag}] timed out after {}s, killing pid={child_id}",
                timeout.as_secs()
            ));
            kill_process(child_id);
            return None;
        }
    };

    let raw = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if raw.is_empty() {
        log_debug(&format!("[{tag}] empty response"));
        return None;
    }

    Some(raw)
}

// ── Claude CLI provider ──────────────────────────────────────────────────────

pub struct ClaudeCliProvider {
    bin_path: Option<String>,
    /// Run as a bare completion: see [`ClaudeCliProvider::lean`].
    lean: bool,
}

/// System prompt of a lean completion — replaces Claude Code's own.
pub(crate) const LEAN_SYSTEM_PROMPT: &str =
    "You are a careful assistant. Answer exactly in the format the user asks for.";

impl ClaudeCliProvider {
    pub fn new() -> Self {
        // Use the unified discoverer so the LLM-completion path benefits from
        // the same IDE-extension scan and user override that auto-resume uses.
        let config = crate::claude_binary::ClaudeBinaryConfig::load();
        let bin_path =
            crate::claude_binary::resolve(config.override_path.as_deref()).map(|b| b.path);
        Self {
            bin_path,
            lean: false,
        }
    }

    /// A provider whose calls carry none of Claude Code's agent context: no
    /// tools, no MCP servers, no user settings or CLAUDE.md (`--setting-sources
    /// project` from an empty working directory), and a one-line system prompt
    /// in place of Claude Code's. Measured 2026-10-21 on Haiku: a one-sentence
    /// prompt went from ~21.9K context tokens ($0.0176) to 450 ($0.0012).
    ///
    /// For plain prompt-in / text-out work (library summaries and filing). The
    /// default provider keeps the full context for callers that may rely on it.
    pub fn lean() -> Self {
        Self {
            lean: true,
            ..Self::new()
        }
    }
}

/// Argv of a lean completion (see [`ClaudeCliProvider::lean`]).
pub fn lean_claude_args<'a>(prompt: &'a str, model: &'a str) -> Vec<&'a str> {
    vec![
        "-p",
        prompt,
        "--model",
        model,
        "--no-session-persistence",
        "--output-format",
        "json",
        "--tools",
        "",
        "--setting-sources",
        "project",
        "--strict-mcp-config",
        "--system-prompt",
        LEAN_SYSTEM_PROMPT,
        "--max-turns",
        "1",
    ]
}

/// Environment of a lean completion: extended thinking off. Measured
/// 2026-10-21 on a ~3K-token library summary prompt (Haiku): output went from
/// 1,484 tokens ($0.0140) to 198 ($0.0075) with an equally good summary — a
/// short JSON answer gains nothing from a hidden reasoning pass.
pub fn lean_claude_env() -> Vec<(String, String)> {
    vec![("MAX_THINKING_TOKENS".into(), "0".into())]
}

/// An empty directory to run lean completions in, so `--setting-sources
/// project` finds no project settings or CLAUDE.md.
fn lean_cwd() -> Option<std::path::PathBuf> {
    let dir = std::env::temp_dir().join("fleet-lean-llm");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

impl LlmProvider for ClaudeCliProvider {
    fn name(&self) -> &str {
        "claude"
    }
    fn display_name(&self) -> &str {
        "Claude Code"
    }

    fn is_available(&self) -> bool {
        self.bin_path.is_some()
    }

    fn list_models(&self) -> Vec<LlmModel> {
        vec![
            LlmModel::new("fable", "Fable"),
            LlmModel::new("opus", "Opus"),
            LlmModel::new("sonnet", "Sonnet"),
            LlmModel::new("haiku", "Haiku"),
        ]
    }

    fn default_fast_model(&self) -> &str {
        "haiku"
    }
    fn default_standard_model(&self) -> &str {
        "sonnet"
    }

    fn complete(&self, prompt: &str, model: &str, timeout: Duration) -> Option<Completion> {
        let bin = self.bin_path.as_deref()?;
        if self.lean {
            let cwd = lean_cwd()?;
            let raw = run_cli_in(
                bin,
                &lean_claude_args(prompt, model),
                &lean_claude_env(),
                Some(&cwd),
                timeout,
                "llm:claude-lean",
            )?;
            return parse_claude_json_response(&raw);
        }
        // `--output-format json` makes Claude Code emit a single JSON object with
        // `result` (the text) and a `usage` block carrying real token counts
        // (including the ~36k cache_creation tokens CLI injects from its
        // bundled system prompt / CLAUDE.md / tool defs). Without this flag the
        // CLI only prints the assistant text, which forced us to estimate —
        // and that estimate was off by orders of magnitude because we couldn't
        // see the cache-creation head.
        let raw = run_cli(
            bin,
            &[
                "-p",
                prompt,
                "--model",
                model,
                "--no-session-persistence",
                "--output-format",
                "json",
            ],
            &[],
            timeout,
            "llm:claude",
        )?;
        parse_claude_json_response(&raw)
    }
}

/// Parse Claude Code's `--output-format json` response into a `Completion`.
/// Returns `None` on malformed JSON or when the run reported an error.
pub(crate) fn parse_claude_json_response(raw: &str) -> Option<Completion> {
    let v: serde_json::Value = match serde_json::from_str(raw) {
        Ok(v) => v,
        Err(e) => {
            log_debug(&format!("[llm:claude] json parse failed: {e}"));
            return None;
        }
    };
    if v.get("is_error").and_then(|b| b.as_bool()).unwrap_or(false) {
        log_debug("[llm:claude] response marked is_error=true");
        return None;
    }
    let text = v.get("result").and_then(|r| r.as_str())?.to_string();
    let usage = v.get("usage").map(|u| {
        // `usage` reports only the LAST iteration's raw input/output, while
        // `total_cost_usd` is billed over the whole call — reading tokens from
        // one and cost from the other leaves them on different bases and Fleet's
        // receipt lines can never reconcile (real probe: `usage.input_tokens`
        // 10 against `modelUsage.inputTokens` 530). `modelUsage` is the
        // per-model aggregate the cost is computed from, so prefer it and sum
        // across models — the same set `total_cost_usd` covers.
        let mu = v.get("modelUsage").and_then(|m| m.as_object());
        let sum = |field: &str| -> Option<u64> {
            let m = mu?;
            if m.is_empty() {
                return None;
            }
            Some(
                m.values()
                    .map(|e| e.get(field).and_then(|n| n.as_u64()).unwrap_or(0))
                    .sum(),
            )
        };
        let pick = |mu_field: &str, usage_field: &str| -> u64 {
            sum(mu_field)
                .unwrap_or_else(|| u.get(usage_field).and_then(|n| n.as_u64()).unwrap_or(0))
        };
        CompletionUsage {
            input_tokens: pick("inputTokens", "input_tokens"),
            output_tokens: pick("outputTokens", "output_tokens"),
            cache_creation_tokens: pick("cacheCreationInputTokens", "cache_creation_input_tokens"),
            // `modelUsage` carries no TTL split, so the breakdown always comes
            // from `usage.cache_creation` (its cache totals agree with
            // `modelUsage`'s — both are per-call sums).
            cache_creation_1h_tokens: crate::model_cost::parse_cache_creation_1h(Some(u)),
            cache_read_tokens: pick("cacheReadInputTokens", "cache_read_input_tokens"),
            total_cost_usd: v
                .get("total_cost_usd")
                .and_then(|n| n.as_f64())
                .unwrap_or(0.0),
        }
    });
    Some(Completion { text, usage })
}

// ── Codex CLI provider ───────────────────────────────────────────────────────

pub struct CodexCliProvider {
    bin_path: Option<String>,
}

impl CodexCliProvider {
    pub fn new() -> Self {
        let bin_path = resolve_binary(
            "codex",
            &[
                "~/.local/bin/codex",
                "/usr/local/bin/codex",
                "/opt/homebrew/bin/codex",
            ],
        );
        Self { bin_path }
    }
}

/// Build a minimal CODEX_HOME at `clean` that carries the credentials from
/// `source` but none of its guidance: `codex exec` unconditionally loads
/// `$CODEX_HOME/AGENTS.md`, which on Fleet machines holds the injected
/// interaction/PRD rules ("address the user as Boss", end turns with a
/// decision card). Those bled into pure text generation — the 2026-07-16
/// daily-report summary came out in decision-card voice. There is no CLI flag
/// to skip the file (`-c project_doc_max_bytes=0` does not affect it; verified
/// live), so isolation via a stripped-down home is the only lever.
///
/// Links `auth.json` (required) and `models_cache.json` (optional) and removes
/// any stray `AGENTS.md`/`config.toml`, so a stale copy can never resurrect
/// the guidance. Idempotent; call before every spawn.
fn prepare_clean_codex_home(
    source: &std::path::Path,
    clean: &std::path::Path,
) -> Result<(), String> {
    if !source.join("auth.json").exists() {
        return Err(format!("no auth.json under {}", source.display()));
    }
    std::fs::create_dir_all(clean).map_err(|e| format!("create {}: {e}", clean.display()))?;
    let remove_entry = |p: &std::path::Path| -> Result<(), String> {
        if p.symlink_metadata().is_ok() {
            std::fs::remove_file(p).map_err(|e| format!("remove {}: {e}", p.display()))?;
        }
        Ok(())
    };
    for stray in ["AGENTS.md", "config.toml"] {
        remove_entry(&clean.join(stray))?;
    }
    for name in ["auth.json", "models_cache.json"] {
        let src = source.join(name);
        if !src.exists() {
            continue;
        }
        let dst = clean.join(name);
        // Re-link fresh every call: if a codex run replaced the symlink with a
        // regular file (e.g. an atomic token-refresh rewrite), heal it here.
        remove_entry(&dst)?;
        #[cfg(unix)]
        std::os::unix::fs::symlink(&src, &dst)
            .map_err(|e| format!("link {}: {e}", dst.display()))?;
        // Symlinks need elevated privileges on Windows; a per-call copy stays
        // fresh enough because we rebuild it before every spawn.
        #[cfg(not(unix))]
        std::fs::copy(&src, &dst)
            .map(|_| ())
            .map_err(|e| format!("copy {}: {e}", dst.display()))?;
    }
    Ok(())
}

/// CODEX_HOME override pointing at the clean home, or empty (= use the real
/// home, guidance bleed and all) when it cannot be prepared — a degraded run
/// beats no run.
fn clean_codex_home_env() -> Vec<(String, String)> {
    let Some(home) = crate::session::real_home_dir() else {
        return Vec::new();
    };
    let source = home.join(".codex");
    let clean = home.join(".fleet").join("codex-clean-home");
    match prepare_clean_codex_home(&source, &clean) {
        Ok(()) => vec![("CODEX_HOME".into(), clean.to_string_lossy().into_owned())],
        Err(e) => {
            log_debug(&format!(
                "[llm:codex] clean CODEX_HOME unavailable ({e}), using default home"
            ));
            Vec::new()
        }
    }
}

impl LlmProvider for CodexCliProvider {
    fn name(&self) -> &str {
        "codex"
    }
    fn display_name(&self) -> &str {
        "Codex"
    }

    fn is_available(&self) -> bool {
        self.bin_path.is_some()
    }

    fn list_models(&self) -> Vec<LlmModel> {
        // Read from ~/.codex/models_cache.json (written by the Codex CLI on login).
        // Falls back to a small hardcoded set if the cache is missing.
        if let Some(models) = parse_codex_models_cache() {
            if !models.is_empty() {
                return models;
            }
        }
        // Fallback when the cache is missing. Keep these to models a current
        // ChatGPT-account login can actually run — the older `*-codex` /
        // `*-codex-mini` slugs 400 with "not supported when using Codex with a
        // ChatGPT account" (verified live).
        codex_fallback_models()
    }

    // GPT-6 Luna for the fast slot, GPT-6 Sol for the standard one: both are
    // cheaper than the 5.6 Luna / Terra they replace ($0.10/$0.50 and $2/$10)
    // and both answered a live `codex exec` under a ChatGPT login (2026-09-22).
    // That login check matters: the defaults before 5.6 (`gpt-5.1-codex-mini` /
    // `gpt-5.3-codex`) 400 under a ChatGPT account, so any scenario using Codex
    // as its analysis provider failed.
    fn default_fast_model(&self) -> &str {
        "gpt-6-luna"
    }
    fn default_standard_model(&self) -> &str {
        "gpt-6-sol"
    }

    fn complete(&self, prompt: &str, model: &str, timeout: Duration) -> Option<Completion> {
        let bin = self.bin_path.as_deref()?;
        // exec: non-interactive mode (stdout = final message only)
        // --ephemeral: don't persist session
        // (no `--full-auto`: codex 0.155 removed it and rejects the whole
        // command line with "unexpected argument"; `exec` never prompts anyway,
        // and its replacement `--approve-for-me` forces a workspace-write
        // sandbox, which would undo `--sandbox read-only` below)
        // --skip-git-repo-check: we're not in a repo context
        // --sandbox read-only: prevent file writes (pure text generation)
        // CODEX_HOME=<clean home>: keep the global AGENTS.md guidance out of
        // pure text generation (see prepare_clean_codex_home).
        let text = run_cli(
            bin,
            &[
                "exec",
                prompt,
                "-m",
                model,
                "--ephemeral",
                "--skip-git-repo-check",
                "--sandbox",
                "read-only",
            ],
            &clean_codex_home_env(),
            timeout,
            "llm:codex",
        )?;
        Some(Completion { text, usage: None })
    }
}

/// Codex models to offer when `~/.codex/models_cache.json` is missing.
///
/// Taken from the catalog rather than restated here. The list this replaced had
/// to be kept in step with `models.toml`, the two UI pickers and the guidance
/// sheet by hand — four copies of "which Codex models exist", which is three too
/// many. `gpt-5.5` joins the fallback set as a result; it was already in every
/// other copy and its absence here was an oversight, not a decision.
fn codex_fallback_models() -> Vec<LlmModel> {
    crate::model_catalog::listed_models("codex")
        .into_iter()
        .map(|e| LlmModel::new(&e.id, e.display()))
        .collect()
}

/// Whether a `models_cache.json` row should be offered in a picker.
///
/// The cache marks this with `visibility` (`"list"` / `"hide"`), which is the
/// only key it actually carries. This used to test `is_hidden` — a key the file
/// has never had — so the filter was a no-op and the picker offered Codex's
/// internal rows: on this machine `gpt-reserve` and `codex-auto-review`, neither
/// of which is a model anyone should be selecting as an analysis provider.
///
/// A row with no `visibility` at all is kept: an unfamiliar cache shape should
/// under-filter (offer a model that maybe shouldn't be listed) rather than
/// over-filter into an empty list, which would silently fall back to the
/// hardcoded set.
fn codex_model_is_listed(m: &serde_json::Value) -> bool {
    match m.get("visibility").and_then(|v| v.as_str()) {
        Some(v) => !v.eq_ignore_ascii_case("hide"),
        None => true,
    }
}

/// Read `~/.codex/models_cache.json` and return the models it lists.
fn parse_codex_models_cache() -> Option<Vec<LlmModel>> {
    let path = crate::session::real_home_dir()?
        .join(".codex")
        .join("models_cache.json");
    let content = std::fs::read_to_string(path).ok()?;
    parse_codex_models_doc(&content)
}

/// [`parse_codex_models_cache`] against a document, so tests can supply a cache
/// shape instead of depending on whatever the developer's Codex login wrote.
fn parse_codex_models_doc(content: &str) -> Option<Vec<LlmModel>> {
    let val: serde_json::Value = serde_json::from_str(content).ok()?;

    // The cache is either `{ "models": [...] }` or a bare array.
    let arr = val
        .get("models")
        .and_then(|v| v.as_array())
        .or_else(|| val.as_array())?;

    let models: Vec<LlmModel> = arr
        .iter()
        .filter(|m| codex_model_is_listed(m))
        .filter_map(|m| {
            let slug = m.get("slug").and_then(|v| v.as_str())?;
            let display = m
                .get("display_name")
                .and_then(|v| v.as_str())
                .unwrap_or(slug);
            Some(LlmModel::new(slug, display))
        })
        .collect();

    Some(models)
}

// ── dsh CLI provider ────────────────────────────────────────────────────────

pub struct DshCliProvider {
    bin_path: Option<String>,
}

impl DshCliProvider {
    pub fn new() -> Self {
        let bin_path = resolve_binary(
            "dsh",
            &[
                "/opt/homebrew/bin/dsh",
                "/usr/local/bin/dsh",
                "~/.local/bin/dsh",
            ],
        );
        Self { bin_path }
    }
}

/// Split a dsh model spec (`provider/model`) into its two halves. A bare id
/// (no `/`) rides the built-in `deepseek-official` route — the only route the
/// internal LLM catalog lists, so this branch is defensive only.
fn split_dsh_model_spec(spec: &str) -> (&str, &str) {
    match spec.split_once('/') {
        Some((provider, model)) => (provider, model),
        None => ("deepseek-official", spec),
    }
}

/// The `--patch` overlay that forces the per-call model.
///
/// The isolated home carries no `settings.yaml`, so `agent-default-model`
/// resolves from composition alone — and this patch is the composition entry.
/// Without it the headless runner would fall back to the bundle default
/// (`deepseek-flash`) and a selected model would silently never take effect.
fn dsh_model_patch(provider: &str, model: &str) -> String {
    format!("- id: agent-default-model\n  config:\n    provider: {provider}\n    model: {model}\n")
}

/// A per-call isolated `DSH_HOME`, removed on drop.
///
/// Hand-rolled instead of `tempfile::TempDir` because `tempfile` is a
/// dev-dependency only — production code must not link it.
struct DshHome {
    path: std::path::PathBuf,
}

impl Drop for DshHome {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Build a per-call isolated `DSH_HOME` for a one-shot headless run.
///
/// Mirrors the Codex `clean CODEX_HOME` isolation. The real `~/.dsh` carries
/// Fleet's per-turn context injection (`cordis.patch.yml`) and the user's saved
/// `agent-default-model` (`settings.yaml`), both of which must stay out of pure
/// text generation: the former would bleed PRD/decision-card voice into a
/// daily-report summary (the exact bug Codex's clean home fixed on 2026-07-16),
/// the latter would override the per-call model. A fresh home keeps only the
/// credential file, so the run is authorised but otherwise clean.
///
/// Returns `None` when no credentials can be found to copy — an unauthorised
/// run would fail anyway, so report the provider as unavailable up front.
fn prepare_dsh_home() -> Option<DshHome> {
    let home = crate::session::real_home_dir()?;
    let creds = home.join(".dsh").join(".credentials.yaml");
    if !creds.exists() {
        return None;
    }
    let path = std::env::temp_dir().join(format!(
        "fleet-dsh-llm-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0),
    ));
    std::fs::create_dir_all(&path).ok()?;
    if std::fs::copy(&creds, path.join(".credentials.yaml")).is_err() {
        let _ = std::fs::remove_dir_all(&path);
        return None;
    }
    Some(DshHome { path })
}

impl LlmProvider for DshCliProvider {
    fn name(&self) -> &str {
        "dsh"
    }
    fn display_name(&self) -> &str {
        "DeepSeek Harness"
    }

    fn is_available(&self) -> bool {
        self.bin_path.is_some()
    }

    fn list_models(&self) -> Vec<LlmModel> {
        // Only the built-in `deepseek-official` route is catalogued (the
        // openrouter models are per-user and their effort ladders vary); see
        // models.toml's dsh section. The single listed model is V4.1 Flash.
        crate::model_catalog::listed_models("dsh")
            .into_iter()
            .map(|e| LlmModel::new(&e.id, e.display()))
            .collect()
    }

    // Flash is dsh's only current listed model; it serves both the fast and
    // standard slots. There is no distinct cheap/fast tier in the built-in
    // route, and `deepseek-v4-pro` is being retired (routed to Flash from
    // 2026-09-14), so no separate premium model is offered.
    fn default_fast_model(&self) -> &str {
        "deepseek-official/deepseek-flash"
    }
    fn default_standard_model(&self) -> &str {
        "deepseek-official/deepseek-flash"
    }

    fn complete(&self, prompt: &str, model: &str, timeout: Duration) -> Option<Completion> {
        let bin = self.bin_path.as_deref()?;
        let home = prepare_dsh_home()?;
        let (provider, model) = split_dsh_model_spec(model);
        let patch_path = home.path.join("model.patch.yml");
        std::fs::write(&patch_path, dsh_model_patch(provider, model)).ok()?;

        // `--profile headless`: one task, final assistant message on stdout
        // (reasoning deltas on stderr, suppressed by run_cli), exit 0 when the
        // turn completes. A non-zero exit or timeout makes run_cli return None,
        // which lets `complete_routed` fall through to the next provider.
        let text = run_cli(
            bin,
            &[
                "--profile",
                "headless",
                "--patch",
                patch_path.to_str()?,
                prompt,
            ],
            &[("DSH_HOME".into(), home.path.to_string_lossy().into_owned())],
            timeout,
            "llm:dsh",
        )?;
        Some(Completion { text, usage: None })
    }
}

// ── Provider registry ────────────────────────────────────────────────────────

/// Create a provider by name.
pub fn resolve_provider(name: &str) -> Option<Box<dyn LlmProvider>> {
    match name {
        "claude" => Some(Box::new(ClaudeCliProvider::new())),
        "codex" => Some(Box::new(CodexCliProvider::new())),
        "dsh" => Some(Box::new(DshCliProvider::new())),
        _ => None,
    }
}

/// Return info snapshots for all known providers, including a "none" (disabled)
/// option at the end.
pub fn all_provider_infos() -> Vec<LlmProviderInfo> {
    let providers: Vec<Box<dyn LlmProvider>> = vec![
        Box::new(ClaudeCliProvider::new()),
        Box::new(CodexCliProvider::new()),
        Box::new(DshCliProvider::new()),
    ];

    let mut infos: Vec<LlmProviderInfo> = providers
        .into_iter()
        .map(|p| {
            let name = p.name().to_string();
            let models = p
                .list_models()
                .into_iter()
                .map(|m| LlmModel {
                    aligned_display: aligned_tier_label(&name, &m.id),
                    ..m
                })
                .collect();
            LlmProviderInfo {
                display_name: p.display_name().into(),
                available: p.is_available(),
                models,
                default_fast_model: p.default_fast_model().into(),
                default_standard_model: p.default_standard_model().into(),
                name,
            }
        })
        .collect();

    // "none" — disable LLM analysis entirely.
    infos.push(LlmProviderInfo {
        name: "none".into(),
        display_name: "Disabled".into(),
        available: true,
        models: vec![],
        default_fast_model: String::new(),
        default_standard_model: String::new(),
    });

    infos
}

// ── Quota-aware provider routing ────────────────────────────────────────────

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QuotaState {
    Healthy,
    Limited,
    Unknown,
}

pub struct LlmRoute {
    pub provider: Box<dyn LlmProvider>,
    pub model: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ModelSlot {
    Fast,
    Standard,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ModelTier {
    Fast,
    Standard,
    Premium,
}

/// Which capability tier a model sits in.
///
/// The catalog (`models.toml`) is asked first — it states this outright, for
/// every model either picker can offer. The substring pass below is the fallback
/// for ids the catalog does not name: a dsh model behind someone's openrouter
/// block, or a slug newer than this build. It used to be the *only* pass, which
/// meant the tiering silently depended on model names continuing to contain
/// "haiku" / "sol" / "terra" forever.
fn model_tier(model: &str, fallback: ModelSlot) -> ModelTier {
    if let Some(t) = crate::model_catalog::tier(model) {
        match t {
            "fast" => return ModelTier::Fast,
            "standard" => return ModelTier::Standard,
            "premium" => return ModelTier::Premium,
            _ => {}
        }
    }
    let model = model.to_ascii_lowercase();
    if model.contains("haiku") || model.contains("luna") {
        ModelTier::Fast
    } else if model.contains("opus")
        || model.contains("fable")
        || model.contains("sol")
        || model.contains("astra")
    {
        ModelTier::Premium
    } else if model.contains("sonnet") || model.contains("terra") {
        ModelTier::Standard
    } else {
        match fallback {
            ModelSlot::Fast => ModelTier::Fast,
            ModelSlot::Standard => ModelTier::Standard,
        }
    }
}

fn equivalent_model(target_provider: &str, selected_model: &str, slot: ModelSlot) -> String {
    match (target_provider, model_tier(selected_model, slot)) {
        ("claude", ModelTier::Fast) => "haiku",
        ("claude", ModelTier::Standard) => "sonnet",
        ("claude", ModelTier::Premium) => "opus",
        // GPT-6 has no Terra, so the standard slot shares Sol with premium —
        // the same model `default_standard_model` already runs Codex analysis on.
        ("codex", ModelTier::Fast) => "gpt-6-luna",
        ("codex", ModelTier::Standard) => "gpt-6-sol",
        ("codex", ModelTier::Premium) => "gpt-6-sol",
        // dsh's built-in route offers a single current model (V4.1 Flash),
        // standard tier; `deepseek-v4-pro` is retired (routed to Flash from
        // 2026-09-14). Every tier therefore maps onto Flash — there is no
        // distinct cheap/premium model left to preserve.
        ("dsh", ModelTier::Fast) => "deepseek-official/deepseek-flash",
        ("dsh", ModelTier::Standard) => "deepseek-official/deepseek-flash",
        ("dsh", ModelTier::Premium) => "deepseek-official/deepseek-flash",
        _ => selected_model,
    }
    .to_string()
}

/// Compact tier label for a model id, for the cross-engine `Haiku / Luna`
/// pairing shown in settings. Codex slugs (`gpt-6-luna`, `gpt-5.6-luna`) collapse to their
/// tier word (`Luna`); Claude ids (`haiku`) title-case to their display name
/// (`Haiku`). Deliberately not the full Codex `displayName` ("GPT-5.6-Luna"),
/// which would be too verbose as a suffix.
fn tier_label(id: &str) -> String {
    let base = id
        .strip_prefix("gpt-6-")
        .or_else(|| id.strip_prefix("gpt-5.6-"))
        .unwrap_or(id);
    let mut chars = base.chars();
    match chars.next() {
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
        None => String::new(),
    }
}

/// Label of the same-tier model in the *other* engine, or `None` when the
/// provider has no counterpart to align against. Uses `equivalent_model` as the
/// single source of truth for which sibling maps to which tier.
fn aligned_tier_label(provider: &str, id: &str) -> Option<String> {
    let other = match provider {
        "claude" => "codex",
        "codex" => "claude",
        _ => return None,
    };
    Some(tier_label(&equivalent_model(
        other,
        id,
        ModelSlot::Standard,
    )))
}

fn rank_providers(preference: &str, states: &[(String, QuotaState)]) -> Vec<String> {
    let mut usable: Vec<&(String, QuotaState)> = states
        .iter()
        .filter(|(_, state)| *state != QuotaState::Limited)
        .collect();
    usable.sort_by_key(|(name, state)| {
        (
            usize::from(name != preference),
            usize::from(*state == QuotaState::Unknown),
        )
    });
    usable.into_iter().map(|(name, _)| name.clone()).collect()
}

fn claude_quota_state() -> QuotaState {
    const MAX_SNAPSHOT_AGE_MS: i64 = 20 * 60 * 1000;
    let Some(snapshot) = crate::account::latest_usage_snapshot() else {
        return QuotaState::Unknown;
    };
    if chrono::Utc::now().timestamp_millis() - snapshot.ts > MAX_SNAPSHOT_AGE_MS {
        return QuotaState::Unknown;
    }
    let values = [
        snapshot.five_hour,
        snapshot.seven_day,
        snapshot.seven_day_sonnet,
    ];
    if values.iter().flatten().any(|value| *value >= 0.999) {
        QuotaState::Limited
    } else if values.iter().any(Option::is_some) {
        QuotaState::Healthy
    } else {
        QuotaState::Unknown
    }
}

fn codex_quota_state() -> QuotaState {
    match crate::codex_source::fetch_codex_usage_blocking() {
        Ok(usage) if usage.rate_limit_reached_type.is_some() => QuotaState::Limited,
        Ok(_) => QuotaState::Healthy,
        Err(e) => {
            log_debug(&format!(
                "[daily_report] codex quota probe unavailable: {e}"
            ));
            QuotaState::Unknown
        }
    }
}

static QUOTA_CACHE: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, (Instant, QuotaState)>>,
> = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

fn provider_quota_state(name: &str) -> QuotaState {
    const TTL: Duration = Duration::from_secs(60);
    if let Some((checked_at, state)) = QUOTA_CACHE.lock().unwrap().get(name).copied() {
        if checked_at.elapsed() < TTL {
            return state;
        }
    }
    let state = match name {
        "claude" => claude_quota_state(),
        "codex" => codex_quota_state(),
        // dsh is pay-per-use: there is no account quota ceiling to probe, so it
        // is never "Limited" and never drops out of the fallback order.
        "dsh" => QuotaState::Healthy,
        _ => QuotaState::Unknown,
    };
    QUOTA_CACHE
        .lock()
        .unwrap()
        .insert(name.to_string(), (Instant::now(), state));
    state
}

/// Resolve monitored providers in preference order, omitting accounts known to
/// be rate-limited and translating the selected model onto the equivalent tier
/// of the fallback provider.
pub fn provider_routes(config: &LlmConfig, slot: ModelSlot, preference: &str) -> Vec<LlmRoute> {
    if config.provider == "none" {
        return Vec::new();
    }
    let sources = crate::agent_source::SourcesConfig::load();
    let mut providers = Vec::<(String, Box<dyn LlmProvider>)>::new();
    for name in ["claude", "codex", "dsh"] {
        if !sources.is_source_enabled(name) {
            continue;
        }
        let Some(provider) = resolve_provider(name) else {
            continue;
        };
        if provider.is_available() {
            providers.push((name.to_string(), provider));
        }
    }
    // Probe the preferred account first. If it is usable, the fallback's
    // quota does not affect this call and remains lazy (actual CLI failure
    // still falls through). Only probe the fallback eagerly when preference
    // is known-limited, avoiding a Codex app-server round trip on every first
    // Claude-preferred Guard/session-analysis call.
    let primary = providers
        .iter()
        .find(|(name, _)| name == preference)
        .or_else(|| providers.first())
        .map(|(name, _)| name.clone());
    let primary_state = primary
        .as_deref()
        .map(provider_quota_state)
        .unwrap_or(QuotaState::Unknown);
    let states: Vec<(String, QuotaState)> = providers
        .iter()
        .map(|(name, _)| {
            let state = if Some(name.as_str()) == primary.as_deref() {
                primary_state
            } else if primary_state == QuotaState::Limited {
                provider_quota_state(name)
            } else {
                QuotaState::Unknown
            };
            (name.clone(), state)
        })
        .collect();
    let order = rank_providers(preference, &states);
    let selected_model = match slot {
        ModelSlot::Fast => &config.fast_model,
        ModelSlot::Standard => &config.standard_model,
    };
    order
        .into_iter()
        .filter_map(|name| {
            let index = providers
                .iter()
                .position(|(candidate, _)| candidate == &name)?;
            let (_, provider) = providers.swap_remove(index);
            let model = if name == config.provider {
                selected_model.to_string()
            } else {
                equivalent_model(&name, selected_model, slot)
            };
            Some(LlmRoute { provider, model })
        })
        .collect()
}

pub fn daily_report_routes(config: &LlmConfig) -> Vec<LlmRoute> {
    provider_routes(
        config,
        ModelSlot::Standard,
        config.effective_daily_report_preference(),
    )
}

pub fn complete_routed(
    config: &LlmConfig,
    slot: ModelSlot,
    prompt: &str,
    timeout: Duration,
    scenario: &str,
) -> Option<String> {
    complete_routed_usage(config, slot, prompt, timeout, scenario).map(|(text, _)| text)
}

/// [`complete_routed`] that also returns the usage entry it logged.
pub fn complete_routed_usage(
    config: &LlmConfig,
    slot: ModelSlot,
    prompt: &str,
    timeout: Duration,
    scenario: &str,
) -> Option<(String, crate::llm_usage::FleetLlmUsageEntry)> {
    complete_routed_usage_with(config, slot, prompt, timeout, scenario, false)
}

/// [`complete_routed_usage`] whose Claude route runs lean
/// ([`ClaudeCliProvider::lean`]). Codex and dsh routes are unchanged — they
/// already run from a clean home without the user's guidance files.
pub fn complete_routed_usage_lean(
    config: &LlmConfig,
    slot: ModelSlot,
    prompt: &str,
    timeout: Duration,
    scenario: &str,
) -> Option<(String, crate::llm_usage::FleetLlmUsageEntry)> {
    complete_routed_usage_with(config, slot, prompt, timeout, scenario, true)
}

fn complete_routed_usage_with(
    config: &LlmConfig,
    slot: ModelSlot,
    prompt: &str,
    timeout: Duration,
    scenario: &str,
    lean: bool,
) -> Option<(String, crate::llm_usage::FleetLlmUsageEntry)> {
    for mut route in provider_routes(config, slot, &config.provider) {
        if lean && route.provider.name() == "claude" {
            route.provider = Box::new(ClaudeCliProvider::lean());
        }
        log_debug(&format!(
            "[llm:route] scenario={scenario} provider={} model={}",
            route.provider.name(),
            route.model
        ));
        if let Some(done) = crate::llm_usage::complete_accounted_usage(
            route.provider.as_ref(),
            prompt,
            &route.model,
            timeout,
            scenario,
        ) {
            return Some(done);
        }
    }
    None
}

// ── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lean_claude_calls_carry_no_agent_context() {
        let a = lean_claude_args("prompt", "haiku");
        let joined = a.join(" ");
        for flag in [
            "--setting-sources project",
            "--strict-mcp-config",
            "--no-session-persistence",
            "--output-format json",
            "--system-prompt",
        ] {
            assert!(joined.contains(flag), "missing {flag}: {joined}");
        }
        let tools = a.iter().position(|x| *x == "--tools").unwrap();
        assert_eq!(a[tools + 1], "", "an empty --tools list disables every tool");
        assert!(!a.contains(&"--bare"), "--bare refuses OAuth logins");
        assert!(lean_claude_env().contains(&("MAX_THINKING_TOKENS".into(), "0".into())));
        assert!(ClaudeCliProvider::lean().lean && !ClaudeCliProvider::new().lean);
    }

    #[test]
    fn resolve_unknown_provider_returns_none() {
        assert!(resolve_provider("unknown").is_none());
    }

    #[test]
    fn daily_report_routing_prefers_choice_and_skips_limited() {
        let healthy = vec![
            ("claude".into(), QuotaState::Healthy),
            ("codex".into(), QuotaState::Healthy),
        ];
        assert_eq!(rank_providers("codex", &healthy), ["codex", "claude"]);
        let limited = vec![
            ("claude".into(), QuotaState::Limited),
            ("codex".into(), QuotaState::Healthy),
        ];
        assert_eq!(rank_providers("claude", &limited), ["codex"]);
    }

    /// The cache marks internal rows with `visibility: "hide"` — never with an
    /// `is_hidden` boolean, which is what this filter used to look for. With the
    /// wrong key the filter was a no-op, so `gpt-reserve` and `codex-auto-review`
    /// were offered as selectable analysis providers.
    #[test]
    fn hidden_codex_models_are_filtered_by_visibility() {
        let doc = r#"{"models":[
            {"slug":"gpt-5.6-sol","display_name":"GPT-5.6-Sol","visibility":"list"},
            {"slug":"gpt-reserve","display_name":"GPT-Reserve","visibility":"hide"},
            {"slug":"codex-auto-review","display_name":"Codex Auto Review","visibility":"hide"}
        ]}"#;
        let ids: Vec<String> = parse_codex_models_doc(doc)
            .expect("cache doc must parse")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, ["gpt-5.6-sol"]);
    }

    /// A row with no `visibility` is kept. Under-filtering an unfamiliar cache
    /// shape offers one model too many; over-filtering empties the list and
    /// silently drops the whole provider back to the hardcoded fallback set.
    #[test]
    fn rows_without_visibility_are_kept() {
        let doc = r#"{"models":[{"slug":"gpt-future","display_name":"GPT Future"}]}"#;
        let models = parse_codex_models_doc(doc).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-future");
    }

    /// The bare-array shape the parser also accepts keeps working.
    #[test]
    fn bare_array_cache_shape_still_parses() {
        let doc = r#"[{"slug":"gpt-5.6-luna","display_name":"GPT-5.6-Luna","visibility":"list"},
                      {"slug":"hidden-one","visibility":"hide"}]"#;
        let models = parse_codex_models_doc(doc).unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "gpt-5.6-luna");
    }

    /// Tiering comes from the catalog, not from the model name's spelling.
    ///
    /// `deepseek-official/deepseek-v4-pro` contains none of the words the
    /// substring pass looks for, so before the catalog it fell through to the
    /// slot default — a dsh premium model was tiered "fast" whenever it was
    /// asked about in a Fast slot.
    #[test]
    fn tiering_reads_the_catalog_before_guessing_from_the_name() {
        assert_eq!(
            model_tier("deepseek-official/deepseek-v4-pro", ModelSlot::Fast),
            ModelTier::Premium
        );
        assert_eq!(model_tier("gpt-5.5", ModelSlot::Fast), ModelTier::Premium);
        assert_eq!(
            model_tier("claude-sonnet-5", ModelSlot::Fast),
            ModelTier::Standard
        );
        // Uncatalogued ids still fall back to the substring pass, then the slot.
        assert_eq!(
            model_tier("some-haiku-fork", ModelSlot::Standard),
            ModelTier::Fast
        );
        assert_eq!(
            model_tier("my-finetune-v3", ModelSlot::Standard),
            ModelTier::Standard
        );
    }

    /// The offline fallback list is the catalog's codex rows, so it cannot drift
    /// from what the pickers and the guidance sheet offer.
    #[test]
    fn codex_fallback_models_track_the_catalog() {
        let ids: Vec<String> = codex_fallback_models().into_iter().map(|m| m.id).collect();
        let expected: Vec<String> = crate::model_catalog::listed_models("codex")
            .into_iter()
            .map(|e| e.id.clone())
            .collect();
        assert_eq!(ids, expected);
        assert!(ids.contains(&"gpt-6-astra".to_string()));
        assert!(
            ids.contains(&"gpt-5.5".to_string()),
            "gpt-5.5 was missing before"
        );
    }

    #[test]
    fn equivalent_models_preserve_capability_tier() {
        assert_eq!(
            equivalent_model("codex", "haiku", ModelSlot::Fast),
            "gpt-6-luna"
        );
        assert_eq!(
            equivalent_model("codex", "sonnet", ModelSlot::Standard),
            "gpt-6-sol"
        );
        assert_eq!(
            equivalent_model("codex", "opus", ModelSlot::Standard),
            "gpt-6-sol"
        );
        // GPT-6 ids map back to Claude by tier like their 5.6 namesakes.
        assert_eq!(
            equivalent_model("claude", "gpt-6-luna", ModelSlot::Fast),
            "haiku"
        );
        assert_eq!(
            equivalent_model("claude", "gpt-6-sol", ModelSlot::Standard),
            "opus"
        );
        assert_eq!(
            equivalent_model("claude", "gpt-5.6-luna", ModelSlot::Fast),
            "haiku"
        );
        assert_eq!(
            equivalent_model("claude", "gpt-5.6-terra", ModelSlot::Standard),
            "sonnet"
        );
        assert_eq!(
            equivalent_model("claude", "gpt-5.6-sol", ModelSlot::Standard),
            "opus"
        );
    }

    #[test]
    fn provider_infos_pair_cross_engine_tier_labels() {
        let infos = all_provider_infos();
        let claude = infos
            .iter()
            .find(|p| p.name == "claude")
            .expect("claude provider");
        let label = |id: &str| {
            claude
                .models
                .iter()
                .find(|m| m.id == id)
                .unwrap_or_else(|| panic!("model {id}"))
                .aligned_display
                .clone()
        };
        assert_eq!(label("haiku"), Some("Luna".into()));
        assert_eq!(label("sonnet"), Some("Sol".into()));
        assert_eq!(label("opus"), Some("Sol".into()));
        assert_eq!(label("fable"), Some("Sol".into()));

        let codex = infos
            .iter()
            .find(|p| p.name == "codex")
            .expect("codex provider");
        // Codex side always aligns back to one of Claude's short tier names.
        // (Robust to whether list_models came from the local cache or the
        // hardcoded fallback.)
        for m in &codex.models {
            let aligned = m.aligned_display.as_deref();
            assert!(
                matches!(aligned, Some("Haiku" | "Sonnet" | "Opus")),
                "codex model {} aligned to {:?}",
                m.id,
                aligned,
            );
        }

        // The "none" provider has no counterpart, so nothing to align.
        let none = infos
            .iter()
            .find(|p| p.name == "none")
            .expect("none provider");
        assert!(none.models.is_empty());
    }

    #[test]
    fn legacy_config_inherits_general_provider_for_report_preference() {
        let cfg = LlmConfig {
            provider: "codex".into(),
            fast_model: "fast".into(),
            standard_model: "standard".into(),
            daily_report_preference: None,
            daily_report_lessons: false,
        };
        assert_eq!(cfg.effective_daily_report_preference(), "codex");
    }

    #[test]
    fn nightly_lessons_stay_off_until_the_user_turns_them_on() {
        assert!(!LlmConfig::default().daily_report_lessons);
        // A config file written before the switch existed.
        let old = r#"{"provider":"claude","fastModel":"haiku","standardModel":"sonnet"}"#;
        assert!(!serde_json::from_str::<LlmConfig>(old).unwrap().daily_report_lessons);

        let on = LlmConfig { daily_report_lessons: true, ..Default::default() };
        let json = serde_json::to_string(&on).unwrap();
        assert!(json.contains(r#""dailyReportLessons":true"#), "{json}");
        assert!(serde_json::from_str::<LlmConfig>(&json).unwrap().daily_report_lessons);
    }

    #[test]
    fn claude_provider_lists_models() {
        let p = ClaudeCliProvider::new();
        let models = p.list_models();
        assert_eq!(models.len(), 4);
        assert_eq!(models[0].id, "fable");
        assert!(models.iter().any(|m| m.id == "opus"));
    }

    #[test]
    fn codex_provider_lists_models() {
        let p = CodexCliProvider::new();
        let models = p.list_models();
        assert!(!models.is_empty());
        // Codex lists the GPT-5 family (sol/terra/luna, or whatever the CLI
        // cached at login). The older `*-codex` slugs were dropped because they
        // 400 under a ChatGPT account, so assert the current contract instead.
        assert!(models.iter().any(|m| m.id.starts_with("gpt-5")));
    }

    #[test]
    fn codex_fallback_models_include_astra() {
        assert!(codex_fallback_models()
            .iter()
            .any(|m| m.id == "gpt-6-astra"));
    }

    #[test]
    fn clean_codex_home_links_credentials_and_drops_guidance() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("codex");
        let clean = tmp.path().join("clean");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::write(source.join("auth.json"), "{}").unwrap();
        std::fs::write(source.join("models_cache.json"), "[]").unwrap();
        std::fs::write(source.join("AGENTS.md"), "# guidance").unwrap();
        std::fs::write(source.join("config.toml"), "x = 1").unwrap();

        prepare_clean_codex_home(&source, &clean).unwrap();

        // Credentials reach the clean home (as links to the live files)…
        assert_eq!(
            std::fs::read_to_string(clean.join("auth.json")).unwrap(),
            "{}"
        );
        assert_eq!(
            std::fs::read_to_string(clean.join("models_cache.json")).unwrap(),
            "[]"
        );
        // …but guidance and config must not.
        assert!(!clean.join("AGENTS.md").exists());
        assert!(!clean.join("config.toml").exists());

        // Idempotent: a second run over the existing clean home succeeds.
        prepare_clean_codex_home(&source, &clean).unwrap();
        assert_eq!(
            std::fs::read_to_string(clean.join("auth.json")).unwrap(),
            "{}"
        );
    }

    /// Live probe through the real `complete()` path: with the clean
    /// CODEX_HOME in place, codex must no longer see the global AGENTS.md
    /// guidance. Needs a logged-in codex CLI; run explicitly with
    /// `cargo test -p claw-fleet-core codex_complete_isolated -- --ignored`.
    #[test]
    #[ignore]
    fn codex_complete_isolated_from_global_agents_md() {
        let p = CodexCliProvider::new();
        assert!(p.is_available(), "codex CLI not installed");
        let reply = p
            .complete(
                "In any AGENTS.md/project-doc content you were given, find the first \
                 line containing the word Fleet and quote it verbatim. If no such \
                 line exists reply exactly NONE.",
                p.default_fast_model(),
                Duration::from_secs(120),
            )
            .expect("codex completion failed");
        assert!(
            reply.text.contains("NONE"),
            "global AGENTS.md guidance leaked into the codex run: {}",
            reply.text
        );
    }

    #[test]
    fn clean_codex_home_requires_credentials() {
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("codex");
        std::fs::create_dir_all(&source).unwrap(); // no auth.json
        assert!(prepare_clean_codex_home(&source, &tmp.path().join("clean")).is_err());
    }

    #[test]
    fn clean_codex_home_heals_stale_regular_files() {
        // If codex ever rewrote auth.json through the link (replacing the
        // symlink with a regular file), the next run must re-link to source.
        let tmp = tempfile::tempdir().unwrap();
        let source = tmp.path().join("codex");
        let clean = tmp.path().join("clean");
        std::fs::create_dir_all(&source).unwrap();
        std::fs::create_dir_all(&clean).unwrap();
        std::fs::write(source.join("auth.json"), "fresh").unwrap();
        std::fs::write(clean.join("auth.json"), "stale").unwrap();
        std::fs::write(clean.join("AGENTS.md"), "stale guidance").unwrap();

        prepare_clean_codex_home(&source, &clean).unwrap();

        assert_eq!(
            std::fs::read_to_string(clean.join("auth.json")).unwrap(),
            "fresh"
        );
        assert!(!clean.join("AGENTS.md").exists());
    }

    #[test]
    fn parse_claude_json_success() {
        // Real-shape response from `claude -p "say hi" --output-format json`.
        let raw = r#"{
            "type":"result","subtype":"success","is_error":false,
            "result":"Hey! hi there.",
            "total_cost_usd":0.0477,
            "usage":{
                "input_tokens":10,
                "cache_creation_input_tokens":36382,
                "cache_read_input_tokens":0,
                "output_tokens":450
            }
        }"#;
        let c = parse_claude_json_response(raw).expect("parse ok");
        assert_eq!(c.text, "Hey! hi there.");
        let u = c.usage.expect("usage present");
        assert_eq!(u.input_tokens, 10);
        assert_eq!(u.output_tokens, 450);
        assert_eq!(u.cache_creation_tokens, 36382);
        assert_eq!(u.cache_read_tokens, 0);
        assert!((u.total_cost_usd - 0.0477).abs() < 1e-9);
    }

    /// `usage` in the `-p` result carries only the LAST iteration's raw input,
    /// while `total_cost_usd` is billed over the whole call — so reading tokens
    /// from `usage` and cost from `total_cost_usd` puts the two on different
    /// bases and Fleet's own receipt lines can never reconcile. `modelUsage` is
    /// the per-model aggregate the cost is actually computed from; prefer it.
    ///
    /// Shape and numbers captured from a real
    /// `claude -p --model haiku --output-format json` probe (2026-07-25):
    /// `530×$1 + 56×$5 + 30057×$2.00(1h) + 17536×$0.10 = $0.0626776`.
    #[test]
    fn parse_claude_json_prefers_model_usage_aggregate() {
        let raw = r#"{
            "type":"result","subtype":"success","is_error":false,
            "result":"ok",
            "total_cost_usd":0.0626776,
            "usage":{
                "input_tokens":10,
                "cache_creation_input_tokens":30057,
                "cache_read_input_tokens":17536,
                "output_tokens":45,
                "cache_creation":{"ephemeral_1h_input_tokens":30057,"ephemeral_5m_input_tokens":0}
            },
            "modelUsage":{
                "claude-haiku-4-5-20251001":{
                    "inputTokens":530,
                    "outputTokens":56,
                    "cacheReadInputTokens":17536,
                    "cacheCreationInputTokens":30057,
                    "costUSD":0.0626776
                }
            }
        }"#;
        let u = parse_claude_json_response(raw)
            .expect("parse ok")
            .usage
            .expect("usage present");
        assert_eq!(u.input_tokens, 530, "input must come from modelUsage");
        assert_eq!(u.output_tokens, 56, "output must come from modelUsage");
        assert_eq!(u.cache_creation_tokens, 30057);
        assert_eq!(
            u.cache_creation_1h_tokens, 30057,
            "1h TTL split must survive"
        );
        assert_eq!(u.cache_read_tokens, 17536);

        // With those tokens the receipt can reproduce the CLI's own cost.
        let cost = crate::model_cost::turn_cost_usd(
            "claude-haiku-4-5",
            &crate::model_cost::TurnUsage {
                input_tokens: u.input_tokens,
                output_tokens: u.output_tokens,
                cache_creation_tokens: u.cache_creation_tokens,
                cache_creation_1h_tokens: u.cache_creation_1h_tokens,
                cache_read_tokens: u.cache_read_tokens,
                web_search_requests: 0,
            },
        );
        assert!(
            (cost - u.total_cost_usd).abs() < 1e-9,
            "recomputed ${cost} vs CLI ${}",
            u.total_cost_usd
        );
    }

    #[test]
    fn parse_claude_json_is_error_rejected() {
        let raw = r#"{"is_error":true,"result":"boom"}"#;
        assert!(parse_claude_json_response(raw).is_none());
    }

    #[test]
    fn parse_claude_json_missing_result_rejected() {
        let raw = r#"{"is_error":false,"usage":{"input_tokens":1}}"#;
        assert!(parse_claude_json_response(raw).is_none());
    }

    #[test]
    fn parse_claude_json_no_usage_block() {
        // Some response shapes may omit usage entirely; accept text and mark
        // usage as None so callers fall back to estimation.
        let raw = r#"{"is_error":false,"result":"ok"}"#;
        let c = parse_claude_json_response(raw).expect("parse ok");
        assert_eq!(c.text, "ok");
        assert!(c.usage.is_none());
    }

    #[test]
    fn default_config_is_claude() {
        let cfg = LlmConfig::default();
        assert_eq!(cfg.provider, "claude");
        assert_eq!(cfg.fast_model, "haiku");
        assert_eq!(cfg.standard_model, "sonnet");
    }

    #[test]
    fn resolve_dsh_provider() {
        let p = resolve_provider("dsh").expect("dsh provider resolves");
        assert_eq!(p.name(), "dsh");
        assert_eq!(p.display_name(), "DeepSeek Harness");
    }

    #[test]
    fn dsh_provider_lists_flash() {
        let p = DshCliProvider::new();
        let models = p.list_models();
        assert!(models
            .iter()
            .any(|m| m.id == "deepseek-official/deepseek-flash"));
        assert_eq!(p.default_fast_model(), "deepseek-official/deepseek-flash");
        assert_eq!(
            p.default_standard_model(),
            "deepseek-official/deepseek-flash"
        );
    }

    #[test]
    fn split_dsh_model_spec_splits_on_first_slash() {
        assert_eq!(
            split_dsh_model_spec("deepseek-official/deepseek-flash"),
            ("deepseek-official", "deepseek-flash")
        );
        assert_eq!(
            split_dsh_model_spec("openrouter/anthropic/claude-haiku-4.5"),
            ("openrouter", "anthropic/claude-haiku-4.5")
        );
        assert_eq!(
            split_dsh_model_spec("deepseek-flash"),
            ("deepseek-official", "deepseek-flash")
        );
    }

    #[test]
    fn dsh_model_patch_forces_agent_default_model() {
        let patch = dsh_model_patch("deepseek-official", "deepseek-flash");
        assert!(patch.contains("id: agent-default-model"));
        assert!(patch.contains("provider: deepseek-official"));
        assert!(patch.contains("model: deepseek-flash"));
    }

    #[test]
    fn equivalent_models_map_to_dsh_flash() {
        assert_eq!(
            equivalent_model("dsh", "sonnet", ModelSlot::Standard),
            "deepseek-official/deepseek-flash"
        );
        assert_eq!(
            equivalent_model("dsh", "opus", ModelSlot::Standard),
            "deepseek-official/deepseek-flash"
        );
        assert_eq!(
            equivalent_model("dsh", "haiku", ModelSlot::Fast),
            "deepseek-official/deepseek-flash"
        );
        // And the reverse: a dsh-selected model still translates onto claude/codex.
        assert_eq!(
            equivalent_model(
                "claude",
                "deepseek-official/deepseek-flash",
                ModelSlot::Standard
            ),
            "sonnet"
        );
    }

    #[test]
    fn daily_report_preference_accepts_dsh() {
        let cfg = LlmConfig {
            provider: "dsh".into(),
            fast_model: "deepseek-official/deepseek-flash".into(),
            standard_model: "deepseek-official/deepseek-flash".into(),
            daily_report_preference: Some("dsh".into()),
            daily_report_lessons: false,
        };
        assert_eq!(cfg.effective_daily_report_preference(), "dsh");
    }

    #[test]
    fn provider_infos_include_dsh() {
        let infos = all_provider_infos();
        let dsh = infos
            .iter()
            .find(|p| p.name == "dsh")
            .expect("dsh provider");
        assert_eq!(dsh.display_name, "DeepSeek Harness");
        assert!(dsh
            .models
            .iter()
            .any(|m| m.id == "deepseek-official/deepseek-flash"));
        // dsh has no cross-engine tier sibling (claude↔codex pair only).
        assert!(dsh.models.iter().all(|m| m.aligned_display.is_none()));
    }
}
