//! Antigravity CLI (`agy`) quota, credits and signed-in account.
//!
//! agy answers two built-in slash commands in print mode without starting a
//! conversation or spending tokens (verified on agy 1.5.12):
//!
//! - `agy -p /usage --output-format json` → `command.data.groups[].buckets[]`,
//!   each bucket a quota window (`window`: `"5h"` / `"weekly"`) with
//!   `remaining_fraction` and `reset_time` (`1970-01-01T00:00:00Z` for a window
//!   that has not been touched yet).
//! - `agy -p /credits --output-format json` → `command.data.remaining_credits`.
//!
//! Each call takes ~5s (agy boots its whole server and signs in), so results
//! are cached and refreshed in the background once stale.
//!
//! agy has no command that names the account. Its own log does, on every boot
//! (`OAuth: authenticated successfully as <email>`), so each probe points
//! `--log-file` at a scratch file of Fleet's — which also keeps the probes out
//! of agy's `log/` directory — and reads the email from there.
//!
//! **Spend guard:** a slash command agy does not intercept is sent to the model
//! as an ordinary prompt (seen with `/stats`). A probe whose answer is not a
//! command result — no `command` object, or a conversation id / turn count —
//! disables further probing for the life of the process, so a future agy that
//! renames `/usage` cannot turn the usage page into a paid poll.

use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::ui_types::{SourceUsageSummary, UsageBalance, UsageBar};

/// How long a fetched answer is served before a background refresh.
const CACHE_TTL: Duration = Duration::from_secs(5 * 60);
/// Hard limit on one probe (normally ~5s).
const PROBE_TIMEOUT: Duration = Duration::from_secs(45);

/// Set once a probe's answer was not a command result (see the module docs).
static PROBING_DISABLED: AtomicBool = AtomicBool::new(false);
static REFRESHING: AtomicBool = AtomicBool::new(false);
static CACHE: Mutex<Option<(Instant, Result<SourceUsageSummary, String>)>> = Mutex::new(None);

// ── parsing ──────────────────────────────────────────────────────────────────

/// The `command.data` of a print-mode slash-command answer, or why the answer
/// is not one. `Err` carries `spent = true` when agy treated the command as a
/// prompt and ran the model.
fn command_data(stdout: &str, expected: &str) -> Result<Value, (String, bool)> {
    let line = stdout
        .lines()
        .rev()
        .find(|l| l.trim_start().starts_with('{'))
        .ok_or_else(|| ("agy printed no JSON".to_string(), false))?;
    let v: Value = serde_json::from_str(line.trim())
        .map_err(|e| (format!("agy printed unparseable JSON: {e}"), false))?;
    let conv = v.get("conversation_id").and_then(Value::as_str).unwrap_or("");
    let turns = v.get("num_turns").and_then(Value::as_u64).unwrap_or(0);
    let command = v.get("command");
    if command.is_none() || !conv.is_empty() || turns > 0 {
        let spent = !conv.is_empty() || turns > 0;
        let why = v
            .get("error")
            .and_then(Value::as_str)
            .filter(|e| !e.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("agy did not answer /{expected} as a built-in command"));
        return Err((why, spent));
    }
    if v.get("status").and_then(Value::as_str) == Some("ERROR") {
        let why = v.get("error").and_then(Value::as_str).unwrap_or("agy reported an error");
        return Err((why.to_string(), false));
    }
    Ok(command.and_then(|c| c.get("data")).cloned().unwrap_or(Value::Null))
}

/// `"Gemini Models"` → `"Gemini"`, `"Claude and GPT models"` → `"Claude/GPT"`.
fn group_label(name: &str) -> String {
    let trimmed = name
        .trim()
        .trim_end_matches(" Models")
        .trim_end_matches(" models")
        .trim();
    trimmed.replace(" and ", "/")
}

fn window_label(window: &str) -> String {
    match window {
        "weekly" => "7d".to_string(),
        other => other.to_string(),
    }
}

/// Quota windows of a `/usage` answer, one bar per bucket.
pub fn bars_from_usage(data: &Value) -> Vec<UsageBar> {
    let mut bars = Vec::new();
    for group in data.get("groups").and_then(Value::as_array).into_iter().flatten() {
        let gname = group_label(group.get("name").and_then(Value::as_str).unwrap_or("agy"));
        for b in group.get("buckets").and_then(Value::as_array).into_iter().flatten() {
            let Some(remaining) = b.get("remaining_fraction").and_then(Value::as_f64) else {
                continue;
            };
            let window = b.get("window").and_then(Value::as_str).unwrap_or("");
            let label = if window.is_empty() {
                format!("{gname} · {}", b.get("name").and_then(Value::as_str).unwrap_or(""))
            } else {
                format!("{gname} · {}", window_label(window))
            };
            // agy's zero time marks a window nothing has been charged to yet.
            let resets_at = b
                .get("reset_time")
                .and_then(Value::as_str)
                .filter(|t| chrono::DateTime::parse_from_rfc3339(t).is_ok_and(|d| d.timestamp() > 0))
                .map(str::to_string);
            bars.push(UsageBar {
                label,
                utilization: (1.0 - remaining).clamp(0.0, 1.0),
                resets_at,
            });
        }
    }
    bars
}

/// Remaining G1 credits of a `/credits` answer.
pub fn credits_from(data: &Value) -> Option<f64> {
    data.get("remaining_credits").and_then(Value::as_f64)
}

/// The signed-in account from agy's own boot log.
pub fn email_from_log(log: &str) -> Option<String> {
    const MARK: &str = "authenticated successfully as ";
    log.lines().rev().find_map(|l| {
        let rest = &l[l.find(MARK)? + MARK.len()..];
        let email = rest.split_whitespace().next()?.trim();
        email.contains('@').then(|| email.to_string())
    })
}

// ── probing ──────────────────────────────────────────────────────────────────

fn probe_dir() -> Option<PathBuf> {
    let dir = crate::session::get_fleet_dir()?.join("agy-probe");
    std::fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

/// Run `agy -p /<command> --output-format json`, returning its stdout and the
/// log it wrote.
fn run_probe(bin: &Path, dir: &Path, command: &str) -> Result<(String, String), String> {
    let log_path = dir.join(format!("{command}.log"));
    let _ = std::fs::remove_file(&log_path);
    let mut cmd = crate::process_util::command(bin);
    cmd.arg("-p")
        .arg(format!("/{command}"))
        .arg("--output-format")
        .arg("json")
        .arg("--log-file")
        .arg(&log_path)
        .current_dir(dir)
        .env("AGY_CLI_DISABLE_AUTO_UPDATE", "true")
        .env_remove("FLEET_SESSION_ID")
        .env_remove("CLAUDE_CODE_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().map_err(|e| format!("spawn agy: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("agy stdout unavailable")?;
    let reader = std::thread::spawn(move || {
        let mut s = String::new();
        let _ = stdout.read_to_string(&mut s);
        s
    });
    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() > PROBE_TIMEOUT => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!("agy /{command} timed out after {}s", PROBE_TIMEOUT.as_secs()));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(100)),
            Err(e) => return Err(format!("wait agy: {e}")),
        }
    }
    let out = reader.join().unwrap_or_default();
    let log = std::fs::read_to_string(&log_path).unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    Ok((out, log))
}

fn probe_command(bin: &Path, dir: &Path, command: &str) -> Result<(Value, String), String> {
    if PROBING_DISABLED.load(Ordering::Relaxed) {
        return Err("agy usage probing is disabled for this run: an earlier probe was answered by the model".into());
    }
    let (out, log) = run_probe(bin, dir, command)?;
    match command_data(&out, command) {
        Ok(data) => Ok((data, log)),
        Err((why, spent)) => {
            if spent {
                PROBING_DISABLED.store(true, Ordering::Relaxed);
                crate::log_debug(&format!("agy usage: /{command} reached the model; probing disabled"));
            }
            Err(why)
        }
    }
}

/// One fresh read of quota, credits and account. Blocks ~5–10s.
pub fn fetch_now() -> Result<SourceUsageSummary, String> {
    let bin = crate::agy_source::find_agy_binary().ok_or("agy is not installed")?;
    let dir = probe_dir().ok_or("no Fleet directory for the agy probe")?;
    let (usage, log) = probe_command(&bin, &dir, "usage")?;
    let mut email = email_from_log(&log);
    let mut balances = Vec::new();
    match probe_command(&bin, &dir, "credits") {
        Ok((data, log)) => {
            if let Some(amount) = credits_from(&data) {
                balances.push(UsageBalance { label: "G1 credits".into(), amount, currency: None });
            }
            email = email.or_else(|| email_from_log(&log));
        }
        Err(e) => crate::log_debug(&format!("agy usage: /credits: {e}")),
    }
    Ok(SourceUsageSummary {
        source: crate::agy_source::SOURCE_NAME.to_string(),
        plan: None,
        bars: bars_from_usage(&usage),
        balances,
        usage_source: None,
        email,
    })
}

fn spawn_refresh() {
    if REFRESHING.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::spawn(|| {
        let fresh = fetch_now();
        if let Ok(mut guard) = CACHE.lock() {
            *guard = Some((Instant::now(), fresh));
        }
        REFRESHING.store(false, Ordering::Release);
    });
}

/// Cached quota summary. A stale answer is served while a background refresh
/// runs; only the very first call (nothing cached yet) waits for agy.
pub fn summary() -> Result<SourceUsageSummary, String> {
    let cached = CACHE.lock().ok().and_then(|g| g.clone());
    match cached {
        Some((at, value)) => {
            if at.elapsed() >= CACHE_TTL {
                spawn_refresh();
            }
            value
        }
        None => {
            let fresh = fetch_now();
            if let Ok(mut guard) = CACHE.lock() {
                *guard = Some((Instant::now(), fresh.clone()));
            }
            fresh
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Captured from agy 1.5.12 (`agy -p /usage --output-format json`).
    const USAGE: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"…","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"command":{"name":"usage","data":{"description":"…","groups":[{"name":"Gemini Models","description":"…","buckets":[{"id":"gemini-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":0.9927679896354675,"reset_time":"2026-12-08T05:19:13Z"},{"id":"gemini-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":0.9710718393325806,"reset_time":"2026-12-01T10:19:13Z"}]},{"name":"Claude and GPT models","description":"…","buckets":[{"id":"3p-weekly","name":"Weekly Limit Remaining","window":"weekly","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"},{"id":"3p-5h","name":"Five Hour Limit Remaining","window":"5h","remaining_fraction":1,"reset_time":"1970-01-01T00:00:00Z"}]}]}}}"#;
    const CREDITS: &str = r#"{"conversation_id":"","status":"SUCCESS","response":"Remaining credits\t0\n","duration_seconds":0,"num_turns":0,"usage":{"input_tokens":0,"output_tokens":0,"thinking_tokens":0,"cache_read_tokens":0,"total_tokens":0},"command":{"name":"credits","data":{"remaining_credits":0,"upgrade_uri":"https://antigravity.google/g1-upgrade"}}}"#;
    /// What `/stats` (not a built-in) produced: a real model turn.
    const PROMPTED: &str = r#"{"conversation_id":"b5c8c69e-f84a-4a1b-9920-bae71af19484","status":"SUCCESS","response":"`/stats` wasn't intercepted","duration_seconds":16.9,"num_turns":1,"usage":{"input_tokens":17193,"output_tokens":893,"thinking_tokens":638,"cache_read_tokens":18910,"total_tokens":18086}}"#;

    #[test]
    fn usage_buckets_become_bars() {
        let data = command_data(USAGE, "usage").unwrap();
        let bars = bars_from_usage(&data);
        let labels: Vec<&str> = bars.iter().map(|b| b.label.as_str()).collect();
        assert_eq!(labels, ["Gemini · 7d", "Gemini · 5h", "Claude/GPT · 7d", "Claude/GPT · 5h"]);
        assert!((bars[1].utilization - 0.0289).abs() < 1e-3);
        assert_eq!(bars[0].resets_at.as_deref(), Some("2026-12-08T05:19:13Z"));
        // Untouched window: agy's zero time is no reset time.
        assert_eq!(bars[2].utilization, 0.0);
        assert_eq!(bars[2].resets_at, None);
    }

    #[test]
    fn credits_are_read() {
        let data = command_data(CREDITS, "credits").unwrap();
        assert_eq!(credits_from(&data), Some(0.0));
    }

    #[test]
    fn an_answer_from_the_model_is_flagged_as_spent() {
        let (why, spent) = command_data(PROMPTED, "stats").unwrap_err();
        assert!(spent, "{why}");
        let (_, spent) = command_data("no json here", "usage").unwrap_err();
        assert!(!spent);
    }

    #[test]
    fn email_comes_from_the_boot_log() {
        let log = "I1201 13:22:39.363722 1 server_oauth.go:221] applyAuthResult: email=a@b.c, authMethod=consumer\n\
                   I1201 13:22:39.363745 1 server_oauth.go:226] OAuth: authenticated successfully as a@b.c\n";
        assert_eq!(email_from_log(log).as_deref(), Some("a@b.c"));
        assert_eq!(email_from_log("W… You are not logged into Antigravity."), None);
    }
}
