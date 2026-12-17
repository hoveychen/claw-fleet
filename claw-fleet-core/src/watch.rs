//! Watch — a one-shot condition wait that survives the turn boundary.
//!
//! `Monitor`, background `Bash`, and `ScheduleWakeup` all promise "tell me when
//! X happens" — and in a Fleet session all three are dead ends. Every Fleet
//! session is a headless `claude -p` run that exits the instant its turn ends;
//! any background task spawned inside it is torn down with the process, and
//! nothing is left alive to deliver the event. The tool reports the watch as
//! armed; the notification never arrives. See [`crate::bg_guard`].
//!
//! This module is the mechanism that does work. A watch is a *conditional handoff
//! to yourself*: the condition and the target session live on disk, and when the
//! condition fires Fleet **resumes the original (now-dead) session** via
//! `claude --resume <id> -p <event-text>` — so the agent's next turn sees the
//! event and can report it. Nothing depends on the registering session's process
//! still being alive.
//!
//! It follows [`crate::agent_loop`]'s design almost exactly, with two deltas:
//!   1. the detached timer polls a **shell condition** (`until_cmd` exits 0)
//!      instead of sleeping to a fixed time, and
//!   2. firing **resumes a specific existing session** (like [`crate::handoff`])
//!      instead of spawning a fresh one (like a loop iteration).
//!
//! A watch fires **once** and then retires — it is a wait, not a schedule.
//!
//! File layout: `~/.fleet/watches/<watch_id>.json`, one record per watch.
//!
//! ## Why `generation`
//!
//! A timer process naps between polls. In that window the watch may be stopped or
//! re-armed by the reconcile sweep, leaving two timers racing for the same fire.
//! Every record carries a `generation`; the reconcile re-arm bumps it, so a timer
//! that wakes holding a stale generation — or finds the record gone — exits
//! without resuming. On top of that, [`claim_fire`] *removes* the record as it
//! grants the fire, so even two timers at the same generation resolve to exactly
//! one resume: whoever unlinks the file first wins, the other sees `Gone`.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Shortest poll interval we accept. A poll just runs a shell command (cheap,
/// unlike a loop iteration that spawns a whole agent), so the floor is low — but
/// a sub-second poll is a busy-loop, not a watch.
pub const MIN_POLL_SECS: u64 = 5;

/// Default poll interval when the caller doesn't specify one. Matches [`POLL_CAP`]
/// so a healthy timer wakes about twice a minute.
pub const DEFAULT_POLL_SECS: u64 = 30;

/// Default deadline when the caller doesn't specify a timeout: two hours covers a
/// long CI run or build without waiting forever on a condition that never fires.
pub const DEFAULT_TIMEOUT_SECS: u64 = 2 * 60 * 60;

/// Hard ceiling on how long a watch may wait, whatever the caller asked for. A
/// watch that never fires still costs a resumed session on timeout; a floor under
/// the wait keeps a typo from parking one for a month. Mirrors Claude Code's own
/// 7-day cron expiry.
pub const MAX_TIMEOUT_SECS: u64 = 7 * 24 * 60 * 60;

/// One registered watch.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct WatchRecord {
    pub id: String,
    /// The session to resume when the condition fires — the dead headless `-p`
    /// session that registered this watch. Unlike a loop (which spawns a fresh
    /// session each iteration), a watch reanimates *this specific* session so the
    /// event lands in the same conversation that asked to wait.
    pub session_id: String,
    /// Workspace the session lives in, passed through to the resume.
    pub workspace_path: String,
    /// Shell command polled each interval; exit status 0 ⇒ the condition is met
    /// (the thing being waited for is done) and the watch fires.
    pub until_cmd: String,
    /// Shell command whose stdout becomes the event text handed to the resumed
    /// session. `None` ⇒ a generic "your watch fired" line is used instead.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub capture_cmd: Option<String>,
    /// Human note describing what is being waited for, prepended to the resume
    /// prompt so the woken agent knows why it came back.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub note: Option<String>,
    /// Seconds between condition polls.
    pub poll_secs: u64,
    /// Epoch ms after which the watch gives up and fires a timeout resume.
    pub deadline_at: u64,
    /// Model the resumed session runs on — inherited from the registering session
    /// so a fable-5 session doesn't wake up as opus.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub effort: Option<String>,
    /// Agent source to resume on (`"claude"` / `"codex"`), inherited from the
    /// registering session so a codex session resumes as codex. `None` = the
    /// historical default (claude).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub agent_source: Option<String>,
    /// Bumped by the reconcile re-arm; stale timers exit without firing. See module docs.
    pub generation: u64,
    pub created: u64,
    /// Epoch ms of the timer's most recent poll — a heartbeat. A watch has no
    /// "due time" to be overdue against (its timer polls continuously), so this
    /// is the liveness signal reconcile uses: a `last_poll_at` older than the
    /// grace window means the detached timer died and nothing is watching.
    /// Defaults to `created` (a just-created watch is "freshly polled" so it isn't
    /// re-armed before its first arm even lands).
    #[serde(default)]
    pub last_poll_at: u64,
    /// Number of condition polls this watch has run — bumped once per `touch_in`
    /// heartbeat (i.e. once per `until` probe that didn't fire). The single firing
    /// poll isn't counted because the record is unlinked as it fires, but only
    /// still-active watches are ever displayed, so that's immaterial. Surfaced on
    /// the session card so a waiting session shows "checked N times".
    #[serde(default)]
    pub poll_count: u64,
    /// Exit code of the most recent `until` evaluation (the registration
    /// preflight, then every poll). `None` = killed by a signal or the shell
    /// could not be spawned.
    ///
    /// This and the two fields below exist so a watch that never fires can be
    /// *diagnosed* while it waits. Before them the only record of 1679 polls
    /// was the count itself: "still exit 1, not yet" and "still exit 127, the
    /// binary does not exist" looked identical, and the difference only
    /// surfaced hours later as a bare timeout.
    #[serde(default)]
    pub last_exit: Option<i32>,
    /// Trimmed stderr of the most recent `until` evaluation, capped at
    /// [`crate::process_util::GATE_STDERR_CAP`]. Empty in the normal "not yet"
    /// case — a gate that is merely unmet usually says nothing.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_stderr: String,
    /// Consecutive non-firing evaluations that were *structurally* broken
    /// (see [`crate::process_util::GateOutcome::is_structural_failure`]).
    /// Reset by any evaluation that fails normally.
    #[serde(default)]
    pub structural_fail_streak: u64,
    /// Epoch ms by which the agent expected the condition to hold. Past it, a
    /// still-unmet watch wakes the session **once** to self-check, without
    /// retiring the watch. `None` = no check-in.
    ///
    /// Why: the registration preflight cannot catch an `until` that will never
    /// become true — every poll of it looks exactly like "not yet". In
    /// prediction-market session 38656240 (2026-09-23) such a watch polled
    /// 1881 times across all eight matches it existed to catch, and only the
    /// boss asking "shouldn't it be done by now?" surfaced it, nine hours
    /// late. The agent knew when the first match started; this turns that
    /// knowledge into a wake-up at the moment the silence becomes suspicious.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_by: Option<u64>,
    /// Set once the expect-by check-in has been delivered, so it fires at most
    /// once per watch.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub checked_in: bool,
    /// Shell command sampled on every poll whose first stdout line is the
    /// watch's current progress (`3/8`, `42%`, or free text). Display only —
    /// it never fires or wakes anything.
    ///
    /// Why: `until` is a 0/1 gate, so a half-hour wait on "all eight steps
    /// done" showed nothing but a climbing poll count, and the boss had to ask
    /// the agent "how far along is it?" to learn anything.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_cmd: Option<String>,
    /// Latest progress line (see [`Self::progress_cmd`]), capped at
    /// [`PROGRESS_TEXT_CAP`]. `None` until the first sample that printed one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// Epoch ms the progress line last *changed*. A progress that stopped
    /// moving is the real answer to "is it stuck?", more than the value itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_changed_at: Option<u64>,
    /// Sessions this watch waits on, in place of `until_cmd` (which is empty
    /// for such a watch). The timer probes each one natively
    /// ([`crate::session_probe`]) instead of running a shell command, so a
    /// session waiting on other sessions needs no hand-written transcript
    /// scraper — and no foreground script the user's follow-ups cannot reach.
    /// Editable while the watch waits ([`add_targets`] / [`remove_targets`]).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<WatchTarget>,
    /// When a target watch fires: every target done, or the first one. A
    /// failed target fires it either way.
    #[serde(default)]
    pub wait_mode: WaitMode,
}

/// See [`WatchRecord::wait_mode`].
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum WaitMode {
    #[default]
    All,
    Any,
}

impl WaitMode {
    pub fn parse(s: &str) -> Result<Self, String> {
        match s.trim().to_ascii_lowercase().as_str() {
            "" | "all" => Ok(Self::All),
            "any" => Ok(Self::Any),
            other => Err(format!("unknown wait mode '{other}' (use all or any)")),
        }
    }
}

/// One session a watch waits on, with what the last probe saw.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct WatchTarget {
    /// Full session id, as registered.
    pub id: String,
    /// The live end of the target's handoff chain, when it is not the target
    /// itself — the session the verdict is actually about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effective_id: Option<String>,
    /// Engine of the effective session (`claude` / `codex` / `dsh`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Last probed phase; `None` until the first probe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase: Option<crate::session_probe::Phase>,
    /// Why, for a human (product text).
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
    /// Epoch ms `phase` last changed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub phase_since: Option<u64>,
    /// Epoch ms the target was added to the watch.
    pub added_at: u64,
}

impl WatchTarget {
    pub fn new(id: &str, now: u64) -> Self {
        Self {
            id: id.to_string(),
            effective_id: None,
            source: None,
            phase: None,
            detail: String::new(),
            phase_since: None,
            added_at: now,
        }
    }

    /// Fold one probe in, stamping `phase_since` only on a change.
    pub fn apply(&mut self, p: &crate::session_probe::Probe, now: u64) {
        if self.phase != Some(p.phase) {
            self.phase = Some(p.phase);
            self.phase_since = Some(now);
        }
        self.detail = p.detail.clone();
        self.effective_id = (p.effective_id != self.id).then(|| p.effective_id.clone());
        if p.source.is_some() {
            self.source = p.source.clone();
        }
    }
}

/// Where a target watch stands after a round of probes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetsOutcome {
    Waiting,
    /// Every target is done (all mode).
    AllDone,
    /// At least one target is done (any mode).
    AnyDone,
    /// A target failed — fires in either mode, so the waiter learns now
    /// rather than at the timeout.
    Failed,
}

pub fn targets_outcome(targets: &[WatchTarget], mode: WaitMode) -> TargetsOutcome {
    use crate::session_probe::Phase;
    if targets.is_empty() {
        return TargetsOutcome::Waiting;
    }
    if targets.iter().any(|t| t.phase == Some(Phase::Failed)) {
        return TargetsOutcome::Failed;
    }
    let done = |t: &WatchTarget| t.phase == Some(Phase::Done);
    match mode {
        WaitMode::All if targets.iter().all(done) => TargetsOutcome::AllDone,
        WaitMode::Any if targets.iter().any(done) => TargetsOutcome::AnyDone,
        _ => TargetsOutcome::Waiting,
    }
}

impl WatchRecord {
    /// Waits on sessions rather than a shell condition.
    pub fn is_target_watch(&self) -> bool {
        !self.targets.is_empty()
    }

    /// The watch hasn't passed its deadline yet.
    pub fn is_live(&self, now: u64) -> bool {
        now < self.deadline_at
    }

    /// Past the deadline: the condition never came true in time.
    pub fn is_expired(&self, now: u64) -> bool {
        now >= self.deadline_at
    }

    /// Past `expect_by` with the check-in not yet delivered.
    pub fn check_in_due(&self, now: u64) -> bool {
        !self.checked_in && self.expect_by.is_some_and(|t| now >= t)
    }
}

/// Parse an `--expect-by` value into epoch ms: a duration from now (`8h`,
/// `90m`, same grammar as `--timeout`) or an absolute local time (same grammar
/// as `fleet schedule --at`: `2026-09-23 14:30`, or a bare `14:30`).
pub fn parse_expect_by(spec: &str, now: u64) -> Result<u64, String> {
    let s = spec.trim();
    if s.is_empty() {
        return Err("expect-by is empty (e.g. 8h, or \"2026-09-23 14:30\")".to_string());
    }
    if let Ok(secs) = parse_duration_secs(s) {
        if secs == 0 {
            return Err("expect-by must be in the future".to_string());
        }
        return Ok(now + secs * 1000);
    }
    let at = crate::schedule::parse_at(s, now).map_err(|_| {
        format!("cannot parse expect-by '{s}' (use a duration like 8h, or a local time like \"2026-09-23 14:30\")")
    })?;
    if at <= now {
        return Err(format!("expect-by '{s}' is already in the past"));
    }
    Ok(at)
}

/// `5m`, `90s`, `2h`, `1d` → seconds. Bare digits are read as seconds. Shared by
/// the `--poll` and `--timeout` parsers, which apply their own floors/ceilings on
/// top. Deliberately not [`crate::agent_loop::parse_interval`]: that one bakes in
/// a 60s floor meant for loops that spawn a whole agent each tick, which is wrong
/// for a cheap shell poll.
pub fn parse_duration_secs(s: &str) -> Result<u64, String> {
    let s = s.trim();
    if s.is_empty() {
        return Err("duration is required (e.g. 30s, 5m, 2h)".to_string());
    }
    let (digits, unit) = match s.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        Some((i, _)) => (&s[..i], &s[i..]),
        None => (s, ""),
    };
    let n: u64 = digits
        .parse()
        .map_err(|_| format!("cannot parse duration '{s}' (expected e.g. 30s, 5m, 2h)"))?;
    let secs = match unit.to_ascii_lowercase().as_str() {
        "" | "s" | "sec" | "secs" => n,
        "m" | "min" | "mins" => n * 60,
        "h" | "hr" | "hrs" => n * 3600,
        "d" | "day" | "days" => n * 86400,
        other => return Err(format!("unknown duration unit '{other}' (use s/m/h/d)")),
    };
    Ok(secs)
}

/// Parse a `--poll` value, clamping to the [`MIN_POLL_SECS`] floor.
pub fn parse_poll(s: &str) -> Result<u64, String> {
    Ok(parse_duration_secs(s)?.max(MIN_POLL_SECS))
}

/// Parse a `--timeout` value, clamping to the [`MAX_TIMEOUT_SECS`] ceiling. A
/// zero (or sub-poll) timeout would fire immediately, which is never intended.
pub fn parse_timeout(s: &str) -> Result<u64, String> {
    let secs = parse_duration_secs(s)?;
    if secs == 0 {
        return Err("timeout must be greater than zero".to_string());
    }
    Ok(secs.min(MAX_TIMEOUT_SECS))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// `~/.fleet/watches`.
pub fn watches_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("watches"))
}

fn record_path(dir: &Path, id: &str) -> PathBuf {
    dir.join(format!("{id}.json"))
}

fn write_record(dir: &Path, rec: &WatchRecord) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create watches dir: {e}"))?;
    let json = serde_json::to_string_pretty(rec).map_err(|e| format!("serialize watch: {e}"))?;
    // Atomic: the timer, the scanner and an agent's add/remove all read these
    // files while others write them, and a half-written record parses as
    // "gone" — which makes a timer exit for good.
    crate::atomic_json::write_atomic(&record_path(dir, &rec.id), json.as_bytes())
        .map_err(|e| format!("write watch: {e}"))
}

/// Serialize a read-modify-write (or a claim / stop) on any record in `dir`.
/// One lock for the whole store, as in `session_driver`: every critical
/// section is tiny, and a lock file per watch would pile up forever.
fn with_store_lock<R>(dir: &Path, f: impl FnOnce() -> R) -> R {
    crate::atomic_json::with_file_lock(&dir.join("store"), f)
}

// ── create / read / stop ──────────────────────────────────────────────────────

/// How long the registration preflight waits for the `until` command before
/// giving up on pre-judging it. Long enough for a `git`/`curl`/`ssh` one-liner,
/// short enough that the agent's tool call doesn't visibly stall.
pub const PREFLIGHT_LIMIT_SECS: u64 = 5;

/// The advisory line a successful registration carries back about its preflight.
/// Empty when the first run was an ordinary "not yet" — the expected case, which
/// deserves no words at all.
pub fn preflight_note(probe: &crate::process_util::GateOutcome) -> String {
    if probe.met {
        // Legal but nearly always a condition written backwards: the agent
        // meant "wake me when the build finishes" and wrote something already
        // true, so the watch fires on its first poll and the wait never happens.
        return "⚠️ until 首跑已经退 0 —— 条件**现在就成立**，这个 watch 会在第一次轮询就立刻触发。\
                如果你本意是等某件还没发生的事，说明条件写反了（常见：断言了「现象」而非「事实」），\
                请 stop 掉重写。"
            .to_string();
    }
    if probe.timed_out {
        return format!(
            "（注：until 首跑 {PREFLIGHT_LIMIT_SECS}s 未返回，已放行但未能预校验；\
             若它本身就是个慢命令，注意 poll 间隔要大于它的耗时。）"
        );
    }
    String::new()
}

/// The line a successful registration adds about its expect-by check-in.
/// Empty without one.
pub fn expect_by_note(rec: &WatchRecord) -> String {
    match rec.expect_by {
        Some(t) => format!(
            "预期 {} 前成立；过点仍未成立会唤醒本会话自查一次，watch 继续跑。",
            fmt_local(t)
        ),
        None => String::new(),
    }
}

/// The line a registration adds about its progress command: what the first
/// sample read, or a warning that it printed nothing (so the card would stay
/// empty). Empty without a progress command.
pub fn progress_note(rec: &WatchRecord) -> String {
    match (&rec.progress_cmd, &rec.progress) {
        (Some(_), Some(p)) => format!("进度首跑：{p}。"),
        (Some(_), None) => "⚠️ progress 命令首跑没有输出（或退了非 0），老板看到的进度会一直是空的；\
                            先在 Bash 里手跑确认它打印一行 `N/M`、`N%` 或状态文字。"
            .to_string(),
        _ => String::new(),
    }
}

/// Run the `until` command **once, at registration**, and rule on it.
///
/// Why this exists: `create` used to accept any string and arm a timer, so a
/// typo'd quote, a binary that isn't on this process's PATH, or a condition
/// written backwards all looked exactly like "the thing I'm waiting for hasn't
/// happened yet" — and the agent only learned otherwise when the deadline
/// expired hours later. One run at registration collapses that feedback loop to
/// the same tool call.
///
/// Returns `Err` only for a *structural* failure (cannot run / 126 / 127): a
/// command in that state never becomes true by waiting, so registering it is
/// always a mistake. Everything else is allowed through — including "already
/// true", which is legal but almost always means the condition was written
/// backwards, so the outcome is handed back for the caller to warn about.
pub fn preflight(until_cmd: &str) -> Result<crate::process_util::GateOutcome, String> {
    let out = crate::process_util::gate_probe_bounded(
        until_cmd,
        std::time::Duration::from_secs(PREFLIGHT_LIMIT_SECS),
    );
    if out.is_structural_failure() {
        return Err(format!(
            "until 命令首跑就跑不起来（{}），这个条件不会因为等待而变成真，拒绝注册。\n\
             命令：{until_cmd}\n\
             常见原因：命令不在本进程 PATH 上、引号/变量没展开、写了相对路径（watch 的轮询不保证 cwd）。\
             先在 Bash 里手跑一遍这条命令，确认它在未满足时退 1、满足时退 0，再重新注册。",
            out.summary()
        ));
    }
    Ok(out)
}

/// Register a watch. Fields describe both the condition (`until_cmd`, `poll_secs`,
/// `timeout_secs`) and how to reanimate the session when it fires (`session_id`,
/// `workspace_path`, `model`, `effort`, `agent_source`).
///
/// Runs [`preflight`] first: a structurally broken `until` is rejected here
/// rather than armed, and the first evaluation's outcome is returned alongside
/// the record (and seeded into its diagnostic fields) so the caller can warn
/// when the condition is *already* true.
#[allow(clippy::too_many_arguments)]
pub fn create(
    session_id: &str,
    workspace_path: &str,
    until_cmd: &str,
    capture_cmd: Option<&str>,
    note: Option<&str>,
    poll_secs: u64,
    timeout_secs: u64,
    model: Option<&str>,
    effort: Option<&str>,
    agent_source: Option<&str>,
    expect_by: Option<u64>,
    progress_cmd: Option<&str>,
) -> Result<(WatchRecord, crate::process_util::GateOutcome), String> {
    let dir = watches_dir().ok_or("cannot determine home dir")?;
    let now = now_ms();
    check_expect_by(expect_by, now, timeout_secs)?;
    // Preflight before anything is written: a rejected watch must leave no
    // record and no timer behind.
    let probe = preflight(until_cmd.trim())?;
    let rec = create_in(
        &dir,
        session_id,
        workspace_path,
        until_cmd,
        capture_cmd,
        note,
        poll_secs,
        timeout_secs,
        model,
        effort,
        agent_source,
        &uuid::Uuid::new_v4().to_string()[..8],
        now,
    )?;
    // Seed the diagnostic fields from the preflight, so a watch shows what its
    // very first evaluation said even before the timer's first poll lands.
    let mut rec = rec;
    rec.last_exit = probe.exit_code;
    rec.last_stderr = probe.stderr.clone();
    rec.expect_by = expect_by;
    rec.progress_cmd = progress_cmd
        .map(str::trim)
        .filter(|c| !c.is_empty())
        .map(str::to_string);
    // Seed the progress too, so the card has something to show before the
    // first poll lands (up to a poll interval later).
    if let Some(cmd) = rec.progress_cmd.clone() {
        record_progress(&mut rec, sample_progress(&cmd), now);
    }
    write_record(&dir, &rec)?;
    Ok((rec, probe))
}

/// An `expect_by` at or past the deadline could never fire before the timeout
/// resume does, so it is a mistake worth saying out loud rather than a no-op.
fn check_expect_by(expect_by: Option<u64>, now: u64, timeout_secs: u64) -> Result<(), String> {
    let Some(t) = expect_by else { return Ok(()) };
    if t <= now {
        return Err("expect-by is already in the past".to_string());
    }
    let deadline = now + timeout_secs.min(MAX_TIMEOUT_SECS) * 1000;
    if t >= deadline {
        return Err(
            "expect-by is at or after the watch's timeout, so the check-in could never fire; \
             pick an earlier expect-by or a longer timeout"
                .to_string(),
        );
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn create_in(
    dir: &Path,
    session_id: &str,
    workspace_path: &str,
    until_cmd: &str,
    capture_cmd: Option<&str>,
    note: Option<&str>,
    poll_secs: u64,
    timeout_secs: u64,
    model: Option<&str>,
    effort: Option<&str>,
    agent_source: Option<&str>,
    id: &str,
    now: u64,
) -> Result<WatchRecord, String> {
    if until_cmd.trim().is_empty() {
        return Err("watch --until command is required".to_string());
    }
    insert_in(
        dir,
        session_id,
        workspace_path,
        until_cmd,
        Vec::new(),
        WaitMode::All,
        capture_cmd,
        note,
        poll_secs,
        timeout_secs,
        model,
        effort,
        agent_source,
        id,
        now,
    )
}

/// Validate and write a new record — shell-condition or target watch. The
/// caller has already checked that exactly one of `until_cmd` / `targets`
/// carries the condition.
#[allow(clippy::too_many_arguments)]
fn insert_in(
    dir: &Path,
    session_id: &str,
    workspace_path: &str,
    until_cmd: &str,
    targets: Vec<WatchTarget>,
    wait_mode: WaitMode,
    capture_cmd: Option<&str>,
    note: Option<&str>,
    poll_secs: u64,
    timeout_secs: u64,
    model: Option<&str>,
    effort: Option<&str>,
    agent_source: Option<&str>,
    id: &str,
    now: u64,
) -> Result<WatchRecord, String> {
    let session_id = session_id.trim();
    if session_id.is_empty() {
        return Err("watch session id is required".to_string());
    }
    let until_cmd = until_cmd.trim();
    if timeout_secs == 0 {
        return Err("watch timeout must be greater than zero".to_string());
    }
    let poll_secs = poll_secs.max(MIN_POLL_SECS);
    let timeout_secs = timeout_secs.min(MAX_TIMEOUT_SECS);
    let blank = |s: &str| s.trim().is_empty();
    let rec = WatchRecord {
        id: id.to_string(),
        session_id: session_id.to_string(),
        workspace_path: workspace_path.to_string(),
        until_cmd: until_cmd.to_string(),
        capture_cmd: capture_cmd.filter(|c| !blank(c)).map(str::to_string),
        note: note.filter(|n| !blank(n)).map(str::to_string),
        poll_secs,
        deadline_at: now + timeout_secs * 1000,
        model: model.filter(|m| !blank(m)).map(str::to_string),
        effort: effort.filter(|e| !blank(e)).map(str::to_string),
        agent_source: agent_source.filter(|s| !blank(s)).map(str::to_string),
        generation: 0,
        created: now,
        last_poll_at: now,
        poll_count: 0,
        last_exit: None,
        last_stderr: String::new(),
        structural_fail_streak: 0,
        expect_by: None,
        checked_in: false,
        progress_cmd: None,
        progress: None,
        progress_changed_at: None,
        targets,
        wait_mode,
    };
    write_record(dir, &rec)?;
    Ok(rec)
}

// ── session targets ───────────────────────────────────────────────────────────

/// Register a watch that waits on other sessions. `targets` may be full ids or
/// unambiguous prefixes ([`crate::session_probe::resolve_id`]); each is probed
/// once here so the card shows real states from the start, and the returned
/// note warns when the watch would fire on its first poll.
#[allow(clippy::too_many_arguments)]
pub fn create_for_sessions(
    session_id: &str,
    workspace_path: &str,
    targets: &[String],
    wait_mode: WaitMode,
    capture_cmd: Option<&str>,
    note: Option<&str>,
    poll_secs: u64,
    timeout_secs: u64,
    model: Option<&str>,
    effort: Option<&str>,
    agent_source: Option<&str>,
    expect_by: Option<u64>,
) -> Result<(WatchRecord, String), String> {
    let dir = watches_dir().ok_or("cannot determine home dir")?;
    let now = now_ms();
    check_expect_by(expect_by, now, timeout_secs)?;
    let ids = resolve_targets(&dir, session_id, targets, &[])?;
    let mut list: Vec<WatchTarget> = ids.iter().map(|id| WatchTarget::new(id, now)).collect();
    for t in &mut list {
        t.apply(&crate::session_probe::probe(&t.id), now);
    }
    let mut rec = insert_in(
        &dir,
        session_id,
        workspace_path,
        "",
        list,
        wait_mode,
        capture_cmd,
        note,
        poll_secs,
        timeout_secs,
        model,
        effort,
        agent_source,
        &uuid::Uuid::new_v4().to_string()[..8],
        now,
    )?;
    rec.expect_by = expect_by;
    write_record(&dir, &rec)?;
    let warn = match targets_outcome(&rec.targets, rec.wait_mode) {
        TargetsOutcome::Waiting => String::new(),
        _ => "⚠️ 目标会话现在就已经满足触发条件（已完成或已失败），这个 watch 会在第一次轮询就立刻触发。".to_string(),
    };
    Ok((rec, warn))
}

/// Resolve and vet the ids a caller wants to wait on: every one must name a
/// session, none may be the waiter itself (that wait can never end) or a
/// session already waiting on the waiter (a two-session deadlock that would
/// only end at both timeouts). Duplicates — including ids already in
/// `existing` — are dropped.
fn resolve_targets(
    dir: &Path,
    waiter: &str,
    wanted: &[String],
    existing: &[WatchTarget],
) -> Result<Vec<String>, String> {
    let waiter_end = crate::session_driver::live_end(waiter).unwrap_or_else(|| waiter.to_string());
    let mut out: Vec<String> = Vec::new();
    for raw in wanted.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        let id = crate::session_probe::resolve_id(raw)?;
        if id == waiter || id == waiter_end {
            return Err(format!("不能等待自己（{raw}）"));
        }
        let waits_on_waiter = list_in(dir).into_iter().any(|w| {
            (w.session_id == id || crate::session_driver::live_end(&id).as_deref() == Some(&w.session_id))
                && w.targets.iter().any(|t| t.id == waiter || t.effective_id.as_deref() == Some(waiter))
        });
        if waits_on_waiter {
            return Err(format!(
                "会话 {raw} 正在等待你，再反过来等它会互相死等到超时；先 stop 掉其中一个 watch"
            ));
        }
        if !out.contains(&id) && !existing.iter().any(|t| t.id == id) {
            out.push(id);
        }
    }
    if out.is_empty() && existing.is_empty() {
        return Err("至少要给一个要等待的会话 id".to_string());
    }
    Ok(out)
}

/// Add sessions to a waiting target watch. The timer re-reads the record on
/// its next wake, so the change takes effect within one poll.
pub fn add_targets(id: &str, wanted: &[String]) -> Result<WatchRecord, String> {
    let dir = watches_dir().ok_or("cannot determine home dir")?;
    let rec = get_in(&dir, id).ok_or_else(|| format!("watch {id} 不存在（已触发或已停止）"))?;
    if !rec.is_target_watch() {
        return Err(format!("watch {id} 等的是 shell 条件，不是会话，不能追加会话"));
    }
    let ids = resolve_targets(&dir, &rec.session_id, wanted, &rec.targets)?;
    let now = now_ms();
    let fresh: Vec<WatchTarget> = ids
        .iter()
        .map(|tid| {
            let mut t = WatchTarget::new(tid, now);
            t.apply(&crate::session_probe::probe(tid), now);
            t
        })
        .collect();
    modify_in(&dir, id, |r| r.targets.extend(fresh.iter().cloned()))
}

/// Drop sessions from a target watch (full ids or prefixes of the registered
/// ones). Refuses to remove the last one: a watch with nothing to wait on
/// should be stopped instead.
pub fn remove_targets(id: &str, unwanted: &[String]) -> Result<WatchRecord, String> {
    let dir = watches_dir().ok_or("cannot determine home dir")?;
    let rec = get_in(&dir, id).ok_or_else(|| format!("watch {id} 不存在（已触发或已停止）"))?;
    let matches = |t: &WatchTarget| {
        unwanted
            .iter()
            .map(|u| u.trim())
            .any(|u| !u.is_empty() && (t.id.starts_with(u) || t.effective_id.as_deref().is_some_and(|e| e.starts_with(u))))
    };
    if !rec.targets.iter().any(matches) {
        return Err(format!("watch {id} 里没有这些会话：{}", unwanted.join(", ")));
    }
    if rec.targets.iter().all(matches) {
        return Err("不能移除全部目标；不想等了就直接 stop 这个 watch".to_string());
    }
    modify_in(&dir, id, |r| r.targets.retain(|t| !matches(t)))
}

/// Locked read-modify-write of one record, so the timer's per-poll write and
/// an agent's add/remove cannot overwrite each other.
fn modify_in(dir: &Path, id: &str, f: impl FnOnce(&mut WatchRecord)) -> Result<WatchRecord, String> {
    with_store_lock(dir, || {
        let mut rec = get_in(dir, id).ok_or_else(|| format!("watch {id} 不存在（已触发或已停止）"))?;
        f(&mut rec);
        write_record(dir, &rec)?;
        Ok(rec)
    })
}

/// Probe every target once and fold the results into the record. Returns the
/// updated record, or `None` when it is gone or superseded.
fn probe_targets_in(
    dir: &Path,
    id: &str,
    generation: u64,
    probe: &dyn Fn(&str) -> crate::session_probe::Probe,
) -> Option<WatchRecord> {
    let rec = get_in(dir, id)?;
    if rec.generation != generation {
        return None;
    }
    // Probe outside the lock: a probe can take a moment (a dsh roster call),
    // and an add/remove must not wait on it.
    let probes: Vec<(String, crate::session_probe::Probe)> =
        rec.targets.iter().map(|t| (t.id.clone(), probe(&t.id))).collect();
    let now = now_ms();
    modify_in(dir, id, |r| {
        for t in &mut r.targets {
            if let Some((_, p)) = probes.iter().find(|(tid, _)| tid == &t.id) {
                t.apply(p, now);
            }
        }
    })
    .map_err(|e| crate::log_debug(&format!("watch {id}: target probe write failed: {e}")))
    .ok()
    .filter(|r| r.generation == generation)
}

/// Put a watch on disk in an explicit dir — test-only door for other modules'
/// tests (handoff's relay test needs a watch to carry without touching the real
/// `~/.fleet/watches`).
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) fn create_in_for_test(
    dir: &Path,
    session_id: &str,
    workspace_path: &str,
    until_cmd: &str,
    capture_cmd: Option<&str>,
    note: Option<&str>,
    id: &str,
    now: u64,
) -> WatchRecord {
    create_in(
        dir,
        session_id,
        workspace_path,
        until_cmd,
        capture_cmd,
        note,
        DEFAULT_POLL_SECS,
        DEFAULT_TIMEOUT_SECS,
        None,
        None,
        None,
        id,
        now,
    )
    .expect("test watch")
}

pub fn get(id: &str) -> Option<WatchRecord> {
    get_in(&watches_dir()?, id)
}

fn get_in(dir: &Path, id: &str) -> Option<WatchRecord> {
    read_in(dir, id).ok().flatten()
}

/// [`get_in`], but telling "no such record" (`Ok(None)`: stopped or fired)
/// apart from a record that exists and could not be read or parsed right now
/// (`Err`). The timer must only exit on the former.
fn read_in(dir: &Path, id: &str) -> Result<Option<WatchRecord>, String> {
    let s = match fs::read_to_string(record_path(dir, id)) {
        Ok(s) => s,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("read: {e}")),
    };
    serde_json::from_str(&s).map(Some).map_err(|e| format!("parse: {e}"))
}

/// Every registered watch, soonest-deadline first.
pub fn list() -> Vec<WatchRecord> {
    let Some(dir) = watches_dir() else {
        return Vec::new();
    };
    list_in(&dir)
}

fn list_in(dir: &Path) -> Vec<WatchRecord> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<WatchRecord> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.file_name().to_string_lossy().ends_with(".json"))
        .filter_map(|e| {
            let s = fs::read_to_string(e.path()).ok()?;
            serde_json::from_str(&s).ok()
        })
        .collect();
    out.sort_by_key(|r| r.deadline_at);
    out
}

/// Whether `session_id` owns a watch that is still armed — any kind, `until`
/// or `sessions`. The plan gate treats this as a legitimate way to end a turn.
pub fn session_has_live_watch(session_id: &str) -> bool {
    let Some(dir) = watches_dir() else {
        return false;
    };
    session_has_live_watch_in(&dir, session_id, now_ms())
}

pub(crate) fn session_has_live_watch_in(dir: &Path, session_id: &str, now: u64) -> bool {
    !session_id.trim().is_empty()
        && list_in(dir)
            .iter()
            .any(|w| w.session_id == session_id && w.is_live(now))
}

// ── session enrichment ────────────────────────────────────────────────────────

/// Lightweight per-session view of an active watch, embedded into `SessionInfo`
/// so the session card can render "👁 watch · elapsed Xm · N times" without an extra
/// round-trip. Elapsed is derived frontend-side from `created` (like every other
/// timestamp on the card), so it isn't duplicated here. Only *active* watches are
/// ever summarized — a fired or stopped watch has already deleted its record.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct WatchSummary {
    pub id: String,
    /// What the session is waiting for, if it gave a `--note`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub note: Option<String>,
    /// Epoch ms the watch was registered — the frontend derives elapsed from this.
    pub created: u64,
    /// Seconds between condition polls.
    pub poll_secs: u64,
    /// Epoch ms after which the watch gives up and fires a timeout resume.
    pub deadline_at: u64,
    /// Condition polls run so far (see [`WatchRecord::poll_count`]).
    pub poll_count: u64,
    /// Consecutive polls whose `until` command could not run at all (see
    /// [`WatchRecord::structural_fail_streak`]). Non-zero ⇒ this watch is not
    /// waiting, it is broken, and the card says so instead of showing a
    /// reassuring poll count.
    #[serde(default)]
    pub structural_fail_streak: u64,
    /// One-line reason for that, e.g. `sh: gh: command not found`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub last_stderr: String,
    /// Epoch ms the agent expected the condition to hold (`--expect-by`). With
    /// it the card draws elapsed time against the expected wait.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expect_by: Option<u64>,
    /// Latest progress line from the watch's `progress` command.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    /// `progress` as a 0..=1 fraction when it holds an `N/M` or `N%` token —
    /// parsed here once so every client draws the same bar.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_fraction: Option<f64>,
    /// Epoch ms `progress` last changed; the card shows how long it has sat still.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_changed_at: Option<u64>,
    /// The sessions a target watch waits on, with their last probed state —
    /// what the waiter's card lists. Empty for a shell-condition watch.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub targets: Vec<WatchTarget>,
    /// `all` / `any` — only for a target watch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_mode: Option<WaitMode>,
}

impl From<&WatchRecord> for WatchSummary {
    fn from(r: &WatchRecord) -> Self {
        Self {
            id: r.id.clone(),
            note: r.note.clone(),
            created: r.created,
            poll_secs: r.poll_secs,
            deadline_at: r.deadline_at,
            poll_count: r.poll_count,
            structural_fail_streak: r.structural_fail_streak,
            last_stderr: r.last_stderr.clone(),
            expect_by: r.expect_by,
            progress: r.progress.clone(),
            progress_fraction: r.progress.as_deref().and_then(parse_progress_fraction),
            progress_changed_at: r.progress_changed_at,
            targets: r.targets.clone(),
            wait_mode: r.is_target_watch().then_some(r.wait_mode),
        }
    }
}

/// The reverse edge of a target watch, stamped on the session being waited
/// on: which session waits for it, through which watch. The waited-on card
/// reads "waited on by N sessions" from these.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct WaitedBy {
    /// The waiting session — the one the watch will resume.
    pub session_id: String,
    pub watch_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// dsh ids are `session-<uuid>` in some registries and bare elsewhere; compare
/// them on the uuid.
fn id_key(id: &str) -> &str {
    id.strip_prefix("session-").unwrap_or(id)
}

#[derive(Default)]
struct WatchIndex {
    /// Waiter session id → its active watches.
    by_waiter: std::collections::HashMap<String, Vec<WatchSummary>>,
    /// Waited-on session id (normalised by [`id_key`]) → who waits on it. A
    /// target is indexed under both its registered id and its chain's live
    /// end, so the waited-on mark follows a handoff to the successor's card.
    by_target: std::collections::HashMap<String, Vec<WaitedBy>>,
}

/// Built once per scanner pass so per-session enrichment stays O(1). A session
/// almost always has zero or one watch and is waited on by nobody.
fn session_watch_index_in(dir: &Path) -> WatchIndex {
    let mut idx = WatchIndex::default();
    for rec in list_in(dir) {
        for t in &rec.targets {
            let edge = WaitedBy {
                session_id: rec.session_id.clone(),
                watch_id: rec.id.clone(),
                note: rec.note.clone(),
            };
            for id in std::iter::once(&t.id).chain(t.effective_id.as_ref()) {
                let list = idx.by_target.entry(id_key(id).to_string()).or_default();
                if !list.contains(&edge) {
                    list.push(edge.clone());
                }
            }
        }
        idx.by_waiter
            .entry(rec.session_id.clone())
            .or_default()
            .push(WatchSummary::from(&rec));
    }
    idx
}

/// Stamp active-watch summaries onto scanned sessions. Called at scan-aggregation
/// time (not inside the mtime-cached per-session parse) because a watch's poll
/// count and very existence change while the waiting session's jsonl doesn't.
///
/// Also overrides [`SessionStatus`] to `Watching` for the sessions that are
/// parked on one. The transcript can't express this state: the turn ended, the
/// `-p` process exited, nothing writes the jsonl again until the watch fires, so
/// `determine_status` decays the session to `Idle` after 30s and it reads as
/// finished work in every client (no run dot, an "idle" label, filtered out of
/// `fleet agents`). The side channel is the only thing that knows a Fleet timer
/// will `claude --resume` it — same shape as `remote_disconnect`, which likewise
/// overrides a transcript-derived status from a record on disk.
///
/// [`SessionStatus`]: crate::session::SessionStatus
pub fn enrich_sessions(sessions: &mut [crate::session::SessionInfo]) {
    let Some(dir) = watches_dir() else {
        return;
    };
    enrich_sessions_in(&dir, sessions);
}

pub(crate) fn enrich_sessions_in(dir: &Path, sessions: &mut [crate::session::SessionInfo]) {
    let idx = session_watch_index_in(dir);
    if idx.by_waiter.is_empty() {
        return;
    }
    for s in sessions.iter_mut() {
        if let Some(edges) = idx.by_target.get(id_key(&s.id)) {
            s.waited_by = edges.clone();
        }
        if let Some(w) = idx.by_waiter.get(&s.id) {
            s.watches = w.clone();
            if watch_status_applies(s) {
                s.status = crate::session::SessionStatus::Watching;
            }
        }
    }
}

/// Whether the `Watching` override may replace this session's status.
///
/// Deliberately narrow — the override only rescues the two statuses a parked
/// session actually decays into (`Idle` past the 30s fallthrough, `WaitingInput`
/// in the window right after the turn ended). Anything else is either a live
/// turn, which outranks "waiting on a timer" because the session is *doing*
/// something right now, or an error state (`RateLimited`, `ServerErrored`,
/// `Stuck`) whose whole job is to be visible. A live process likewise wins: a
/// registering session that is still mid-turn — or one the user resumed by hand
/// while the watch sits armed — is not waiting on anything.
///
/// Except when the process is alive only because the ended turn left
/// background tasks running: `claude -p` does not exit until its background
/// shells do, so a session that armed a watch *and* left a poller behind keeps
/// a live pid at `WaitingInput`/`Idle` for as long as the poller runs. Without
/// this it fell through to "ready to accept" in the task list while its watch
/// was still polling.
fn watch_status_applies(s: &crate::session::SessionInfo) -> bool {
    use crate::session::SessionStatus as St;
    if !matches!(s.status, St::Idle | St::WaitingInput) {
        return false;
    }
    !s.proc_alive || s.background_tasks.iter().any(|t| t.is_running())
}

pub(crate) fn for_session_in(dir: &Path, session_id: &str) -> Vec<WatchRecord> {
    list_in(dir)
        .into_iter()
        .filter(|r| r.session_id == session_id)
        .collect()
}

/// Re-point every watch owned by `from` at `to`, returning the moved records.
///
/// A watch names the session it will reanimate, so a session that hands its
/// baton off leaves behind a timer that resumes *itself* — a retired hop gets
/// resurrected minutes later and edits the same worktree its successor is
/// working in (observed 2026-09-14: hop 72 woke at 13:55:05 behind hop 73,
/// both holding the same "merge it if green" instruction). Stopping the watch
/// instead would be safe but lossy: the thing it waits for still matters, and
/// the successor would have to notice and re-arm by hand. So the watch moves
/// with the baton, along with the launch knobs the resume will need — the
/// successor's model/effort/source, not the predecessor's.
///
/// Any timer already napping re-reads the record on its next wake, so the move
/// needs no process signalling. Idempotent: an empty result means there was
/// nothing to move.
pub fn transfer_session(
    from: &str,
    to: &str,
    model: Option<&str>,
    effort: Option<&str>,
    agent_source: Option<&str>,
) -> Vec<WatchRecord> {
    let Some(dir) = watches_dir() else {
        return Vec::new();
    };
    transfer_session_in(&dir, from, to, model, effort, agent_source)
}

pub(crate) fn transfer_session_in(
    dir: &Path,
    from: &str,
    to: &str,
    model: Option<&str>,
    effort: Option<&str>,
    agent_source: Option<&str>,
) -> Vec<WatchRecord> {
    if from == to || to.trim().is_empty() {
        return Vec::new();
    }
    let blank = |s: &str| s.trim().is_empty();
    let mut moved = Vec::new();
    for mut rec in for_session_in(dir, from) {
        rec.session_id = to.to_string();
        if let Some(m) = model.filter(|m| !blank(m)) {
            rec.model = Some(m.to_string());
        }
        if let Some(e) = effort.filter(|e| !blank(e)) {
            rec.effort = Some(e.to_string());
        }
        if let Some(a) = agent_source.filter(|a| !blank(a)) {
            rec.agent_source = Some(a.to_string());
        }
        if write_record(dir, &rec).is_ok() {
            moved.push(rec);
        }
    }
    moved
}

/// Stop a watch. Idempotent — returns whether a record was actually removed.
///
/// Any timer already napping on this watch finds the record gone on its next wake
/// and exits without firing, so no process needs to be killed.
pub fn stop(id: &str) -> bool {
    let Some(dir) = watches_dir() else {
        return false;
    };
    stop_in(&dir, id)
}

fn stop_in(dir: &Path, id: &str) -> bool {
    with_store_lock(dir, || fs::remove_file(record_path(dir, id)).is_ok())
}

// ── firing ────────────────────────────────────────────────────────────────────

/// Why a claim was refused, so the timer process can log something truthful.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClaimError {
    /// The watch was stopped, or another timer already fired it (the record is gone).
    Gone,
    /// The reconcile sweep re-armed the watch under a newer generation; this timer
    /// is stale and must exit.
    StaleGeneration { expected: u64, found: u64 },
}

impl std::fmt::Display for ClaimError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Gone => write!(f, "watch was stopped or already fired"),
            Self::StaleGeneration { expected, found } => write!(
                f,
                "stale timer (held generation {expected}, record is at {found})"
            ),
        }
    }
}

/// Atomically take the single fire of a watch.
///
/// A watch fires once, so this *removes* the record as it grants the fire. That
/// unlink is the serialization point: if two timers both see the condition met in
/// the same poll window, the first to unlink wins and the second gets [`Gone`] —
/// exactly one resume, no matter how many timers are armed.
///
/// Returns the record so the caller can resume the session straight from it.
pub fn claim_fire(id: &str, generation: u64) -> Result<WatchRecord, ClaimError> {
    let dir = watches_dir().ok_or(ClaimError::Gone)?;
    claim_fire_in(&dir, id, generation)
}

fn claim_fire_in(dir: &Path, id: &str, generation: u64) -> Result<WatchRecord, ClaimError> {
    with_store_lock(dir, || claim_fire_locked(dir, id, generation))
}

fn claim_fire_locked(dir: &Path, id: &str, generation: u64) -> Result<WatchRecord, ClaimError> {
    let rec = get_in(dir, id).ok_or(ClaimError::Gone)?;
    if rec.generation != generation {
        return Err(ClaimError::StaleGeneration {
            expected: generation,
            found: rec.generation,
        });
    }
    // One-shot: unlinking the record IS the fire. Whoever removes it first is the
    // sole winner; a racing timer's remove fails and it reads that as `Gone`.
    if fs::remove_file(record_path(dir, id)).is_err() {
        return Err(ClaimError::Gone);
    }
    Ok(rec)
}

// ── condition timer + resume ────────────────────────────────────────────────────

/// Longest a timer naps in one go before re-checking. Caps how long a timer
/// lingers after `fleet watch stop` deletes the record (it notices on the next
/// wake and exits), and bounds clock-drift from one long nap over a suspend.
const POLL_CAP_MS: u64 = 30_000;

/// Consecutive unreadable-record polls (each [`POLL_CAP_MS`] apart, so ~10
/// minutes) before a timer stops retrying.
const MAX_UNREADABLE_STREAK: u32 = 20;

/// What the timer should do this iteration. Pure decision, split out so the
/// nap/fire/exit logic is unit-testable without spawning subprocesses or sleeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TimerStep {
    /// Record gone or superseded — the timer should exit.
    Exit,
    /// Fire now. `timed_out` distinguishes "condition met" from "deadline passed".
    Fire { timed_out: bool },
    /// Not yet, and past `expect_by`: wake the session once to self-check,
    /// then keep polling.
    CheckIn,
    /// Not yet — nap this many milliseconds and re-check.
    Nap { ms: u64 },
}

/// Decide the timer's next move. `condition_met` is evaluated lazily, only after
/// the generation and deadline checks pass, so the shell poll runs no more than
/// once per wake and never for an already-stale timer.
fn decide(
    rec: &WatchRecord,
    generation: u64,
    now: u64,
    condition_met: impl FnOnce() -> bool,
) -> TimerStep {
    if rec.generation != generation {
        return TimerStep::Exit;
    }
    if rec.is_expired(now) {
        return TimerStep::Fire { timed_out: true };
    }
    if condition_met() {
        return TimerStep::Fire { timed_out: false };
    }
    if rec.check_in_due(now) {
        return TimerStep::CheckIn;
    }
    // Never nap past a pending check-in either, so it lands on time.
    let wake_at = match rec.expect_by {
        Some(t) if !rec.checked_in => t.min(rec.deadline_at),
        _ => rec.deadline_at,
    };
    let remaining = wake_at.saturating_sub(now);
    // Nap at most one poll interval, never past POLL_CAP_MS, and never past the
    // deadline (so the timeout fire lands on time rather than a poll-cap late).
    let nap = rec
        .poll_secs
        .saturating_mul(1000)
        .min(POLL_CAP_MS)
        .min(remaining.max(1));
    TimerStep::Nap { ms: nap }
}

/// Run the `until` command; exit status 0 ⇒ the condition is met. Delegates to
/// the shared [`crate::process_util::gate_probe`] so watch / schedule / loop all
/// evaluate a `--until` gate identically (spawn failure ⇒ not met + logged).
/// Unlike the schedule/loop gates, watch keeps the whole outcome: the exit code
/// and stderr are written onto the record each poll so a watch that never fires
/// can be diagnosed while it is still waiting. The event text comes from the
/// separate `capture` command.
fn poll_probe(cmd: &str) -> crate::process_util::GateOutcome {
    crate::process_util::gate_probe(cmd)
}

/// Run the `capture` command; its trimmed stdout becomes the event text handed to
/// the resumed session. Empty when there is no capture command or it produced
/// nothing — the resume prompt then just says the watch fired.
fn capture_event(rec: &WatchRecord) -> String {
    let Some(cmd) = &rec.capture_cmd else {
        return String::new();
    };
    match crate::process_util::shell_command(cmd).output() {
        Ok(out) => String::from_utf8_lossy(&out.stdout).trim().to_string(),
        Err(e) => {
            crate::log_debug(&format!(
                "watch capture: cannot run capture-command ({e}): {cmd}"
            ));
            String::new()
        }
    }
}

/// Longest one `progress` sample may run. It runs on every poll right after the
/// `until` probe, so a hung one must not stall the timer's heartbeat.
const PROGRESS_LIMIT_SECS: u64 = 15;

/// Cap on a stored progress line: it is a chip label, not a log.
pub const PROGRESS_TEXT_CAP: usize = 120;

/// Run the `progress` command (bounded by [`PROGRESS_LIMIT_SECS`]) and return
/// its first non-empty stdout line. `None` when it failed to run, timed out,
/// exited non-zero or printed nothing — the caller then keeps the last value
/// rather than blanking a progress that was merely unreadable for one poll.
fn sample_progress(cmd: &str) -> Option<String> {
    use std::io::Read;
    let mut child = crate::process_util::shell_command(cmd)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| crate::log_debug(&format!("watch progress: cannot run ({e}): {cmd}")))
        .ok()?;
    // Drain stdout on a thread so a chatty command can't fill the pipe and
    // block itself while we wait on it.
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut buf = Vec::new();
        let _ = stdout.read_to_end(&mut buf);
        buf
    });
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(PROGRESS_LIMIT_SECS);
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if std::time::Instant::now() < deadline => {
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                crate::log_debug(&format!("watch progress: timed out: {cmd}"));
                return None;
            }
        }
    };
    let buf = reader.join().ok()?;
    if !status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&buf);
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    Some(crate::process_util::truncate_chars(line, PROGRESS_TEXT_CAP))
}

/// Fold one progress sample into the record, stamping `progress_changed_at`
/// only when the line actually changed. A `None` sample keeps the last value.
fn record_progress(rec: &mut WatchRecord, sample: Option<String>, now: u64) {
    let Some(line) = sample else { return };
    if rec.progress.as_deref() != Some(line.as_str()) {
        rec.progress = Some(line);
        rec.progress_changed_at = Some(now);
    }
}

/// Read a progress line as a 0..=1 fraction: the first `N/M` token (M > 0) or
/// `N%` token, wherever it sits in the line — `3/8`, `CI: 3/5 jobs green`,
/// `(42%)`. Values past the end clamp to 1. `None` for free text.
pub fn parse_progress_fraction(line: &str) -> Option<f64> {
    let num = |s: &str| s.parse::<f64>().ok().filter(|v| v.is_finite() && *v >= 0.0);
    for raw in line.split_whitespace() {
        let tok = raw.trim_matches(|c: char| !(c.is_ascii_digit() || c == '.' || c == '/' || c == '%'));
        if let Some(pct) = tok.strip_suffix('%') {
            if let Some(v) = num(pct) {
                return Some((v / 100.0).min(1.0));
            }
        } else if let Some((a, b)) = tok.split_once('/') {
            if let (Some(done), Some(total)) = (num(a), num(b)) {
                if total > 0.0 {
                    return Some((done / total).min(1.0));
                }
            }
        }
    }
    None
}

/// The resume prompts' progress line; empty without a progress command.
fn progress_line(rec: &WatchRecord) -> String {
    match (&rec.progress_cmd, &rec.progress) {
        (Some(_), Some(p)) => format!(
            "\n最后一次进度：{p}（{} 起未变）",
            rec.progress_changed_at.map(fmt_local).unwrap_or_default()
        ),
        (Some(cmd), None) => format!("\n进度命令从未输出过进度：{cmd}"),
        _ => String::new(),
    }
}

/// The prompt the resumed turn wakes up to: why it came back (condition met vs
/// timed out), what it was waiting for, the captured event text, and a footer
/// making clear this is a Fleet-driven resume, not a user message.
pub fn compose_resume_prompt(rec: &WatchRecord, event_text: &str, timed_out: bool) -> String {
    let mut out = String::new();
    if rec.is_target_watch() {
        out.push_str(&targets_headline(rec, timed_out));
        out.push_str("\n\n");
        out.push_str(&targets_table(rec));
    } else if timed_out {
        out.push_str(&format!(
            "你注册的 Fleet watch `{}` 已超时——等待的条件在超时前没有满足。",
            rec.id
        ));
        // Hand over the evidence, not just the verdict: without it the woken
        // agent's only move is to guess and re-register the same broken command.
        out.push_str(&format!("\n\nuntil 命令：{}", rec.until_cmd));
        out.push_str(&format!(
            "\n轮询 {} 次，最后一次 exit {}",
            rec.poll_count,
            rec.last_exit
                .map(|c| c.to_string())
                .unwrap_or_else(|| "?".into())
        ));
        if !rec.last_stderr.is_empty() {
            out.push_str(&format!("\n最后一次 stderr：{}", rec.last_stderr));
        }
        out.push_str(&progress_line(rec));
        if rec.structural_fail_streak > 0 {
            out.push_str(&format!(
                "\n\n注意：最后 {} 次轮询都是**结构性失败**（命令跑不起来，不是条件没满足）。\
                 别原样重挂——先在 Bash 里手跑这条 until，确认它在未满足时退 1、满足时退 0。",
                rec.structural_fail_streak
            ));
        }
    } else {
        out.push_str(&format!(
            "你注册的 Fleet watch `{}` 触发了——等待的条件已满足。",
            rec.id
        ));
    }
    if let Some(note) = &rec.note {
        out.push_str(&format!("\n\n等待的是：{note}"));
    }
    if !event_text.is_empty() {
        out.push_str("\n\n---\n");
        out.push_str(event_text);
    }
    if rec.is_target_watch() {
        out.push_str(&targets_follow_up(rec, timed_out));
    }
    out.push_str(
        "\n\n---\n（这是 Fleet watch 在后台轮询到条件后自动 resume 本会话的，\
         不是用户消息。请据此向老板汇报结果，别再重复注册 Monitor/后台任务。）",
    );
    out
}

/// Short form of a session id for prompts: the 8-character prefix every Fleet
/// surface prints (dsh's `session-` prefix dropped first).
fn short_id(id: &str) -> &str {
    let bare = id.strip_prefix("session-").unwrap_or(id);
    bare.get(..8).unwrap_or(bare)
}

fn phase_label(p: Option<crate::session_probe::Phase>) -> &'static str {
    use crate::session_probe::Phase as P;
    match p {
        Some(P::Running) => "运行中",
        Some(P::Parked) => "等老板答卡",
        Some(P::Blocked) => "受阻",
        Some(P::Unknown) => "状态未知",
        Some(P::Done) => "已完成",
        Some(P::Failed) => "失败",
        None => "未探测",
    }
}

fn targets_headline(rec: &WatchRecord, timed_out: bool) -> String {
    let n = rec.targets.len();
    if timed_out {
        return format!("你注册的 Fleet watch `{}` 已超时——等待的 {n} 个会话在超时前没有全部结束。", rec.id);
    }
    match targets_outcome(&rec.targets, rec.wait_mode) {
        TargetsOutcome::Failed => format!(
            "你注册的 Fleet watch `{}` 触发了——等待的会话里**有会话失败了**（其余会话不一定已结束）。",
            rec.id
        ),
        TargetsOutcome::AnyDone => format!(
            "你注册的 Fleet watch `{}` 触发了——等待的 {n} 个会话里已有会话完成（any 模式）。",
            rec.id
        ),
        _ => format!("你注册的 Fleet watch `{}` 触发了——等待的 {n} 个会话都已完成。", rec.id),
    }
}

/// One line per target: id (and the chain end it resolved to), engine, phase, why.
pub fn targets_table(rec: &WatchRecord) -> String {
    rec.targets
        .iter()
        .map(|t| {
            let chain = match &t.effective_id {
                Some(e) => format!(" → 接力链尾 `{e}`"),
                None => String::new(),
            };
            let src = t.source.as_deref().map(|s| format!(" [{s}]")).unwrap_or_default();
            let detail = if t.detail.is_empty() { String::new() } else { format!("：{}", t.detail) };
            format!("- `{}`{chain}{src} {}{detail}", t.id, phase_label(t.phase))
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// What the woken agent can do next, given which targets are still open.
fn targets_follow_up(rec: &WatchRecord, timed_out: bool) -> String {
    let open: Vec<&str> = rec
        .targets
        .iter()
        .filter(|t| !t.phase.is_some_and(|p| p.is_terminal()))
        .map(|t| short_id(t.effective_id.as_deref().unwrap_or(&t.id)))
        .collect();
    let mut out = String::from(
        "\n\n用 `fleet__inspect` 的 get 看各会话的结果（失败的会话看它 transcript 尾部的报错），再向老板汇报或决定下一步。",
    );
    if !open.is_empty() && !timed_out {
        out.push_str(&format!(
            "\n还没结束的会话：{}。这个 watch 已经触发并消失；还要继续等它们，就用 `fleet__watch` create 并传 `sessions` 重新挂。",
            open.join(", ")
        ));
    }
    out
}

/// Local wall-clock rendering of an epoch-ms instant for a resume prompt.
pub fn fmt_local(ms: u64) -> String {
    use chrono::{Local, TimeZone};
    Local
        .timestamp_millis_opt(ms as i64)
        .single()
        .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
        .unwrap_or_else(|| ms.to_string())
}

/// The prompt an expect-by check-in wakes the session with: the condition is
/// overdue, here is the evidence, go check whether the `until` itself is wrong.
pub fn compose_check_in_prompt(rec: &WatchRecord) -> String {
    let mut out = format!(
        "你注册的 Fleet watch `{}` 已过你预期条件成立的时间（{}），但条件仍未成立。\
         watch **没有**取消，仍在每 {} 秒轮询一次，{} 超时。",
        rec.id,
        rec.expect_by.map(fmt_local).unwrap_or_default(),
        rec.poll_secs,
        fmt_local(rec.deadline_at),
    );
    if let Some(note) = &rec.note {
        out.push_str(&format!("\n\n等待的是：{note}"));
    }
    if rec.is_target_watch() {
        out.push_str("\n\n各会话当前状态：\n");
        out.push_str(&targets_table(rec));
        out.push_str(
            "\n\n请自查：这些会话是确实还在干活，还是卡住了（受阻/状态未知的看 detail）？\
             需要就用 `fleet__inspect` 看它们的详情、用 `fleet__control` 给它们发消息；\
             等的会话不对就用 `fleet__watch` 的 add / remove 调整。条件没问题就直接结束回合，watch 会继续等。\
             \n\n---\n（这是 Fleet watch 的预期时间自查唤醒，只会发生这一次，不是用户消息。）",
        );
        return out;
    }
    out.push_str(&format!("\n\nuntil 命令：{}", rec.until_cmd));
    out.push_str(&format!(
        "\n已轮询 {} 次，最后一次 exit {}",
        rec.poll_count,
        rec.last_exit
            .map(|c| c.to_string())
            .unwrap_or_else(|| "?".into())
    ));
    if !rec.last_stderr.is_empty() {
        out.push_str(&format!("\n最后一次 stderr：{}", rec.last_stderr));
    }
    out.push_str(&progress_line(rec));
    out.push_str(
        "\n\n请自查：是等的事确实还没发生，还是 until 写错了、永远不会成立？\
         先确认那件事现在的真实状态；如果它已经发生了，就说明 until 写错了。\
         找一个条件已满足的真实样本手跑一遍 until，确认它会退 0。\
         条件没问题就直接结束回合，watch 会继续等；写错了就 stop 掉这个 watch，修好后重新注册。\
         \n\n---\n（这是 Fleet watch 的预期时间自查唤醒，只会发生这一次，不是用户消息。）",
    );
    out
}

/// Deliver the one expect-by check-in: mark it delivered on the record (so a
/// re-armed timer never sends a second one), then resume the session with the
/// check-in prompt. Unlike [`fire_in`] the record stays — the watch keeps
/// waiting. Returns `Ok(false)` when there was nothing to do (already checked
/// in, or no `expect_by`).
fn check_in_in(
    dir: &Path,
    id: &str,
    generation: u64,
    interrupt_if_live: &dyn Fn(&str) -> bool,
    resume: &ResumeFn<'_>,
) -> Result<bool, ClaimError> {
    let mut rec = get_in(dir, id).ok_or(ClaimError::Gone)?;
    if rec.generation != generation {
        return Err(ClaimError::StaleGeneration {
            expected: generation,
            found: rec.generation,
        });
    }
    if rec.checked_in || rec.expect_by.is_none() {
        return Ok(false);
    }
    // Persist the flag before resuming: a lost check-in is cheap, a repeated
    // one wakes the agent twice for the same question.
    rec.checked_in = true;
    write_record(dir, &rec).map_err(|_| ClaimError::Gone)?;
    let prompt = compose_check_in_prompt(&rec);
    // Same single-writer rule as `fire_in`: never resume on top of a live turn.
    if interrupt_if_live(&rec.session_id) {
        crate::log_debug(&format!(
            "watch {id}: session {} still live at check-in; interrupted it before resuming",
            rec.session_id
        ));
    }
    match resume(&rec, &prompt) {
        Ok(()) => crate::log_debug(&format!(
            "watch {id}: expect-by check-in -> resumed session {}",
            rec.session_id
        )),
        Err(e) => crate::log_debug(&format!("watch {id}: check-in resume failed: {e}")),
    }
    Ok(true)
}

/// Signature of the resume side-effect — injected so the fire path is testable
/// without launching a real `claude --resume`. Given the claimed record and the
/// composed prompt, reanimate the session.
type ResumeFn<'a> = dyn Fn(&WatchRecord, &str) -> Result<(), String> + 'a;

/// Fire the watch: claim the single slot (retiring the record), capture the event
/// text, compose the prompt, and resume the session. A resume failure is logged
/// rather than propagated — the record is already consumed, and re-arming would
/// risk a double-resume. Returns the claimed record, or the claim error if a
/// racing timer already fired it.
#[cfg(test)]
fn fire_in(
    dir: &Path,
    id: &str,
    generation: u64,
    timed_out: bool,
    capture: &dyn Fn(&WatchRecord) -> String,
    interrupt_if_live: &dyn Fn(&str) -> bool,
    resume: &ResumeFn<'_>,
) -> Result<WatchRecord, ClaimError> {
    fire_in_with_defer(dir, id, generation, timed_out, capture, &|_, _| None, interrupt_if_live, resume)
}

/// [`fire_in`] with a `defer` step ahead of the interrupt. `defer` hands the
/// event to a session whose turn is still *working* (see [`defer_to_live_turn`])
/// and returns `Some(outcome)` when it took the event; `None` falls through to
/// interrupt-then-resume.
#[allow(clippy::too_many_arguments)]
fn fire_in_with_defer(
    dir: &Path,
    id: &str,
    generation: u64,
    timed_out: bool,
    capture: &dyn Fn(&WatchRecord) -> String,
    defer: &dyn Fn(&WatchRecord, &str) -> Option<Result<String, String>>,
    interrupt_if_live: &dyn Fn(&str) -> bool,
    resume: &ResumeFn<'_>,
) -> Result<WatchRecord, ClaimError> {
    let rec = claim_fire_in(dir, id, generation)?;
    let event_text = if timed_out {
        String::new()
    } else {
        capture(&rec)
    };
    let prompt = compose_resume_prompt(&rec, &event_text, timed_out);
    let kind = if timed_out { "timeout" } else { "condition" };
    // A live turn that is still working is never interrupted for a watch: the
    // event joins the session's message queue and reaches it in this turn (live
    // inject) or the next (queue drain). Only a turn blocked on the user falls
    // through to the interrupt below — the session-driver rule that only a turn
    // waiting on a card may be cut short.
    if let Some(outcome) = defer(&rec, &prompt) {
        match outcome {
            Ok(how) => crate::log_debug(&format!(
                "watch {id}: fired ({kind}) while session {} was working -> {how}",
                rec.session_id
            )),
            Err(e) => crate::log_debug(&format!(
                "watch {id}: fired ({kind}) while session {} was working, but queueing failed: {e} (event lost)",
                rec.session_id
            )),
        }
        return Ok(rec);
    }
    // Still live here means the turn is blocked on a decision card, whose hook
    // keeps the CLI process alive for its full wait window (up to 600s).
    // Resuming then would put a *second* `claude` on the same transcript, which
    // is exactly how a session gets corrupted; `parked::answer_with` guards the
    // same way before every resume. Interrupt the waiting turn first so only
    // one turn ever runs on the transcript.
    if interrupt_if_live(&rec.session_id) {
        crate::log_debug(&format!(
            "watch {id}: session {} still live at fire time; interrupted it before resuming",
            rec.session_id
        ));
    }
    match resume(&rec, &prompt) {
        Ok(()) => crate::log_debug(&format!(
            "watch {id}: fired ({kind}) -> resumed session {}",
            rec.session_id
        )),
        Err(e) => crate::log_debug(&format!(
            "watch {id}: fired ({kind}) but resume failed: {e} (event lost)"
        )),
    }
    Ok(rec)
}

/// Reanimate the session via its agent source, mirroring how auto-resume fires
/// `claude --resume <id> -p <prompt>`. `on_exit` fires when the resumed turn
/// ends; the drive lease is released just before it, inside the same reaper.
fn spawn_resume(
    rec: &WatchRecord,
    prompt: &str,
    on_exit: Box<dyn FnOnce(bool) + Send>,
) -> Result<(), String> {
    crate::agent_source::resume_session(
        rec.agent_source.as_deref().unwrap_or("claude"),
        &crate::agent_source::ResumeSpec {
            session_id: rec.session_id.clone(),
            workspace_path: rec.workspace_path.clone(),
            prompt: prompt.to_string(),
            model: rec.model.clone(),
            effort: rec.effort.clone(),
            permission_mode: None,
            images: Vec::new(),
            rewind_from_refusal: None,
        },
        crate::session_driver::Driver::continue_("watch"),
        on_exit,
    )
}

/// [`spawn_resume`], but a resume the drive lease refuses (a parked card is
/// waiting for its answer, another driver's turn is in flight) queues the event
/// instead of losing it: the queue drain delivers it once the session is free.
/// A retired session's event goes the same way, and `enqueue` re-addresses it
/// to the session that took the work over.
fn resume_or_queue(
    rec: &WatchRecord,
    prompt: &str,
    on_exit: Box<dyn FnOnce(bool) + Send>,
) -> Result<(), String> {
    match spawn_resume(rec, prompt, on_exit) {
        Err(e) if e.starts_with("drive lease:") || e.starts_with(crate::agent_source::RETIRED_ERR_PREFIX) => {
            // `Agent`: the event is Fleet speaking, never the user's approval.
            let how = crate::pending_message::enqueue(
                &rec.session_id,
                &rec.workspace_path,
                prompt,
                crate::pending_message::Sender::Agent,
            )
            .map_err(|q| format!("{e}; queueing failed: {q}"))?;
            crate::log_debug(&format!(
                "watch {}: resume refused ({e}) -> {how:?} for session {}",
                rec.id, rec.session_id
            ));
            Ok(())
        }
        other => other,
    }
}

/// SIGINT the session if a Fleet-owned CLI is still running it, returning
/// whether it interrupted anything. Shared shape with `parked::answer_with`'s
/// pre-resume guard: never launch a resume while the original turn can still be
/// appending to the same transcript.
fn interrupt_if_live(session_id: &str) -> bool {
    if crate::parked::session_alive(session_id) {
        crate::parked::interrupt_session(session_id)
    } else {
        false
    }
}

/// Hand the fired event to a session whose turn is still working, instead of
/// interrupting it. `None` when the session is not running, or is running but
/// blocked on the user (a guard prompt, or a decision card that cannot step
/// aside) — those fall through to interrupt-then-resume.
fn defer_to_live_turn(rec: &WatchRecord, prompt: &str) -> Option<Result<String, String>> {
    if !crate::parked::session_alive(&rec.session_id) {
        return None;
    }
    if crate::codex_source::session_has_pending_decision(&rec.session_id)
        && !card_steps_aside(&rec.session_id)
    {
        return None;
    }
    // `Agent`: the event is Fleet speaking, not the user — it must never read
    // as the user's approval of anything.
    Some(
        crate::pending_message::enqueue(
            &rec.session_id,
            &rec.workspace_path,
            prompt,
            crate::pending_message::Sender::Agent,
        )
        .map(|d| format!("{d:?}")),
    )
}

/// A turn whose only pending decision is a `fleet__ask` / `fleet__render_a2ui`
/// card, on a session that takes live injects, needs no interrupt: the inject
/// makes the card step aside (see [`crate::ask_preempt`]) and the event is
/// handled in this turn. Codex has no inject socket, so it keeps the interrupt. The turn's claude
/// host delivers it too (see `pending_message::enqueue`), and is the only path on Windows.
fn card_steps_aside(session_id: &str) -> bool {
    !crate::codex_source::session_has_unpreemptible_decision(session_id)
        && (crate::live_inject::can_inject(session_id) || crate::claude_host::has_live_host(session_id))
}

/// Fire the watch and, when it resumed the session, block until that turn
/// ends.
///
/// The timer process is the drive-lease holder of the resume it starts, and the
/// lease is released by the resume's reaper thread — which lives in this
/// process. Returning right after the spawn (as this used to) let the process
/// exit with the lease still on disk, where it counted as live for the whole
/// [`crate::session_driver::SPAWN_GRACE_MS`] whatever the turn did. A second
/// watch or a queued message arriving after a short resumed turn ended, but
/// inside that window, was refused by a turn that no longer existed; the queue
/// drain then dropped the text (seen 2026-10-26 on session 5c9b9a59). Waiting
/// here frees the session the moment its turn really ends.
fn fire_real(id: &str, generation: u64, timed_out: bool) -> Result<WatchRecord, ClaimError> {
    let dir = watches_dir().ok_or(ClaimError::Gone)?;
    let (turn_done, turn_ended) = std::sync::mpsc::channel::<()>();
    let fired = fire_in_with_defer(
        &dir,
        id,
        generation,
        timed_out,
        &capture_event,
        &defer_to_live_turn,
        &interrupt_if_live,
        &|rec, prompt| {
            let done = turn_done.clone();
            resume_or_queue(rec, prompt, Box::new(move |_| {
                let _ = done.send(());
            }))
        },
    );
    drop(turn_done);
    wait_for_resumed_turn(&turn_ended, id);
    fired
}

/// Block until the resume started by [`fire_real`] ends. Returns at once when
/// nothing was resumed: a refused or failed resume drops its `on_exit` unrun,
/// which disconnects the channel. Bounded by the lease's own ceiling so a
/// source that never reports the turn's end cannot pin the timer forever.
fn wait_for_resumed_turn(turn_ended: &std::sync::mpsc::Receiver<()>, id: &str) {
    let ceiling = std::time::Duration::from_millis(crate::session_driver::RUNNING_MAX_MS);
    if let Err(std::sync::mpsc::RecvTimeoutError::Timeout) = turn_ended.recv_timeout(ceiling) {
        crate::log_debug(&format!("watch {id}: resumed turn never reported its end; timer exiting"));
    }
}

/// The blocking timer loop — the body of `fleet watch fire <id> <gen>`. Polls the
/// condition each interval; on a met condition (or a passed deadline) it fires
/// once and returns. Exits quietly when the record is gone (stopped / already
/// fired) or superseded by a newer generation. Thin by design — the fire/nap
/// decision lives in the unit-tested [`decide`], only the real `sleep` and shell
/// poll live here.
pub fn run_timer_blocking(id: &str, generation: u64) {
    let mut unreadable_streak = 0u32;
    loop {
        let Some(dir) = watches_dir() else {
            crate::log_debug(&format!("watch {id}: no home dir, timer exiting"));
            return;
        };
        let rec = match read_in(&dir, id) {
            Ok(Some(rec)) => {
                unreadable_streak = 0;
                // This process serves one watch, so one incognito owner
                // covers every log line it writes — the resume included.
                crate::incognito::redact_process_logs(&rec.session_id);
                rec
            }
            Ok(None) => {
                crate::log_debug(&format!("watch {id}: record gone, timer exiting"));
                return;
            }
            Err(e) => {
                // The record is still on disk; a transient read failure must not
                // end the wait. Give up only if it stays unreadable.
                unreadable_streak += 1;
                if unreadable_streak >= MAX_UNREADABLE_STREAK {
                    crate::log_debug(&format!(
                        "watch {id}: record unreadable {unreadable_streak} polls in a row ({e}), timer exiting"
                    ));
                    return;
                }
                crate::log_debug(&format!("watch {id}: record unreadable ({e}), retrying"));
                std::thread::sleep(std::time::Duration::from_millis(POLL_CAP_MS));
                continue;
            }
        };
        // `decide` stays a pure exit-code decision; the outcome is stashed here
        // so the Nap branch can persist the diagnosis alongside the heartbeat.
        let probed: std::cell::RefCell<Option<crate::process_util::GateOutcome>> =
            std::cell::RefCell::new(None);
        let step = decide(&rec, generation, now_ms(), || {
            if rec.is_target_watch() {
                // Native condition: probe the sessions, persist what each
                // one looks like (the cards read it), fire on the outcome.
                return watches_dir()
                    .and_then(|d| probe_targets_in(&d, id, generation, &crate::session_probe::probe))
                    .is_some_and(|r| targets_outcome(&r.targets, r.wait_mode) != TargetsOutcome::Waiting);
            }
            let out = poll_probe(&rec.until_cmd);
            let met = out.met;
            *probed.borrow_mut() = Some(out);
            met
        });
        // Only a poll that is going to keep waiting samples progress; a fire or
        // exit retires the record, so the sample would have nowhere to land.
        let progress = match (&step, &rec.progress_cmd) {
            (TimerStep::Nap { .. } | TimerStep::CheckIn, Some(cmd)) => sample_progress(cmd),
            _ => None,
        };
        match step {
            TimerStep::Exit => {
                crate::log_debug(&format!(
                    "watch {id}: superseded (held gen {generation}), timer exiting"
                ));
                return;
            }
            TimerStep::Fire { timed_out } => {
                if let Err(e) = fire_real(id, generation, timed_out) {
                    crate::log_debug(&format!("watch {id}: fire refused ({e})"));
                }
                return;
            }
            TimerStep::CheckIn => {
                // Record this poll first so the check-in prompt carries its
                // exit code and the up-to-date count.
                if let Some(dir) = watches_dir() {
                    touch_in(&dir, id, generation, now_ms(), probed.borrow().as_ref(), progress);
                    if let Err(e) = check_in_in(
                        &dir,
                        id,
                        generation,
                        &interrupt_if_live,
                        // The timer keeps running after a check-in, so the
                        // resume's reaper stays in this process and releases
                        // the lease when that turn ends.
                        &|rec, prompt| resume_or_queue(rec, prompt, Box::new(|_| {})),
                    ) {
                        crate::log_debug(&format!("watch {id}: check-in refused ({e})"));
                    }
                }
                // Nap like any other unmet poll; also keeps a failed check-in
                // write from spinning the probe in a tight loop.
                std::thread::sleep(std::time::Duration::from_millis(
                    rec.poll_secs.saturating_mul(1000).min(POLL_CAP_MS),
                ));
            }
            TimerStep::Nap { ms } => {
                // Heartbeat: record that a live timer just polled, so reconcile
                // doesn't mistake this watch for stranded. Preserves generation;
                // a no-op if the record vanished (stopped) between get and touch.
                if let Some(dir) = watches_dir() {
                    touch_in(&dir, id, generation, now_ms(), probed.borrow().as_ref(), progress);
                }
                std::thread::sleep(std::time::Duration::from_millis(ms));
            }
        }
    }
}

/// Stamp `last_poll_at` to mark the timer alive, and record what the poll saw.
/// Only writes when the record is present and at the expected generation — a
/// stale or stopped timer must not resurrect a heartbeat.
fn touch_in(
    dir: &Path,
    id: &str,
    generation: u64,
    now: u64,
    outcome: Option<&crate::process_util::GateOutcome>,
    progress: Option<String>,
) {
    with_store_lock(dir, || touch_locked(dir, id, generation, now, outcome, progress))
}

fn touch_locked(
    dir: &Path,
    id: &str,
    generation: u64,
    now: u64,
    outcome: Option<&crate::process_util::GateOutcome>,
    progress: Option<String>,
) {
    if let Some(mut rec) = get_in(dir, id) {
        if rec.generation == generation {
            rec.last_poll_at = now;
            record_progress(&mut rec, progress, now);
            // Each heartbeat is one condition poll that didn't fire; count it so the
            // session card can show how many times the watch has checked.
            rec.poll_count += 1;
            if let Some(out) = outcome {
                rec.last_exit = out.exit_code;
                rec.last_stderr = out.stderr.clone();
                // A streak, not a total: a gate that broke once (transient
                // network, a binary mid-reinstall) and recovered is not the
                // thing worth flagging — one that has *only ever* been broken is.
                rec.structural_fail_streak = if out.is_structural_failure() {
                    rec.structural_fail_streak + 1
                } else {
                    0
                };
            }
            if let Err(e) = write_record(dir, &rec) {
                crate::log_debug(&format!("watch {id}: heartbeat write failed: {e}"));
            }
        }
    }
}

/// A watch whose timer hasn't polled in this long is treated as stranded — the
/// detached timer process died (reboot, `kill -9`) and nothing is watching.
/// Comfortably larger than [`POLL_CAP_MS`] so a timer merely mid-nap is never
/// mistaken for dead.
const STRANDED_GRACE_MS: u64 = 3 * POLL_CAP_MS;

/// Re-arm timers for watches left stranded (their detached timer died). Cheap and
/// idempotent — safe to call from any periodic hook. Bumps `generation` so any
/// still-alive old timer exits on its next wake and exactly one timer drives.
/// Returns the ids it re-armed. A stranded watch already past its deadline is
/// re-armed too; the fresh timer fires its timeout resume on the first tick.
pub fn reconcile() -> Vec<String> {
    let Some(dir) = watches_dir() else {
        return Vec::new();
    };
    let fleet = match crate::hooks::resolve_fleet_binary() {
        Some(f) => f,
        None => return Vec::new(),
    };
    reconcile_in(&dir, now_ms(), &mut |rec| {
        let _ = arm_timer_with(&fleet, rec);
    })
}

fn reconcile_in(dir: &Path, now: u64, arm: &mut dyn FnMut(&WatchRecord)) -> Vec<String> {
    let mut rearmed = Vec::new();
    for mut rec in list_in(dir) {
        if now.saturating_sub(rec.last_poll_at) <= STRANDED_GRACE_MS {
            continue; // a live timer polled recently
        }
        // Stranded: bump the generation (retiring any zombie timer) and re-arm.
        rec.generation += 1;
        rec.last_poll_at = now; // the fresh timer will heartbeat from here
        if write_record(dir, &rec).is_ok() {
            arm(&rec);
            rearmed.push(rec.id.clone());
        }
    }
    rearmed
}

/// Spawn a detached timer process (`fleet watch fire <id> <gen>`) that polls the
/// condition and fires it. Detached into its own session (`setsid`) so quitting
/// the desktop app / `fleet serve` does not take the timer down — same contract
/// as the loop timer and handoff relay. Used by `fleet watch create` and the
/// reconcile sweep.
pub fn arm_timer(rec: &WatchRecord) -> Result<u32, String> {
    let fleet = crate::hooks::resolve_fleet_binary()
        .ok_or("cannot find fleet binary to arm watch timer")?;
    arm_timer_with(&fleet, rec)
}

fn arm_timer_with(fleet_bin: &str, rec: &WatchRecord) -> Result<u32, String> {
    // process_util::command: no conhost flash on Windows. There is no setsid
    // equivalent there — a Windows child is not killed with its parent by
    // default (no job object is attached), so the detach contract holds
    // without extra flags.
    let mut cmd = crate::process_util::command(fleet_bin);
    cmd.env("PATH", crate::session_launch::timer_path());
    cmd.arg("watch")
        .arg("fire")
        .arg(&rec.id)
        .arg(rec.generation.to_string())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn watch timer: {e}"))?;
    let pid = child.id();
    // Reap the direct child handle; the timer keeps running detached.
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(pid)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    /// The timer process holds the drive lease of the resume it fires, and the
    /// resume's reaper thread releases it. Before the fix the timer exited right
    /// after the spawn, so the lease outlived the turn and refused the next
    /// watch / queued message for the rest of the spawn grace (2026-10-26,
    /// session 5c9b9a59). The timer now waits for the turn: once the wait
    /// returns, the session must be free for the next driver.
    #[test]
    fn timer_wait_outlasts_the_resumed_turn_and_frees_its_lease() {
        use crate::session_driver::{acquire, Driver};
        let _home = crate::paths::fleet_home_guard_with(|| {
            let d = std::env::temp_dir()
                .join(format!("fleet-watch-lease-{}-{}", std::process::id(), uuid::Uuid::new_v4()));
            let _ = std::fs::create_dir_all(&d);
            d
        });
        let sid = "sess-lease-wait";
        let (turn_done, turn_ended) = std::sync::mpsc::channel::<()>();
        // What `resume_session` builds: the lease rides inside the exit callback.
        let lease = acquire(sid, Driver::continue_("watch"), None).expect("first resume granted");
        let done = turn_done.clone();
        let on_exit: Box<dyn FnOnce(bool) + Send> = Box::new(move |_| {
            drop(lease);
            let _ = done.send(());
        });
        drop(turn_done);
        // The reaper: the turn runs for a while, then the process exits.
        let reaper = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            on_exit(true);
        });
        assert!(
            acquire(sid, Driver::answer("pending_message"), None).is_err(),
            "while the turn runs, the session is taken"
        );
        let started = std::time::Instant::now();
        wait_for_resumed_turn(&turn_ended, "w-lease");
        assert!(started.elapsed() >= std::time::Duration::from_millis(200), "waited for the turn");
        reaper.join().unwrap();
        drop(acquire(sid, Driver::answer("pending_message"), None).expect("lease released at turn end"));
    }

    /// A refused or failed resume drops its `on_exit` unrun; the timer must not
    /// wait on a turn that never started.
    #[test]
    fn timer_wait_returns_at_once_when_nothing_was_resumed() {
        let (turn_done, turn_ended) = std::sync::mpsc::channel::<()>();
        let done = turn_done.clone();
        let on_exit: Box<dyn FnOnce(bool) + Send> = Box::new(move |_| {
            let _ = done.send(());
        });
        drop(turn_done);
        drop(on_exit);
        let started = std::time::Instant::now();
        wait_for_resumed_turn(&turn_ended, "w-none");
        assert!(started.elapsed() < std::time::Duration::from_secs(1));
    }

    fn dir() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    /// The timer exits only on `Ok(None)`; a record that is on disk but
    /// unreadable right now must come back as `Err` so the timer retries.
    #[test]
    fn read_in_tells_missing_apart_from_unreadable() {
        let d = dir();
        assert_eq!(read_in(d.path(), "w1"), Ok(None));
        fs::write(record_path(d.path(), "w1"), "{ torn").unwrap();
        assert!(read_in(d.path(), "w1").is_err());
        assert!(get_in(d.path(), "w1").is_none());
    }

    /// The plan gate's watch exit: an armed `until` watch owned by the session
    /// counts, someone else's or an expired one does not.
    #[test]
    fn live_watch_counts_only_for_its_owner_and_until_deadline() {
        let d = dir();
        let rec = make(d.path(), "w1", 1_000);
        assert!(session_has_live_watch_in(d.path(), "sess-1", 2_000));
        assert!(!session_has_live_watch_in(d.path(), "sess-2", 2_000));
        assert!(!session_has_live_watch_in(d.path(), "", 2_000));
        assert!(
            !session_has_live_watch_in(d.path(), "sess-1", rec.deadline_at),
            "past the deadline the watch no longer resumes anyone"
        );
    }

    /// A `sessions` watch (waiting on spawned sub-tasks) is the coordinator's
    /// usual exit and must count just like an `until` watch.
    #[test]
    fn live_watch_counts_a_sessions_watch() {
        let d = dir();
        let rec = insert_in(
            d.path(),
            "coord",
            "/ws",
            "",
            vec![WatchTarget::new("child-1", 1_000)],
            WaitMode::All,
            None,
            Some("sub-tasks"),
            30,
            DEFAULT_TIMEOUT_SECS,
            None,
            None,
            None,
            "w2",
            1_000,
        )
        .unwrap();
        write_record(d.path(), &rec).unwrap();
        assert!(session_has_live_watch_in(d.path(), "coord", 2_000));
        assert!(!session_has_live_watch_in(d.path(), "child-1", 2_000));
    }

    fn make(d: &Path, id: &str, now: u64) -> WatchRecord {
        create_in(
            d,
            "sess-1",
            "/ws",
            "gh run view 123 --json status -q .status | grep -qx completed",
            Some("gh run view 123 --json conclusion -q .conclusion"),
            Some("CI run 123"),
            30,
            DEFAULT_TIMEOUT_SECS,
            None,
            None,
            None,
            id,
            now,
        )
        .unwrap()
    }

    /// A watch names the session it reanimates, so a session that hands its
    /// baton off and leaves its watch behind gets resurrected by its own timer
    /// — concurrently with the successor working the same tree. The baton must
    /// carry the wait: after a transfer the fire wakes the successor, on the
    /// successor's launch knobs, and the predecessor owns nothing.
    #[test]
    fn transfer_moves_watches_to_the_successor_with_its_launch_knobs() {
        let d = dir();
        make(d.path(), "w1", 1_000);
        make(d.path(), "w2", 1_100);
        create_in(
            d.path(),
            "other-session",
            "/ws",
            "true",
            None,
            None,
            30,
            DEFAULT_TIMEOUT_SECS,
            None,
            None,
            None,
            "w3",
            1_200,
        )
        .unwrap();

        let moved = transfer_session_in(
            d.path(),
            "sess-1",
            "sess-2",
            Some("claude-opus-5"),
            Some("high"),
            Some("claude-code"),
        );

        assert_eq!(moved.len(), 2, "both of sess-1's watches move");
        assert!(
            for_session_in(d.path(), "sess-1").is_empty(),
            "the retired session owns no watch any more — nothing can resurrect it"
        );
        let now_owned = for_session_in(d.path(), "sess-2");
        assert_eq!(now_owned.len(), 2);
        for rec in &now_owned {
            assert_eq!(rec.model.as_deref(), Some("claude-opus-5"));
            assert_eq!(rec.effort.as_deref(), Some("high"));
            assert_eq!(rec.agent_source.as_deref(), Some("claude-code"));
        }
        assert_eq!(
            for_session_in(d.path(), "other-session").len(),
            1,
            "an unrelated session's watch is untouched"
        );
    }

    /// The transfer preserves the wait itself — condition, capture, note and
    /// deadline are what the successor inherits. Re-deriving any of them (say,
    /// restarting the deadline clock) would silently extend a wait the
    /// predecessor had already half-spent.
    #[test]
    fn transfer_preserves_the_condition_and_deadline() {
        let d = dir();
        let before = make(d.path(), "w1", 1_000);

        let moved = transfer_session_in(d.path(), "sess-1", "sess-2", None, None, None);

        let after = &moved[0];
        assert_eq!(after.id, before.id);
        assert_eq!(after.until_cmd, before.until_cmd);
        assert_eq!(after.capture_cmd, before.capture_cmd);
        assert_eq!(after.note, before.note);
        assert_eq!(after.deadline_at, before.deadline_at);
        assert_eq!(after.generation, before.generation);
        assert_eq!(
            get_in(d.path(), "w1").unwrap(),
            *after,
            "persisted, not just returned"
        );
    }

    /// Relaying to yourself (or to a blank id) must not rewrite records — a
    /// no-op transfer is the one case where "move everything" would instead
    /// point live watches at nothing.
    #[test]
    fn transfer_to_self_or_blank_is_a_noop() {
        let d = dir();
        make(d.path(), "w1", 1_000);
        assert!(transfer_session_in(d.path(), "sess-1", "sess-1", None, None, None).is_empty());
        assert!(transfer_session_in(d.path(), "sess-1", "  ", None, None, None).is_empty());
        assert_eq!(for_session_in(d.path(), "sess-1").len(), 1);
    }

    #[test]
    fn parses_durations() {
        assert_eq!(parse_duration_secs("30").unwrap(), 30);
        assert_eq!(parse_duration_secs("90s").unwrap(), 90);
        assert_eq!(parse_duration_secs("5m").unwrap(), 300);
        assert_eq!(parse_duration_secs("2h").unwrap(), 7200);
        assert_eq!(parse_duration_secs("1d").unwrap(), 86400);
        assert_eq!(parse_duration_secs(" 15min ").unwrap(), 900);
    }

    #[test]
    fn rejects_garbage_durations() {
        assert!(parse_duration_secs("5x")
            .unwrap_err()
            .contains("unknown duration unit"));
        assert!(parse_duration_secs("abc").is_err());
        assert!(parse_duration_secs("").is_err());
    }

    /// Poll floors at the minimum; a 1s poll is a busy-loop.
    #[test]
    fn poll_clamps_to_the_floor() {
        assert_eq!(parse_poll("1s").unwrap(), MIN_POLL_SECS);
        assert_eq!(parse_poll("30s").unwrap(), 30);
    }

    /// Timeout ceilings at the max and refuses zero.
    #[test]
    fn timeout_clamps_and_refuses_zero() {
        assert_eq!(parse_timeout("30d").unwrap(), MAX_TIMEOUT_SECS);
        assert_eq!(parse_timeout("1h").unwrap(), 3600);
        assert!(parse_timeout("0")
            .unwrap_err()
            .contains("greater than zero"));
    }

    #[test]
    fn create_sets_deadline_and_defaults() {
        let d = dir();
        let rec = make(d.path(), "w1", 1_000_000);
        assert_eq!(rec.deadline_at, 1_000_000 + DEFAULT_TIMEOUT_SECS * 1000);
        assert_eq!(rec.generation, 0);
        assert_eq!(rec.session_id, "sess-1");
        assert!(rec.is_live(1_000_000));
        assert!(!rec.is_expired(1_000_000));
        assert!(rec.is_expired(rec.deadline_at));
    }

    #[test]
    fn create_rejects_empty_session_and_until() {
        let d = dir();
        assert!(create_in(
            d.path(),
            "  ",
            "/ws",
            "true",
            None,
            None,
            30,
            60,
            None,
            None,
            None,
            "x",
            1
        )
        .unwrap_err()
        .contains("session id is required"));
        assert!(create_in(
            d.path(),
            "s",
            "/ws",
            "  ",
            None,
            None,
            30,
            60,
            None,
            None,
            None,
            "x",
            1
        )
        .unwrap_err()
        .contains("--until command is required"));
        assert!(create_in(
            d.path(),
            "s",
            "/ws",
            "true",
            None,
            None,
            30,
            0,
            None,
            None,
            None,
            "x",
            1
        )
        .unwrap_err()
        .contains("timeout must be greater than zero"));
    }

    /// A dsh session's watch must persist `agent_source: "dsh"`, because the
    /// fire path routes the resume through it (`spawn_resume` defaults to
    /// claude). A dsh session id handed to `claude --resume` resumes nothing —
    /// which is exactly what happened while the registering CLI could only read
    /// the source off `FLEET_AGENT_SOURCE`, an env no dsh session carries.
    #[test]
    fn dsh_source_survives_the_round_trip_to_disk() {
        let d = dir();
        let rec = create_in(
            d.path(),
            "dsh-uuid-1",
            "/repo",
            "true",
            None,
            None,
            30,
            60,
            Some("openrouter/anthropic/claude-opus-5"),
            None,
            Some("dsh"),
            "w-dsh",
            1_000_000,
        )
        .unwrap();
        assert_eq!(rec.agent_source.as_deref(), Some("dsh"));
        let reread = get_in(d.path(), "w-dsh").expect("record on disk");
        assert_eq!(reread.agent_source.as_deref(), Some("dsh"));
        assert_eq!(reread.session_id, "dsh-uuid-1");
        assert_eq!(
            reread.model.as_deref(),
            Some("openrouter/anthropic/claude-opus-5")
        );
    }

    #[test]
    fn create_clamps_poll_and_timeout() {
        let d = dir();
        let rec = create_in(
            d.path(),
            "s",
            "/ws",
            "true",
            None,
            None,
            1,
            MAX_TIMEOUT_SECS + 999,
            None,
            None,
            None,
            "w",
            0,
        )
        .unwrap();
        assert_eq!(rec.poll_secs, MIN_POLL_SECS, "sub-floor poll clamps up");
        assert_eq!(
            rec.deadline_at,
            MAX_TIMEOUT_SECS * 1000,
            "over-ceiling timeout clamps down"
        );
    }

    #[test]
    fn roundtrip_list_get_stop() {
        let d = dir();
        // w1 has the later deadline, w2 the earlier — list sorts by deadline
        create_in(
            d.path(),
            "s",
            "/ws",
            "true",
            None,
            None,
            30,
            7200,
            None,
            None,
            None,
            "w1",
            1_000,
        )
        .unwrap();
        create_in(
            d.path(),
            "s",
            "/ws",
            "true",
            None,
            None,
            30,
            60,
            None,
            None,
            None,
            "w2",
            1_000,
        )
        .unwrap();
        let all = list_in(d.path());
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].id, "w2", "earliest deadline first");

        // camelCase on the wire, like every other Fleet record
        let raw = fs::read_to_string(record_path(d.path(), "w1")).unwrap();
        assert!(raw.contains("\"sessionId\""));
        assert!(raw.contains("\"untilCmd\""));
        assert!(raw.contains("\"deadlineAt\""));

        assert!(stop_in(d.path(), "w1"));
        assert!(get_in(d.path(), "w1").is_none());
        assert_eq!(list_in(d.path()).len(), 1);
        // idempotent
        assert!(!stop_in(d.path(), "w1"));
    }

    /// The whole point of the one-shot claim: firing removes the record so a
    /// second timer racing the same condition resumes nothing.
    #[test]
    fn claim_removes_the_record_and_a_second_claim_is_gone() {
        let d = dir();
        make(d.path(), "w1", 0);
        let claimed = claim_fire_in(d.path(), "w1", 0).unwrap();
        assert_eq!(claimed.session_id, "sess-1");
        assert!(get_in(d.path(), "w1").is_none(), "fire retires the record");
        // second timer, same generation, finds it gone
        assert_eq!(
            claim_fire_in(d.path(), "w1", 0).unwrap_err(),
            ClaimError::Gone
        );
    }

    /// A timer re-armed by reconcile bumps generation; the old timer holding the
    /// stale generation must refuse to fire.
    #[test]
    fn a_stale_generation_is_refused() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 0);
        rec.generation = 2;
        write_record(d.path(), &rec).unwrap();
        let err = claim_fire_in(d.path(), "w1", 1).unwrap_err();
        assert_eq!(
            err,
            ClaimError::StaleGeneration {
                expected: 1,
                found: 2
            }
        );
        // and the record is untouched — the live timer can still fire it
        assert!(get_in(d.path(), "w1").is_some());
    }

    /// `fleet watch stop` deletes the record; a timer napping on it must find it
    /// gone and not resume anything.
    #[test]
    fn a_stopped_watch_cannot_be_claimed() {
        let d = dir();
        make(d.path(), "w1", 0);
        stop_in(d.path(), "w1");
        assert_eq!(
            claim_fire_in(d.path(), "w1", 0).unwrap_err(),
            ClaimError::Gone
        );
    }

    #[test]
    fn optional_fields_survive_the_roundtrip() {
        let d = dir();
        let rec = create_in(
            d.path(),
            "s",
            "/ws",
            "true",
            Some("echo done"),
            Some("waiting on X"),
            30,
            60,
            Some("claude-fable-5"),
            Some("high"),
            Some("codex"),
            "w1",
            0,
        )
        .unwrap();
        assert_eq!(rec.capture_cmd.as_deref(), Some("echo done"));
        assert_eq!(rec.note.as_deref(), Some("waiting on X"));
        assert_eq!(rec.model.as_deref(), Some("claude-fable-5"));
        assert_eq!(rec.effort.as_deref(), Some("high"));
        assert_eq!(rec.agent_source.as_deref(), Some("codex"));
        let back = get_in(d.path(), "w1").unwrap();
        assert_eq!(back, rec);

        // blank optionals normalize to None
        let rec2 = create_in(
            d.path(),
            "s",
            "/ws",
            "true",
            Some("  "),
            Some(""),
            30,
            60,
            Some(" "),
            Some(""),
            Some("  "),
            "w2",
            0,
        )
        .unwrap();
        assert_eq!(rec2.capture_cmd, None);
        assert_eq!(rec2.note, None);
        assert_eq!(rec2.model, None);
        assert_eq!(rec2.effort, None);
        assert_eq!(rec2.agent_source, None);
    }

    // ── P2: timer decision + fire ──────────────────────────────────────────────

    /// A timer holding a stale generation (reconcile re-armed under a newer one)
    /// exits without polling or firing.
    #[test]
    fn decide_exits_on_stale_generation() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 0);
        rec.generation = 3;
        let step = decide(&rec, 2, 1_000, || panic!("must not poll a stale timer"));
        assert_eq!(step, TimerStep::Exit);
    }

    /// Past the deadline ⇒ fire a timeout resume, and the condition is never even
    /// polled (the wait is over regardless).
    #[test]
    fn decide_fires_timeout_past_deadline() {
        let d = dir();
        let rec = make(d.path(), "w1", 0); // deadline_at = DEFAULT_TIMEOUT_SECS*1000
        let step = decide(&rec, 0, rec.deadline_at + 1, || {
            panic!("must not poll after deadline")
        });
        assert_eq!(step, TimerStep::Fire { timed_out: true });
    }

    /// Condition met before the deadline ⇒ fire a normal resume.
    #[test]
    fn decide_fires_when_condition_met() {
        let d = dir();
        let rec = make(d.path(), "w1", 0);
        let step = decide(&rec, 0, 1_000, || true);
        assert_eq!(step, TimerStep::Fire { timed_out: false });
    }

    /// Not met, well before the deadline ⇒ nap one poll interval, capped at the
    /// poll cap.
    #[test]
    fn decide_naps_one_poll_interval() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 0);
        rec.poll_secs = 10; // 10_000ms < POLL_CAP_MS
        let step = decide(&rec, 0, 1_000, || false);
        assert_eq!(step, TimerStep::Nap { ms: 10_000 });

        rec.poll_secs = 600; // 600_000ms — capped to POLL_CAP_MS
        let step = decide(&rec, 0, 1_000, || false);
        assert_eq!(step, TimerStep::Nap { ms: POLL_CAP_MS });
    }

    /// Near the deadline, the nap shrinks so the timeout fire is not one poll-cap
    /// late.
    #[test]
    fn decide_nap_never_overshoots_the_deadline() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 0);
        rec.poll_secs = 30;
        // 3s before the deadline: nap 3s, not 30s.
        let step = decide(&rec, 0, rec.deadline_at - 3_000, || false);
        assert_eq!(step, TimerStep::Nap { ms: 3_000 });
    }

    #[test]
    fn resume_prompt_condition_vs_timeout_and_footer() {
        let d = dir();
        let rec = make(d.path(), "w1", 0); // note = "CI run 123"
        let hit = compose_resume_prompt(&rec, "conclusion=success", false);
        assert!(hit.contains("触发了"));
        assert!(hit.contains("CI run 123"));
        assert!(hit.contains("conclusion=success"));
        assert!(hit.contains("不是用户消息"));

        let out = compose_resume_prompt(&rec, "", true);
        assert!(out.contains("已超时"));
        assert!(!out.contains("conclusion"));
        assert!(out.contains("不是用户消息"));
    }

    use std::cell::RefCell;

    /// Stand-in for `interrupt_if_live` in tests that don't care about the
    /// liveness gate: the session is dead, so nothing is interrupted.
    fn dead(_session_id: &str) -> bool {
        false
    }

    /// A watch with `expect_by` set, written to disk — `create_in` has no
    /// parameter for it (only `create` does, after validating it).
    fn make_expecting(d: &Path, id: &str, now: u64, expect_by: u64) -> WatchRecord {
        let mut rec = make(d, id, now);
        rec.expect_by = Some(expect_by);
        write_record(d, &rec).unwrap();
        rec
    }

    #[test]
    fn decide_checks_in_once_past_expect_by_and_never_before() {
        let d = dir();
        let rec = make_expecting(d.path(), "w1", 0, 60_000);
        // Before expect_by: an ordinary nap, cut short so the check-in lands on time.
        assert_eq!(
            decide(&rec, 0, 50_000, || false),
            TimerStep::Nap { ms: 10_000 }
        );
        // Past it and still unmet: check in.
        assert_eq!(decide(&rec, 0, 60_000, || false), TimerStep::CheckIn);
        // A met condition still wins over the check-in.
        assert_eq!(
            decide(&rec, 0, 60_000, || true),
            TimerStep::Fire { timed_out: false }
        );
        // Once delivered, never again.
        let mut done = rec.clone();
        done.checked_in = true;
        assert_eq!(
            decide(&done, 0, 70_000, || false),
            TimerStep::Nap { ms: 30_000 }
        );
        // No expect_by: never checks in.
        let plain = make(d.path(), "w2", 0);
        assert_eq!(
            decide(&plain, 0, 7_000_000, || false),
            TimerStep::Nap { ms: 30_000 }
        );
    }

    /// The check-in resumes once with the evidence, keeps the watch alive, and a
    /// second attempt (a re-armed timer) resumes nothing.
    #[test]
    fn check_in_resumes_once_and_keeps_the_watch() {
        let d = dir();
        let mut rec = make_expecting(d.path(), "w1", 0, 60_000);
        rec.poll_count = 42;
        rec.last_exit = Some(1);
        write_record(d.path(), &rec).unwrap();
        let seen: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let resume = |_r: &WatchRecord, prompt: &str| {
            seen.borrow_mut().push(prompt.to_string());
            Ok(())
        };
        assert_eq!(check_in_in(d.path(), "w1", 0, &dead, &resume), Ok(true));
        let after = get_in(d.path(), "w1").expect("check-in must not retire the watch");
        assert!(after.checked_in);
        assert_eq!(check_in_in(d.path(), "w1", 0, &dead, &resume), Ok(false));

        let seen = seen.into_inner();
        assert_eq!(seen.len(), 1, "checked in exactly once");
        let p = &seen[0];
        assert!(p.contains("已过你预期条件成立的时间"));
        assert!(p.contains("没有**取消"));
        assert!(p.contains(&rec.until_cmd), "carries the until command");
        assert!(p.contains("已轮询 42 次，最后一次 exit 1"));
        assert!(p.contains("CI run 123"), "carries the note");
        assert!(p.contains("手跑一遍 until"));
    }

    #[test]
    fn check_in_refuses_a_stale_timer() {
        let d = dir();
        make_expecting(d.path(), "w1", 0, 60_000);
        let resume = |_r: &WatchRecord, _p: &str| -> Result<(), String> {
            panic!("a stale timer must not resume")
        };
        assert!(matches!(
            check_in_in(d.path(), "w1", 3, &dead, &resume),
            Err(ClaimError::StaleGeneration { .. })
        ));
    }

    #[test]
    fn check_in_flag_survives_a_round_trip_and_old_records_parse() {
        let d = dir();
        let mut rec = make_expecting(d.path(), "w1", 0, 60_000);
        rec.checked_in = true;
        write_record(d.path(), &rec).unwrap();
        assert_eq!(get_in(d.path(), "w1").unwrap(), rec);
        // A record written before these fields existed still loads, with no check-in.
        let old = r#"{"id":"w9","sessionId":"s","workspacePath":"/ws","untilCmd":"false",
            "pollSecs":30,"deadlineAt":10,"generation":0,"created":0}"#;
        let parsed: WatchRecord = serde_json::from_str(old).unwrap();
        assert_eq!(parsed.expect_by, None);
        assert!(!parsed.checked_in);
    }

    #[test]
    fn parse_expect_by_takes_durations_and_local_times() {
        let now = 1_790_000_000_000;
        assert_eq!(parse_expect_by("8h", now), Ok(now + 8 * 3600 * 1000));
        assert_eq!(parse_expect_by("90m", now), Ok(now + 90 * 60 * 1000));
        // A bare time-of-day is always in the future (today or tomorrow).
        let t = parse_expect_by("14:30", now).unwrap();
        assert!(t > now && t <= now + 24 * 3600 * 1000);
        assert!(parse_expect_by("2000-01-01 00:00", now).is_err(), "past time");
        assert!(parse_expect_by("0s", now).is_err());
        assert!(parse_expect_by("soon", now).is_err());
        assert!(parse_expect_by("", now).is_err());
    }

    #[test]
    fn expect_by_must_fall_before_the_deadline() {
        let now = 1_000_000;
        assert!(check_expect_by(None, now, 3600).is_ok());
        assert!(check_expect_by(Some(now + 60_000), now, 3600).is_ok());
        assert!(check_expect_by(Some(now), now, 3600).is_err());
        assert!(check_expect_by(Some(now + 3600 * 1000), now, 3600).is_err());
    }

    /// A fire claims the slot, composes the prompt, and resumes exactly once; the
    /// record is retired so a racing second fire resumes nothing.
    #[test]
    fn fire_claims_captures_and_resumes_once() {
        let d = dir();
        make(d.path(), "w1", 0);
        let seen: RefCell<Vec<(String, String)>> = RefCell::new(Vec::new());
        let capture = |_r: &WatchRecord| "conclusion=success".to_string();
        let resume = |r: &WatchRecord, prompt: &str| {
            seen.borrow_mut()
                .push((r.session_id.clone(), prompt.to_string()));
            Ok(())
        };
        let claimed = fire_in(d.path(), "w1", 0, false, &capture, &dead, &resume).unwrap();
        assert_eq!(claimed.session_id, "sess-1");
        assert!(get_in(d.path(), "w1").is_none(), "fire retires the record");

        let seen = seen.into_inner();
        assert_eq!(seen.len(), 1, "resumed exactly once");
        assert_eq!(seen[0].0, "sess-1");
        assert!(
            seen[0].1.contains("conclusion=success"),
            "event text carried into prompt"
        );
        assert!(seen[0].1.contains("触发了"));

        // a racing second fire finds the record gone and resumes nothing
        let err = fire_in(d.path(), "w1", 0, false, &capture, &dead, &|_, _| {
            panic!("must not resume after the record is consumed")
        })
        .unwrap_err();
        assert_eq!(err, ClaimError::Gone);
    }

    /// A timeout fire skips the capture command (there is no event to report) and
    /// still resumes with the timeout wording.
    #[test]
    fn timeout_fire_skips_capture() {
        let d = dir();
        make(d.path(), "w1", 0);
        let captured = RefCell::new(false);
        let capture = |_r: &WatchRecord| {
            *captured.borrow_mut() = true;
            "should-not-run".to_string()
        };
        let last = RefCell::new(String::new());
        let resume = |_r: &WatchRecord, prompt: &str| {
            *last.borrow_mut() = prompt.to_string();
            Ok(())
        };
        fire_in(d.path(), "w1", 0, true, &capture, &dead, &resume).unwrap();
        assert!(
            !*captured.borrow(),
            "timeout fire must not run the capture command"
        );
        assert!(last.borrow().contains("已超时"));
        assert!(!last.borrow().contains("should-not-run"));
    }

    /// A watch whose session is still live when the condition fires must SIGINT
    /// that turn *before* resuming — two `claude` processes on one transcript is
    /// how the "decision card stuck unanswered + duplicate card" corruption
    /// happened (a `fleet watch` resumed a session still blocked on an
    /// AskUserQuestion). The interrupt must land before the resume, not after.
    #[test]
    fn fire_interrupts_live_session_before_resume() {
        let d = dir();
        make(d.path(), "w1", 0);
        // Ordered log of side effects so we can assert interrupt-then-resume.
        let events: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let capture = |_r: &WatchRecord| String::new();
        let interrupt = |sid: &str| {
            events.borrow_mut().push(format!("interrupt:{sid}"));
            true // the session was live and we stopped it
        };
        let resume = |r: &WatchRecord, _p: &str| {
            events.borrow_mut().push(format!("resume:{}", r.session_id));
            Ok(())
        };
        fire_in(d.path(), "w1", 0, false, &capture, &interrupt, &resume).unwrap();
        assert_eq!(
            events.into_inner(),
            vec!["interrupt:sess-1".to_string(), "resume:sess-1".to_string()],
            "a live session must be interrupted before the resume, not left to run concurrently",
        );
    }

    /// A live turn that is still working gets the event through its message
    /// queue: no interrupt, no second resume, and the watch still counts as
    /// fired (the record is claimed).
    #[test]
    fn fire_defers_to_a_working_turn_without_interrupting() {
        let d = dir();
        make(d.path(), "w1", 0);
        let events: RefCell<Vec<String>> = RefCell::new(Vec::new());
        let capture = |_r: &WatchRecord| String::new();
        let defer = |r: &WatchRecord, p: &str| {
            events.borrow_mut().push(format!("queue:{}:{}", r.session_id, !p.is_empty()));
            Some(Ok("Queued".to_string()))
        };
        let interrupt = |sid: &str| {
            events.borrow_mut().push(format!("interrupt:{sid}"));
            true
        };
        let resume = |r: &WatchRecord, _p: &str| {
            events.borrow_mut().push(format!("resume:{}", r.session_id));
            Ok(())
        };
        fire_in_with_defer(d.path(), "w1", 0, false, &capture, &defer, &interrupt, &resume).unwrap();
        assert_eq!(events.into_inner(), vec!["queue:sess-1:true".to_string()]);
        assert!(
            claim_fire_in(d.path(), "w1", 0).is_err(),
            "the fire still consumed the record"
        );
    }

    /// The common case: the session already died, so nothing is interrupted and
    /// the resume proceeds exactly as before.
    #[test]
    fn fire_skips_interrupt_when_session_dead() {
        let d = dir();
        make(d.path(), "w1", 0);
        let interrupted = RefCell::new(false);
        let resumed = RefCell::new(false);
        let capture = |_r: &WatchRecord| String::new();
        let interrupt = |_sid: &str| {
            *interrupted.borrow_mut() = true;
            false
        };
        let resume = |_r: &WatchRecord, _p: &str| {
            *resumed.borrow_mut() = true;
            Ok(())
        };
        fire_in(d.path(), "w1", 0, false, &capture, &interrupt, &resume).unwrap();
        // `interrupt_if_live` is still *consulted* (it is what reports liveness),
        // but it reports dead, so no SIGINT and a normal resume.
        assert!(*resumed.borrow(), "a dead session still gets resumed");
    }

    /// A resume failure is swallowed: the record is already consumed, so the fire
    /// still returns Ok (re-arming would risk a double-resume).
    #[test]
    fn resume_failure_is_swallowed() {
        let d = dir();
        make(d.path(), "w1", 0);
        let capture = |_r: &WatchRecord| String::new();
        let resume = |_r: &WatchRecord, _p: &str| Err("claude --resume boom".to_string());
        let claimed = fire_in(d.path(), "w1", 0, false, &capture, &dead, &resume);
        assert!(claimed.is_ok(), "fire returns Ok even when resume fails");
        assert!(get_in(d.path(), "w1").is_none(), "record still retired");
    }

    /// A stale timer that reaches fire (e.g. deadline hit while superseded) claims
    /// nothing — the winner already holds the live generation.
    #[test]
    fn fire_with_stale_generation_is_refused() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 0);
        rec.generation = 5;
        write_record(d.path(), &rec).unwrap();
        let err = fire_in(
            d.path(),
            "w1",
            4,
            false,
            &|_r| String::new(),
            &dead,
            &|_r, _p| panic!("stale timer must not resume"),
        )
        .unwrap_err();
        assert_eq!(
            err,
            ClaimError::StaleGeneration {
                expected: 4,
                found: 5
            }
        );
        assert!(
            get_in(d.path(), "w1").is_some(),
            "record untouched for the live timer"
        );
    }

    // ── P3: heartbeat + reconcile ──────────────────────────────────────────────

    /// The core of the registration gate: a command the shell cannot run is
    /// rejected outright. Before this, `watch --until 'ghh run view 1'` armed a
    /// timer that polled 127 for two hours and then reported "condition not met",
    /// which reads as "the CI job is slow" rather than "you typed the binary wrong".
    #[test]
    fn preflight_rejects_a_command_that_cannot_run() {
        let err = preflight("fleet-no-such-binary-xyz --json").unwrap_err();
        assert!(err.contains("跑不起来"), "{err}");
        assert!(
            err.contains("fleet-no-such-binary-xyz"),
            "the command is quoted back: {err}"
        );
    }

    #[test]
    fn preflight_allows_unmet_and_already_met_but_flags_the_latter() {
        let unmet = preflight("exit 1").expect("a plain unmet gate is the normal case");
        assert!(!unmet.met);
        assert_eq!(preflight_note(&unmet), "", "no words for the expected case");

        let already = preflight("exit 0").expect("already-true is legal, just suspicious");
        assert!(already.met);
        assert!(preflight_note(&already).contains("现在就成立"));
    }

    /// A gate that merely fails (exit 1) must reset the streak: the flag is for
    /// "this has never worked", not "this hiccuped once".
    #[test]
    fn touch_tracks_structural_failures_as_a_streak() {
        let d = dir();
        make(d.path(), "w1", 1_000);
        let broken = crate::process_util::GateOutcome {
            met: false,
            exit_code: Some(127),
            stderr: "sh: gh: command not found".into(),
            timed_out: false,
        };
        let unmet = crate::process_util::GateOutcome {
            met: false,
            exit_code: Some(1),
            stderr: String::new(),
            timed_out: false,
        };
        touch_in(d.path(), "w1", 0, 10_000, Some(&broken), None);
        touch_in(d.path(), "w1", 0, 20_000, Some(&broken), None);
        let rec = get_in(d.path(), "w1").unwrap();
        assert_eq!(rec.structural_fail_streak, 2);
        assert_eq!(rec.last_exit, Some(127));
        assert_eq!(rec.last_stderr, "sh: gh: command not found");

        touch_in(d.path(), "w1", 0, 30_000, Some(&unmet), None);
        let rec = get_in(d.path(), "w1").unwrap();
        assert_eq!(
            rec.structural_fail_streak, 0,
            "a normal unmet poll clears the flag"
        );
        assert_eq!(rec.last_exit, Some(1));
    }

    /// The timeout resume is the woken agent's only evidence. Handing it the
    /// verdict alone is what made "re-register the same broken command" the
    /// rational next move.
    #[test]
    fn timeout_prompt_carries_the_diagnosis() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 1_000);
        rec.poll_count = 204;
        rec.last_exit = Some(127);
        rec.last_stderr = "sh: gh: command not found".into();
        rec.structural_fail_streak = 204;
        let prompt = compose_resume_prompt(&rec, "", true);
        assert!(
            prompt.contains("gh run view 123"),
            "the until command itself"
        );
        assert!(prompt.contains("204"), "how many polls");
        assert!(prompt.contains("command not found"), "what the shell said");
        assert!(prompt.contains("结构性失败"), "and the verdict on it");

        // A watch that timed out while legitimately waiting says none of that.
        let mut waiting = make(d.path(), "w2", 1_000);
        waiting.poll_count = 204;
        waiting.last_exit = Some(1);
        let prompt = compose_resume_prompt(&waiting, "", true);
        assert!(!prompt.contains("结构性失败"));
    }

    #[test]
    fn touch_updates_heartbeat_only_at_the_right_generation() {
        let d = dir();
        make(d.path(), "w1", 1_000); // last_poll_at = 1_000, gen 0
        touch_in(d.path(), "w1", 0, 50_000, None, None);
        assert_eq!(get_in(d.path(), "w1").unwrap().last_poll_at, 50_000);
        // wrong generation: no update
        touch_in(d.path(), "w1", 9, 90_000, None, None);
        assert_eq!(get_in(d.path(), "w1").unwrap().last_poll_at, 50_000);
        // gone: no panic, no resurrection
        stop_in(d.path(), "w1");
        touch_in(d.path(), "w1", 0, 99_000, None, None);
        assert!(get_in(d.path(), "w1").is_none());
    }

    /// Each poll heartbeat also counts one condition check, so a waiting session's
    /// card can show "checked N times". `decide` runs the probe exactly once per
    /// wake and every not-yet-firing wake ends in `touch_in`, so per-touch counting
    /// is per-probe counting. A wrong-generation touch (a superseded zombie timer)
    /// must not inflate the count, just like it doesn't move the heartbeat.
    #[test]
    fn touch_increments_the_poll_count() {
        let d = dir();
        make(d.path(), "w1", 1_000);
        assert_eq!(
            get_in(d.path(), "w1").unwrap().poll_count,
            0,
            "starts at zero"
        );
        touch_in(d.path(), "w1", 0, 50_000, None, None);
        touch_in(d.path(), "w1", 0, 80_000, None, None);
        touch_in(d.path(), "w1", 0, 110_000, None, None);
        assert_eq!(
            get_in(d.path(), "w1").unwrap().poll_count,
            3,
            "one increment per poll heartbeat"
        );
        // wrong generation: neither the heartbeat nor the count moves
        touch_in(d.path(), "w1", 9, 140_000, None, None);
        assert_eq!(get_in(d.path(), "w1").unwrap().poll_count, 3);
    }

    /// Enrichment joins each active watch onto its registering session and carries
    /// the poll count through into the summary; a session with no watch is left
    /// with an empty list.
    #[test]
    fn enrich_stamps_active_watches_onto_matching_sessions() {
        let d = dir();
        make(d.path(), "w1", 1_000); // session_id = sess-1
        touch_in(d.path(), "w1", 0, 2_000, None, None);
        touch_in(d.path(), "w1", 0, 3_000, None, None); // poll_count = 2
        create_in(
            d.path(),
            "sess-2",
            "/ws",
            "true",
            None,
            Some("other thing"),
            30,
            60,
            None,
            None,
            None,
            "w2",
            1_000,
        )
        .unwrap();

        let mk = |id: &str| {
            let mut s = crate::session::SessionInfo::default();
            s.id = id.to_string();
            s
        };
        let mut sessions = vec![mk("sess-1"), mk("sess-2"), mk("sess-3")];
        enrich_sessions_in(d.path(), &mut sessions);

        assert_eq!(sessions[0].watches.len(), 1);
        assert_eq!(sessions[0].watches[0].id, "w1");
        assert_eq!(
            sessions[0].watches[0].poll_count, 2,
            "poll count flows into the summary"
        );
        assert_eq!(sessions[1].watches.len(), 1);
        assert_eq!(sessions[1].watches[0].note.as_deref(), Some("other thing"));
        assert!(
            sessions[2].watches.is_empty(),
            "a session with no watch is left empty"
        );
    }

    /// The reverse edge: a target watch marks every session it waits on — by
    /// registered id and by chain end, dsh ids matched with or without their
    /// `session-` prefix — and nobody else.
    #[test]
    fn enrich_stamps_waited_by_onto_targets_and_their_chain_ends() {
        let d = dir();
        let mut chained = WatchTarget::new("hop-1", 1_000);
        chained.effective_id = Some("hop-2".into());
        let targets = vec![chained, WatchTarget::new("session-dsh-uuid", 1_000)];
        insert_in(
            d.path(), "waiter", "/ws", "", targets, WaitMode::Any, None, Some("both"), 30, 60,
            None, None, None, "w1", 1_000,
        )
        .unwrap();

        let mk = |id: &str| {
            let mut s = crate::session::SessionInfo::default();
            s.id = id.to_string();
            s
        };
        let mut sessions = vec![mk("hop-1"), mk("hop-2"), mk("dsh-uuid"), mk("waiter"), mk("other")];
        enrich_sessions_in(d.path(), &mut sessions);

        for s in &sessions[..3] {
            assert_eq!(s.waited_by.len(), 1, "{} must be marked", s.id);
            assert_eq!(s.waited_by[0].session_id, "waiter");
            assert_eq!(s.waited_by[0].watch_id, "w1");
            assert_eq!(s.waited_by[0].note.as_deref(), Some("both"));
        }
        assert!(sessions[3].waited_by.is_empty());
        assert_eq!(sessions[3].watches[0].targets.len(), 2);
        assert!(sessions[4].waited_by.is_empty());
    }

    /// The status override: a parked session (`Idle`/`WaitingInput`, no process)
    /// that owns a watch reads as `Watching` instead of as finished work.
    #[test]
    fn enrich_overrides_a_parked_session_to_watching() {
        use crate::session::SessionStatus as St;
        let d = dir();
        make(d.path(), "w1", 1_000); // session_id = sess-1

        let mk = |id: &str, status: St, proc_alive: bool| {
            let mut s = crate::session::SessionInfo::default();
            s.id = id.to_string();
            s.status = status;
            s.proc_alive = proc_alive;
            s
        };
        let mut sessions = vec![
            mk("sess-1", St::Idle, false),
            mk("sess-9", St::Idle, false), // no watch of its own
        ];
        enrich_sessions_in(d.path(), &mut sessions);

        assert_eq!(
            sessions[0].status,
            St::Watching,
            "the waiting one is rescued"
        );
        assert_eq!(
            sessions[1].status,
            St::Idle,
            "a watchless session is untouched"
        );

        // WaitingInput — the window right after the turn ended — is rescued too.
        let mut just_ended = vec![mk("sess-1", St::WaitingInput, false)];
        enrich_sessions_in(d.path(), &mut just_ended);
        assert_eq!(just_ended[0].status, St::Watching);
    }

    /// A headless process kept alive only by background tasks the ended turn
    /// left running is still parked on its watch, not finished work.
    #[test]
    fn enrich_rescues_a_session_held_alive_by_background_tasks() {
        use crate::session::SessionStatus as St;
        let d = dir();
        make(d.path(), "w1", 1_000); // session_id = sess-1

        let task = |status: &str| crate::bg_guard::BackgroundTask {
            id: "b1".into(),
            task_type: "shell".into(),
            status: status.into(),
            description: String::new(),
            command: None,
        };
        let mk = |status: St, bg: Vec<crate::bg_guard::BackgroundTask>| {
            let mut s = crate::session::SessionInfo::default();
            s.id = "sess-1".to_string();
            s.status = status;
            s.proc_alive = true;
            s.background_tasks = bg;
            s
        };

        for status in [St::WaitingInput, St::Idle] {
            let mut held = vec![mk(status.clone(), vec![task("running")])];
            enrich_sessions_in(d.path(), &mut held);
            assert_eq!(held[0].status, St::Watching, "{status:?} held by a poller");
        }

        // Every background task already finished: the live process is someone
        // at the prompt, not a parked session.
        let mut done = vec![mk(St::WaitingInput, vec![task("completed")])];
        enrich_sessions_in(d.path(), &mut done);
        assert_eq!(done[0].status, St::WaitingInput);

        // A live turn still outranks the watch, background tasks or not.
        let mut live = vec![mk(St::Executing, vec![task("running")])];
        enrich_sessions_in(d.path(), &mut live);
        assert_eq!(live[0].status, St::Executing);
    }

    /// A live turn outranks the override: the session is doing something right
    /// now, and so does any state whose whole job is to be visible.
    #[test]
    fn enrich_leaves_live_and_error_statuses_alone() {
        use crate::session::SessionStatus as St;
        let d = dir();
        make(d.path(), "w1", 1_000); // session_id = sess-1

        let mk = |status: St, proc_alive: bool| {
            let mut s = crate::session::SessionInfo::default();
            s.id = "sess-1".to_string();
            s.status = status;
            s.proc_alive = proc_alive;
            s
        };
        for (status, proc_alive) in [
            (St::Executing, true),
            (St::Thinking, true),
            (St::Stuck, true),
            (St::RateLimited, false),
            (St::ServerErrored, false),
            (St::RemoteDisconnected, false),
            // resumed by hand while the watch sits armed: not waiting on anything
            (St::Idle, true),
        ] {
            let mut sessions = vec![mk(status.clone(), proc_alive)];
            enrich_sessions_in(d.path(), &mut sessions);
            assert_eq!(
                sessions[0].status, status,
                "{status:?} must survive the override"
            );
            assert_eq!(
                sessions[0].watches.len(),
                1,
                "the chip is stamped either way"
            );
        }
    }

    /// Only a watch whose heartbeat is older than the grace window is re-armed;
    /// one polled recently (timer alive / mid-nap) is left alone.
    #[test]
    fn reconcile_rearms_only_stranded_watches() {
        let d = dir();
        // "healthy": polled just now
        let mut healthy = make(d.path(), "healthy", 0);
        healthy.last_poll_at = 1_000_000;
        write_record(d.path(), &healthy).unwrap();
        // "napping": polled 20s ago — inside the grace window
        let mut napping = make(d.path(), "napping", 0);
        napping.last_poll_at = 1_000_000 - 20_000;
        write_record(d.path(), &napping).unwrap();
        // "stranded": no poll in well over the grace window — its timer is dead
        let mut stranded = make(d.path(), "stranded", 0);
        stranded.last_poll_at = 1_000_000 - STRANDED_GRACE_MS - 5_000;
        write_record(d.path(), &stranded).unwrap();

        let mut armed = Vec::new();
        let rearmed = reconcile_in(d.path(), 1_000_000, &mut |r| armed.push(r.id.clone()));

        assert_eq!(
            rearmed,
            vec!["stranded"],
            "only the stranded watch is re-armed"
        );
        assert_eq!(armed, vec!["stranded"]);
        // its generation was bumped so the zombie timer exits on stale-gen
        assert_eq!(get_in(d.path(), "stranded").unwrap().generation, 1);
        // and the re-arm resets its heartbeat forward
        assert_eq!(
            get_in(d.path(), "stranded").unwrap().last_poll_at,
            1_000_000
        );
        // healthy untouched
        assert_eq!(get_in(d.path(), "healthy").unwrap().generation, 0);
    }

    /// A stranded watch already past its deadline is still re-armed; the fresh
    /// timer's first tick fires the timeout resume rather than leaving it orphaned.
    #[test]
    fn reconcile_rearms_a_stranded_expired_watch() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 0);
        // way past deadline, and no heartbeat for ages
        rec.last_poll_at = 0;
        write_record(d.path(), &rec).unwrap();
        let now = rec.deadline_at + STRANDED_GRACE_MS + 1;

        let mut armed = Vec::new();
        let rearmed = reconcile_in(d.path(), now, &mut |r| armed.push(r.id.clone()));
        assert_eq!(rearmed, vec!["w1"]);
        // the re-armed record is still expired, so its timer will Fire{timed_out:true}
        let back = get_in(d.path(), "w1").unwrap();
        assert!(back.is_expired(now));
        assert_eq!(
            decide(&back, back.generation, now, || false),
            TimerStep::Fire { timed_out: true }
        );
    }

    #[test]
    fn progress_fraction_reads_counts_and_percents_anywhere_in_the_line() {
        assert_eq!(parse_progress_fraction("3/8"), Some(0.375));
        assert_eq!(parse_progress_fraction("CI: 3/4 jobs green"), Some(0.75));
        assert_eq!(parse_progress_fraction("(42%)"), Some(0.42));
        assert_eq!(parse_progress_fraction("12/10 overshoot"), Some(1.0));
        assert_eq!(parse_progress_fraction("0/0"), None);
        assert_eq!(parse_progress_fraction("building frontend"), None);
        assert_eq!(parse_progress_fraction("2026/09/28"), None);
    }

    #[test]
    fn sample_progress_takes_the_first_non_empty_line_and_ignores_failures() {
        assert_eq!(
            sample_progress("printf '\\n  3/8 steps  \\nnoise\\n'").as_deref(),
            Some("3/8 steps")
        );
        assert_eq!(sample_progress("echo 5/8; exit 1"), None);
        assert_eq!(sample_progress("true"), None);
    }

    #[test]
    fn progress_changed_at_moves_only_when_the_line_changes() {
        let d = dir();
        let mut rec = make(d.path(), "w1", 1_000);
        rec.progress_cmd = Some("echo 1/3".into());
        write_record(d.path(), &rec).unwrap();
        touch_in(d.path(), "w1", 0, 10_000, None, Some("1/3".into()));
        touch_in(d.path(), "w1", 0, 20_000, None, Some("1/3".into()));
        let r = get_in(d.path(), "w1").unwrap();
        assert_eq!(r.progress.as_deref(), Some("1/3"));
        assert_eq!(r.progress_changed_at, Some(10_000));
        // An unreadable sample keeps the last value instead of blanking it.
        touch_in(d.path(), "w1", 0, 30_000, None, None);
        touch_in(d.path(), "w1", 0, 40_000, None, Some("2/3".into()));
        let r = get_in(d.path(), "w1").unwrap();
        assert_eq!(r.progress.as_deref(), Some("2/3"));
        assert_eq!(r.progress_changed_at, Some(40_000));
        let sum = WatchSummary::from(&r);
        assert_eq!(sum.progress_fraction, Some(2.0 / 3.0));
        assert!(compose_resume_prompt(&r, "", true).contains("最后一次进度：2/3"));
    }
}

#[cfg(test)]
mod target_tests {
    use super::*;
    use crate::session_probe::{Phase, Probe};

    fn target(id: &str, phase: Option<Phase>) -> WatchTarget {
        let mut t = WatchTarget::new(id, 1);
        t.phase = phase;
        t
    }

    fn target_watch(d: &Path, id: &str, ids: &[&str], mode: WaitMode) -> WatchRecord {
        insert_in(
            d,
            "waiter",
            "/ws",
            "",
            ids.iter().map(|i| WatchTarget::new(i, 1)).collect(),
            mode,
            None,
            Some("workers"),
            30,
            DEFAULT_TIMEOUT_SECS,
            None,
            None,
            None,
            id,
            1_000,
        )
        .unwrap()
    }

    #[test]
    fn all_mode_waits_for_every_target_and_any_for_the_first() {
        let ts = [target("a", Some(Phase::Done)), target("b", Some(Phase::Running))];
        assert_eq!(targets_outcome(&ts, WaitMode::All), TargetsOutcome::Waiting);
        assert_eq!(targets_outcome(&ts, WaitMode::Any), TargetsOutcome::AnyDone);
        let done = [target("a", Some(Phase::Done)), target("b", Some(Phase::Done))];
        assert_eq!(targets_outcome(&done, WaitMode::All), TargetsOutcome::AllDone);
        // Parked / unknown / unprobed never count as finished.
        let open = [target("a", Some(Phase::Parked)), target("b", Some(Phase::Unknown)), target("c", None)];
        assert_eq!(targets_outcome(&open, WaitMode::Any), TargetsOutcome::Waiting);
        assert_eq!(targets_outcome(&[], WaitMode::All), TargetsOutcome::Waiting);
    }

    #[test]
    fn a_failed_target_fires_in_either_mode() {
        let ts = [target("a", Some(Phase::Failed)), target("b", Some(Phase::Running))];
        assert_eq!(targets_outcome(&ts, WaitMode::All), TargetsOutcome::Failed);
        assert_eq!(targets_outcome(&ts, WaitMode::Any), TargetsOutcome::Failed);
    }

    #[test]
    fn probing_persists_states_and_keeps_concurrent_additions() {
        let d = tempfile::tempdir().unwrap();
        target_watch(d.path(), "w", &["a", "b"], WaitMode::All);
        let probe = |id: &str| {
            // An add lands while the round of probes is in flight.
            if id == "b" {
                modify_in(d.path(), "w", |r| r.targets.push(WatchTarget::new("c", 2))).unwrap();
            }
            Probe {
                phase: if id == "a" { Phase::Done } else { Phase::Running },
                detail: format!("{id} detail"),
                effective_id: if id == "b" { "b2".into() } else { id.into() },
                source: Some("codex".into()),
            }
        };
        let rec = probe_targets_in(d.path(), "w", 0, &probe).unwrap();
        let ids: Vec<&str> = rec.targets.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["a", "b", "c"], "the concurrent add must survive the probe write");
        assert_eq!(rec.targets[0].phase, Some(Phase::Done));
        assert_eq!(rec.targets[1].effective_id.as_deref(), Some("b2"));
        assert_eq!(rec.targets[0].effective_id, None);
        assert_eq!(rec.targets[2].phase, None, "added mid-round: probed next round");
        assert_eq!(targets_outcome(&rec.targets, rec.wait_mode), TargetsOutcome::Waiting);
        // A stale timer gets nothing back and writes nothing.
        assert!(probe_targets_in(d.path(), "w", 7, &probe).is_none());
    }

    #[test]
    fn phase_since_moves_only_on_a_change() {
        let mut t = WatchTarget::new("a", 1);
        let p = |phase| Probe { phase, detail: String::new(), effective_id: "a".into(), source: None };
        t.apply(&p(Phase::Running), 10);
        t.apply(&p(Phase::Running), 20);
        assert_eq!(t.phase_since, Some(10));
        t.apply(&p(Phase::Done), 30);
        assert_eq!(t.phase_since, Some(30));
    }

    #[test]
    fn resume_prompt_lists_every_target_and_the_open_ones() {
        let d = tempfile::tempdir().unwrap();
        let mut rec = target_watch(d.path(), "w", &["aaaaaaaa-1", "bbbbbbbb-2"], WaitMode::Any);
        rec.targets[0].phase = Some(Phase::Done);
        rec.targets[0].detail = "回合已结束".into();
        rec.targets[1].phase = Some(Phase::Running);
        rec.targets[1].effective_id = Some("cccccccc-3".into());
        let p = compose_resume_prompt(&rec, "", false);
        assert!(p.contains("any 模式"), "{p}");
        assert!(p.contains("`aaaaaaaa-1` 已完成：回合已结束"), "{p}");
        assert!(p.contains("接力链尾 `cccccccc-3`"), "{p}");
        assert!(p.contains("还没结束的会话：cccccccc"), "{p}");
        assert!(!p.contains("until 命令"), "a target watch has no until: {p}");
        let t = compose_resume_prompt(&rec, "", true);
        assert!(t.contains("已超时") && !t.contains("还没结束的会话"), "{t}");
    }

    #[test]
    fn a_shell_watch_round_trips_without_target_fields() {
        let d = tempfile::tempdir().unwrap();
        let rec = create_in(d.path(), "s", "/ws", "true", None, None, 30, 60, None, None, None, "x", 1).unwrap();
        let json = std::fs::read_to_string(record_path(d.path(), "x")).unwrap();
        assert!(!json.contains("\"targets\""), "{json}");
        assert!(!rec.is_target_watch());
        // Records written before this field existed still parse.
        let old = json.replace(",\n  \"waitMode\": \"all\"", "");
        let back: WatchRecord = serde_json::from_str(&old).unwrap();
        assert_eq!(back.wait_mode, WaitMode::All);
    }

    #[test]
    fn wait_mode_parses() {
        assert_eq!(WaitMode::parse("ANY").unwrap(), WaitMode::Any);
        assert_eq!(WaitMode::parse("").unwrap(), WaitMode::All);
        assert!(WaitMode::parse("some").is_err());
    }
}
