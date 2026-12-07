//! Plan reviver — wake a fresh session for a plan that still has pending
//! P-tasks but that nobody is responsible for any more.
//!
//! Plans get stranded. A session's process dies mid-plan, or ends its turn
//! claiming it "subscribed to an idle notification" that was never registered
//! (seen 2026-09-23: anatole-mono `rail-failures-and-cost`, P3 sat for 41h with
//! no watch on file). Nothing in Fleet noticed, because every existing wake-up
//! mechanism (watch, schedule, loop, handoff) has to be armed by the session
//! that is about to go quiet.
//!
//! The hard part is not the timer, it is "responsible". Of the seven recently
//! touched orphan-looking plans on the dev machine that day, only one was
//! actually stranded: the rest were waiting on a watch, on a card, or had been
//! closed by the boss on purpose. So a plan counts as covered when any session
//! attributed to it (or to a descendant plan, or a handoff successor of either)
//! is alive, owns a live watch / schedule / loop, has a card waiting, or has a
//! registered handoff; or when the plan is snoozed ([`crate::plan_snooze`]).
//!
//! Policy (decided by the boss, 2026-09-23):
//! - Only plans somebody claimed within [`RECENCY_MS`] are considered; never-
//!   claimed and long-abandoned plans are left alone.
//! - Revival always spawns a **new** session (never resumes the old one) and
//!   pre-attributes it to the plan.
//! - A plan whose newest session was closed by the boss — the card's terminal
//!   button, or a 「已完成」 mark in the session list — is not revived
//!   directly: Fleet raises a card and asks first. One closed with
//!   「放弃任务」 is left alone altogether — no revival, no card.
//! - An exec child of an explore plan that nobody has claimed yet is the
//!   explore plan's deliverable, written for the boss to read before any of it
//!   is built, so it is never started unasked either: Fleet asks first.
//! - Pressing 「结束任务」 on a session whose plan is fully done continues the
//!   tree at once, in DFS order ([`continue_after_finish`]); a plan with boxes
//!   still open keeps the ask-first path above.
//! - [`MAX_FRUITLESS`] revivals in a row without a checkbox ticked snooze the
//!   plan and raise a card, so a plan that keeps failing cannot burn sessions.
//! - A revived session that dies on an account-level API error (see
//!   [`ACCOUNT_ERRORS`]) pauses the whole reviver behind one card: every other
//!   spawn would hit the same wall. That death does not count as fruitless.
//!
//! Runs from the 30 s ticker in both hosts (desktop and `fleet serve`). The
//! whole tick runs under an exclusive file lock on the state store, so two
//! hosts on one machine serialize and the second sees the first's spawn.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::elicitation::{ElicitationOption, ElicitationQuestion, ElicitationRequest};
use crate::plan_snooze::{self, PlanSnooze};
use crate::prd_tasks as pt;
use crate::task_progress::TaskProgressRecord;

/// A plan must be uncovered this long before a session is woken for it.
pub const ORPHAN_GRACE_MS: u64 = 30 * 60 * 1000;
/// Plans whose newest claim is older than this are out of scope.
pub const RECENCY_MS: u64 = 7 * 24 * 3600 * 1000;
/// At most this many revived sessions alive at once, machine-wide.
pub const MAX_CONCURRENT: usize = 2;
/// Consecutive revivals without progress before Fleet stops and asks.
pub const MAX_FRUITLESS: u32 = 3;
/// Snooze Fleet applies when it gives up after [`MAX_FRUITLESS`] revivals.
const FRUITLESS_SNOOZE_MS: u64 = 24 * 3600 * 1000;
/// Snooze for "静默 7 天" and for a dismissed card.
const WEEK_MS: u64 = 7 * 24 * 3600 * 1000;
/// Snooze when one of our cards vanished without an answer.
const WITHDRAWN_SNOOZE_MS: u64 = 24 * 3600 * 1000;

// Card labels. Product copy (Chinese), matched back on answer.
const OPT_REVIVE: &str = "接着做";
const OPT_RETRY: &str = "再试一次";
const OPT_WEEK: &str = "7 天内别管";
const OPT_FOREVER: &str = "别再管这件事";
const OPT_RESUME: &str = "登录已修好，恢复";
const OPT_TURN_OFF: &str = "关闭自动接续";

/// Labels used before the 2026-10 rename, paired with the option that
/// replaced each. A card raised by an older build and answered after the
/// upgrade still carries these, and must not fall through to the free-text
/// branch (which reads as "go now").
const LEGACY_LABELS: &[(&str, &str)] = &[
    ("起新会话继续", OPT_REVIVE),
    ("再唤醒一次", OPT_RETRY),
    ("静默 7 天", OPT_WEEK),
    ("别再管这个计划", OPT_FOREVER),
    ("登录已修好，恢复唤醒", OPT_RESUME),
    ("关闭自动唤醒", OPT_TURN_OFF),
];

/// Map a pre-rename label onto its current option; anything else passes through.
fn current_label(answer: &str) -> &str {
    LEGACY_LABELS
        .iter()
        .find(|(old, _)| *old == answer)
        .map_or(answer, |(_, new)| new)
}

/// Claude Code's `error` tag on the synthetic turn it writes when a request is
/// refused for the account rather than the request: nothing a fresh session
/// does differently gets past it. Seen on this machine (2026-09-30 tally over
/// every transcript): 128 × `authentication_failed` (OAuth expired / 403) and
/// 14 × `oauth_org_not_allowed`. `rate_limit` and `server_error` (offline,
/// e.g. a dark wake) clear up on their own and stay out.
const ACCOUNT_ERRORS: &[&str] = &["authentication_failed", "oauth_org_not_allowed"];
/// Re-raise the pause card this long after it went unanswered.
const PAUSE_REASK_MS: u64 = 24 * 3600 * 1000;

// ── Config ──────────────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase", default)]
pub struct PlanReviveConfig {
    pub enabled: bool,
}

impl Default for PlanReviveConfig {
    fn default() -> Self {
        Self { enabled: true }
    }
}

fn config_path() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join("plan-revive.json"))
}

impl PlanReviveConfig {
    pub fn load() -> Self {
        config_path()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = config_path().ok_or("cannot determine fleet dir")?;
        let bytes = serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?;
        crate::atomic_json::write_atomic(&path, &bytes).map_err(|e| e.to_string())
    }
}

// ── Persistent per-plan state ───────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum AskKind {
    /// The boss closed the plan's last session; asking before reviving.
    BossClosed,
    /// [`MAX_FRUITLESS`] revivals made no progress; Fleet snoozed and asks.
    Fruitless,
    /// An unclaimed child of an explore plan; asking before starting it.
    ExploreChild,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
pub struct PlanReviveState {
    pub workspace_path: String,
    pub plan_id: String,
    /// First tick at which the plan was seen with nobody responsible.
    pub orphan_since_ms: Option<u64>,
    /// Revivals since the last observed progress.
    pub attempts: u32,
    /// Plan's done count when it was last revived — progress is "more than this".
    pub done_at_last_revive: u32,
    pub last_revive_ms: Option<u64>,
    pub revived_session_id: Option<String>,
    /// Card Fleet raised for this plan and is waiting on.
    pub ask_card_id: Option<String>,
    pub ask_kind: Option<AskKind>,
    /// The boss said "go" on a [`AskKind::BossClosed`] card.
    pub boss_approved: bool,
    /// Free text the boss typed on one of our cards, handed to the next revival.
    pub boss_note: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
struct StateFile {
    plans: BTreeMap<String, PlanReviveState>,
    /// Set while the reviver is held back by an account-level error.
    pause: Option<RevivePause>,
    /// When the last pass ran, across every host process. A gap far beyond
    /// [`PASS_INTERVAL_MS`] means the machine slept (or no host ran).
    last_pass_ms: Option<u64>,
}

/// Why the reviver stopped spawning, and the card asking the boss to resume.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase", default)]
struct RevivePause {
    since_ms: u64,
    /// The revived session that died, and the error text it died on.
    session_id: String,
    reason: String,
    card_id: Option<String>,
    asked_ms: Option<u64>,
}

fn state_path() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join("plan-revive-state.json"))
}

fn load_state(path: &Path) -> Option<StateFile> {
    match crate::atomic_json::load_preserving::<StateFile>(path) {
        crate::atomic_json::JsonLoad::Loaded(s) => Some(s),
        crate::atomic_json::JsonLoad::Missing | crate::atomic_json::JsonLoad::Corrupt => {
            Some(StateFile::default())
        }
        // Transient read failure: skip this tick rather than clobber the store.
        crate::atomic_json::JsonLoad::Unreadable => None,
    }
}

// ── The plan view the decision runs on ──────────────────────────────────────

/// One pending, recently claimed plan, with everything the decision needs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlanView {
    pub workspace_path: String,
    pub plan_id: String,
    pub title: Option<String>,
    pub done: u32,
    pub total: u32,
    pub next_task: Option<String>,
    /// Every session that can be responsible: direct and descendant-plan
    /// claimants plus their handoff successors. Newest claim first.
    pub owners: Vec<String>,
    /// The session holding the newest claim, after following handoff links.
    pub newest_owner: String,
    /// How the boss closed `newest_owner`, if they did (see [`closed_by_boss`]).
    pub boss_closed: Option<BossClose>,
    /// Nobody has claimed this plan yet and it sits under an explore plan, so
    /// it is output the boss has not signed off on (see the module docs).
    pub needs_go_ahead: bool,
}

/// How the boss closed a session.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BossClose {
    /// 「结束任务」, or a 「已完成」 mark in the session list.
    Finished,
    /// 「放弃任务」: the boss called the work off.
    Abandoned,
}

/// Build the candidate views from every focus record. `successor` follows a
/// handoff link, `closed` says whether the boss closed a session; both are
/// injected so tests stay off the real stores.
pub fn collect_views(
    records: &[(String, TaskProgressRecord)],
    now: u64,
    successor: &dyn Fn(&str) -> Option<String>,
    closed: &dyn Fn(&str) -> Option<BossClose>,
    load_blocks: &dyn Fn(&str) -> Vec<pt::SourcedBlock>,
) -> Vec<PlanView> {
    let mut by_ws: BTreeMap<String, Vec<&(String, TaskProgressRecord)>> = BTreeMap::new();
    for r in records {
        by_ws
            .entry(r.1.workspace_path.trim_end_matches('/').to_string())
            .or_default()
            .push(r);
    }
    let mut out = Vec::new();
    for (ws, recs) in by_ws {
        // Cheap pre-filter: skip reading TASKS.md for workspaces nobody touched.
        if !recs.iter().any(|r| now.saturating_sub(r.1.updated) < RECENCY_MS) {
            continue;
        }
        let blocks = load_blocks(&ws);
        let mut parent: HashMap<&str, &str> = HashMap::new();
        let mut pending: HashSet<&str> = HashSet::new();
        let mut explore: HashSet<&str> = HashSet::new();
        for b in &blocks {
            let Some(id) = b.id.as_deref() else { continue };
            if b.kind == pt::PlanKind::Explore {
                explore.insert(id);
            }
            if let Some(p) = b.parent.as_deref() {
                parent.insert(id, p);
            }
            if pt::has_open_work(&b.body, b.kind) {
                pending.insert(id);
            }
        }
        // Plans with a pending descendant are skipped: the descendant is the
        // live edge of the tree, and finishing it backtracks to the parent.
        let mut has_pending_descendant: HashSet<&str> = HashSet::new();
        for id in &pending {
            let mut cur = *id;
            let mut hops = 0;
            while let Some(p) = parent.get(cur) {
                has_pending_descendant.insert(p);
                cur = p;
                hops += 1;
                if hops > 64 {
                    break; // parent cycle; tree shaping reports those elsewhere
                }
            }
        }
        let mut borrowed: HashSet<&str> = HashSet::new();
        for b in &blocks {
            let Some(id) = b.id.as_deref() else { continue };
            if !pending.contains(id) || has_pending_descendant.contains(id) {
                continue;
            }
            // The plan and every plan below it.
            let mut family: HashSet<&str> = HashSet::from([id]);
            loop {
                let before = family.len();
                for (c, p) in &parent {
                    if family.contains(p) {
                        family.insert(c);
                    }
                }
                if family.len() == before {
                    break;
                }
            }
            let mut claims: Vec<&(String, TaskProgressRecord)> = recs
                .iter()
                .copied()
                .filter(|r| family.contains(r.1.plan_id.as_str()))
                .collect();
            let mut needs_go_ahead = false;
            if claims.is_empty() {
                // Never claimed: a child plan written down but not started yet.
                // Its parent is skipped above (it has a pending descendant), so
                // borrow the nearest ancestor's own claims or the tree would be
                // invisible. One child per ancestor, in file order, so an
                // ancestor never fans out into several revived sessions.
                let mut cur = id;
                let mut hops = 0;
                while let Some(p) = parent.get(cur) {
                    // Any explore plan between this one and the lender makes
                    // it (part of) an explore deliverable.
                    needs_go_ahead |= explore.contains(p);
                    let own: Vec<_> =
                        recs.iter().copied().filter(|r| r.1.plan_id == *p).collect();
                    if !own.is_empty() {
                        if borrowed.insert(*p) {
                            claims = own;
                        }
                        break;
                    }
                    cur = p;
                    hops += 1;
                    if hops > 64 {
                        break;
                    }
                }
            }
            claims.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
            let Some(newest) = claims.first() else { continue };
            if now.saturating_sub(newest.1.updated) >= RECENCY_MS {
                continue;
            }
            let (owners, newest_owner) = follow_owners(&claims, successor);
            let (done, total) = pt::count_tasks(&b.body);
            out.push(PlanView {
                workspace_path: ws.clone(),
                plan_id: id.to_string(),
                title: pt::extract_plan_name(&b.body),
                done,
                total,
                next_task: pt::first_pending_task(&b.body),
                boss_closed: closed(&newest_owner),
                needs_go_ahead,
                newest_owner,
                owners,
            });
        }
    }
    out
}

/// Whether the boss closed this session: either a terminal outcome from the
/// card's button, or a `Done` mark set in the session list. The list mark is
/// how the boss usually closes sessions in bulk; honouring only the button
/// woke plans the boss had already put away (seen 2026-09-25..27).
fn closed_by_boss(sid: &str) -> Option<BossClose> {
    match (crate::task_outcome::outcome_dir(), crate::session_mark::mark_dir()) {
        (Some(outcomes), Some(marks)) => closed_by_boss_in(&outcomes, &marks, sid),
        _ => None,
    }
}

fn closed_by_boss_in(outcomes: &Path, marks: &Path, sid: &str) -> Option<BossClose> {
    use crate::task_outcome::TaskOutcome;
    // The terminal button stamps a `Done` mark too, so the outcome is read
    // first: an abandon must not pass for an ordinary close.
    match crate::task_outcome::read_in(outcomes, sid).map(|r| r.outcome) {
        Some(TaskOutcome::Abandoned) => Some(BossClose::Abandoned),
        Some(TaskOutcome::Completed) => Some(BossClose::Finished),
        None => (crate::session_mark::read_in(marks, sid).map(|r| r.mark)
            == Some(crate::session_mark::SessionMark::Done))
        .then_some(BossClose::Finished),
    }
}

// ── Coverage ────────────────────────────────────────────────────────────────

/// Session-level facts, gathered once per tick.
#[derive(Default, Debug)]
pub struct Coverage {
    pub alive: HashSet<String>,
    pub watching: HashSet<String>,
    pub scheduled: HashSet<String>,
    pub carded: HashSet<String>,
    pub handing_off: HashSet<String>,
    /// Sessions something else will bring back on its own: a claim in the drive
    /// store (server-error retry, rate-limit wait, a turn just spawned, another
    /// takeover's hold) or a queued message the drain will deliver.
    pub reserved: HashSet<String>,
}

impl Coverage {
    /// Why the plan is covered, or `None` when nobody is on it.
    pub fn reason(&self, owners: &[String]) -> Option<String> {
        let (sid, state) = self.covering(owners)?;
        let short = &sid[..sid.len().min(8)];
        Some(match state {
            AttendanceState::Running => format!("session {short} is running"),
            AttendanceState::Watching => format!("session {short} owns a live watch"),
            AttendanceState::Scheduled => format!("session {short} owns a pending schedule/loop"),
            AttendanceState::WaitingCard => format!("session {short} has a decision card waiting"),
            AttendanceState::Reserved => format!("session {short} will be resumed automatically"),
            _ => format!("session {short} registered a handoff"),
        })
    }

    /// The first owner that covers the plan and how, or `None` when nobody is
    /// on it. Owners are checked in order, each against every kind of cover.
    pub fn covering<'a>(&self, owners: &'a [String]) -> Option<(&'a str, AttendanceState)> {
        for sid in owners {
            let s = sid.as_str();
            let state = if self.alive.contains(s) {
                AttendanceState::Running
            } else if self.watching.contains(s) {
                AttendanceState::Watching
            } else if self.scheduled.contains(s) {
                AttendanceState::Scheduled
            } else if self.carded.contains(s) {
                AttendanceState::WaitingCard
            } else if self.handing_off.contains(s) {
                AttendanceState::HandingOff
            } else if self.reserved.contains(s) {
                AttendanceState::Reserved
            } else {
                continue;
            };
            return Some((s, state));
        }
        None
    }
}

// ── Attendance for the plan-tree view ───────────────────────────────────────

/// How a plan's responsible session stands. The first six mean somebody is on
/// the plan (the reviver's "covered"); the last three mean nobody is.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub enum AttendanceState {
    Running,
    Watching,
    Scheduled,
    WaitingCard,
    HandingOff,
    /// Nothing runs it now, but a retry, rate-limit wait or queued message will
    /// resume it on its own (the drive lease's pending intents).
    Reserved,
    /// Claimed recently, but the session is gone and left nothing armed.
    Idle,
    /// Like `Idle`, and the boss closed that session with the terminal button.
    BossClosed,
    /// Newest claim is older than [`RECENCY_MS`]; the reviver ignores it.
    Stale,
}

impl AttendanceState {
    pub fn is_covered(self) -> bool {
        !matches!(self, Self::Idle | Self::BossClosed | Self::Stale)
    }
}

/// Who is responsible for a plan right now.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct PlanAttendance {
    /// The covering session when there is one, otherwise the newest claimant
    /// (after following its handoff successors).
    pub session_id: String,
    pub state: AttendanceState,
    /// Epoch ms of the newest claim on the plan.
    pub claimed_at: u64,
}

/// What the reviver will do about a plan nobody is on. Only set on plans the
/// reviver actually tracks (pending, recently claimed, no pending descendant).
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase", tag = "kind")]
pub enum ReviveOutlook {
    /// A fresh session will be spawned at about `at` (epoch ms).
    Revive { at: u64 },
    /// The boss closed the last session; Fleet will raise a card first.
    AskBoss,
    /// A card of Fleet's about this plan is already waiting for the boss.
    Asked,
    /// The reviver is switched off in settings.
    Disabled,
}

/// Attendance for every plan of one workspace.
#[derive(Default, Debug, PartialEq, Eq)]
pub struct WorkspaceAttendance {
    pub plans: HashMap<String, PlanAttendance>,
    pub outlook: HashMap<String, ReviveOutlook>,
}

/// Direct claimants of each plan: the sessions whose focus record names it,
/// each followed down its handoff successors. Newest claim first.
///
/// A claim whose relay ended in a session that has since focused on a
/// different plan is dropped: that successor is working over there now, and
/// counting it here would put one live session on every plan its chain ever
/// passed through.
fn direct_claims(
    records: &[(String, TaskProgressRecord)],
    successor: &dyn Fn(&str) -> Option<String>,
) -> HashMap<String, (Vec<String>, String, u64)> {
    let focus: HashMap<&str, &str> =
        records.iter().map(|r| (r.0.as_str(), r.1.plan_id.as_str())).collect();
    let chain_end = |sid: &str| {
        let mut cur = sid.to_string();
        for _ in 0..64 {
            match successor(&cur) {
                Some(next) => cur = next,
                None => break,
            }
        }
        cur
    };
    let mut by_plan: HashMap<&str, Vec<&(String, TaskProgressRecord)>> = HashMap::new();
    for r in records {
        let end = chain_end(&r.0);
        if focus.get(end.as_str()).is_some_and(|p| *p != r.1.plan_id) {
            continue;
        }
        by_plan.entry(r.1.plan_id.as_str()).or_default().push(r);
    }
    let mut out = HashMap::new();
    for (plan, mut claims) in by_plan {
        claims.sort_by(|a, b| b.1.updated.cmp(&a.1.updated));
        let (owners, newest) = follow_owners(&claims, successor);
        out.insert(plan.to_string(), (owners, newest, claims[0].1.updated));
    }
    out
}

/// Every session reachable from `claims` through handoff links, deduplicated,
/// plus where the newest claim's chain ends up.
fn follow_owners(
    claims: &[&(String, TaskProgressRecord)],
    successor: &dyn Fn(&str) -> Option<String>,
) -> (Vec<String>, String) {
    let mut owners: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut newest_owner = claims.first().map(|c| c.0.clone()).unwrap_or_default();
    for (i, c) in claims.iter().enumerate() {
        let mut sid = c.0.clone();
        let mut hops = 0;
        loop {
            if seen.insert(sid.clone()) {
                owners.push(sid.clone());
            }
            match successor(&sid) {
                Some(next) if hops < 64 => {
                    sid = next;
                    hops += 1;
                }
                _ => break,
            }
        }
        if i == 0 {
            newest_owner = sid;
        }
    }
    (owners, newest_owner)
}

/// Is a focus record's workspace the workspace rooted at `main_root`? Records
/// name the main checkout, but a session started inside a worktree may name
/// that instead.
pub(crate) fn in_workspace(record_ws: &str, main_root: &str) -> bool {
    let r = record_ws.trim_end_matches('/');
    r == main_root || r.starts_with(&format!("{main_root}/.worktrees/"))
}

/// Pure core of [`workspace_attendance`]: every store is passed in.
#[allow(clippy::too_many_arguments)]
pub fn resolve_attendance(
    records: &[(String, TaskProgressRecord)],
    blocks: &[pt::SourcedBlock],
    now: u64,
    successor: &dyn Fn(&str) -> Option<String>,
    closed: &dyn Fn(&str) -> Option<BossClose>,
    coverage: &dyn Fn(&HashSet<String>) -> Coverage,
    revive_state: &dyn Fn(&str) -> Option<PlanReviveState>,
    snoozed: &dyn Fn(&str) -> bool,
    enabled: bool,
) -> WorkspaceAttendance {
    let direct = direct_claims(records, successor);
    let views = collect_views(records, now, successor, closed, &|_| blocks.to_vec());
    // Claims past the reviver's window are not worth a per-session Codex probe
    // each (hundreds of them in a busy repo); a live one still shows up through
    // the machine-wide process and watch sets.
    let owners: HashSet<String> = direct
        .values()
        .filter(|d| now.saturating_sub(d.2) < RECENCY_MS)
        .flat_map(|d| d.0.iter().cloned())
        .chain(views.iter().flat_map(|v| v.owners.iter().cloned()))
        .collect();
    let cov = coverage(&owners);

    let attend = |owners: &[String], newest: &str, claimed_at: u64| {
        if let Some((sid, state)) = cov.covering(owners) {
            return PlanAttendance { session_id: sid.to_string(), state, claimed_at };
        }
        let state = if now.saturating_sub(claimed_at) >= RECENCY_MS {
            AttendanceState::Stale
        } else if closed(newest).is_some() {
            AttendanceState::BossClosed
        } else {
            AttendanceState::Idle
        };
        PlanAttendance { session_id: newest.to_string(), state, claimed_at }
    };

    let mut out = WorkspaceAttendance::default();
    for (plan, (owners, newest, at)) in &direct {
        out.plans.insert(plan.clone(), attend(owners, newest, *at));
    }
    // The reviver's view of a live-edge plan is wider (descendant claimants,
    // a borrowed ancestor claim), and it is the one the reviver acts on, so it
    // wins for those plans.
    for v in &views {
        let at = records
            .iter()
            .filter(|r| v.owners.contains(&r.0))
            .map(|r| r.1.updated)
            .max()
            .unwrap_or(0);
        let a = attend(&v.owners, &v.newest_owner, at);
        let covered = a.state.is_covered();
        out.plans.insert(v.plan_id.clone(), a);
        // An abandoned plan gets no outlook: the reviver leaves it alone.
        if covered || snoozed(&v.plan_id) || v.boss_closed == Some(BossClose::Abandoned) {
            continue;
        }
        let outlook = if !enabled {
            ReviveOutlook::Disabled
        } else {
            let st = revive_state(&v.plan_id).unwrap_or_default();
            if st.ask_card_id.is_some() {
                ReviveOutlook::Asked
            } else if (v.boss_closed.is_some() || v.needs_go_ahead) && !st.boss_approved {
                ReviveOutlook::AskBoss
            } else {
                let since = st.orphan_since_ms.unwrap_or(now);
                ReviveOutlook::Revive { at: since + ORPHAN_GRACE_MS }
            }
        };
        out.outlook.insert(v.plan_id.clone(), outlook);
    }
    out
}

/// Attendance for the workspace rooted at `main_root`, from the real stores.
/// `blocks` are the workspace's already-loaded plan blocks.
pub fn workspace_attendance(main_root: &str, blocks: &[pt::SourcedBlock]) -> WorkspaceAttendance {
    let ws = main_root.trim_end_matches('/');
    let records: Vec<(String, TaskProgressRecord)> = crate::task_progress::all_records()
        .into_iter()
        .filter(|(_, r)| in_workspace(&r.workspace_path, ws))
        .map(|(sid, mut r)| {
            r.workspace_path = ws.to_string();
            (sid, r)
        })
        .collect();
    if records.is_empty() {
        return WorkspaceAttendance::default();
    }
    let state = state_path().and_then(|p| load_state(&p)).unwrap_or_default();
    let successors = crate::handoff::successor_index();
    resolve_attendance(
        &records,
        blocks,
        plan_snooze::now_ms(),
        &|sid| successors.get(sid).cloned(),
        &closed_by_boss,
        &gather_coverage,
        &|plan| state.plans.get(&plan_snooze::plan_key(ws, plan)).cloned(),
        &|plan| plan_snooze::active(ws, plan).is_some(),
        // A paused reviver will not spawn either; the plan tree says so the
        // same way it does for the settings toggle.
        PlanReviveConfig::load().enabled && state.pause.is_none(),
    )
}

/// What sessions other than `me` hold in the workspace rooted at `main_root`
/// right now — the reviver's "covered" ([`Coverage::covering`]) with `me` left
/// out of each plan's owners, plus the steps live sub-tasks were dispatched
/// to ([`held_by_others_in`]). The tree-order backtrack skips these so a
/// session that finishes its plan is not sent onto a sibling, or a step,
/// another session is already working ([`crate::prd_tasks::BacktrackScope`]).
pub fn held_by_others(main_root: &str, me: &str) -> HeldByOthers {
    let ws = main_root.trim_end_matches('/');
    let records: Vec<(String, TaskProgressRecord)> = crate::task_progress::all_records()
        .into_iter()
        .filter(|(_, r)| in_workspace(&r.workspace_path, ws))
        .map(|(sid, mut r)| {
            r.workspace_path = ws.to_string();
            (sid, r)
        })
        .collect();
    if records.iter().all(|(sid, _)| sid == me) {
        return HeldByOthers::default();
    }
    let blocks = load_workspace_blocks(ws);
    let successors = crate::handoff::successor_index();
    let predecessors: HashMap<&str, &str> =
        successors.iter().map(|(from, to)| (to.as_str(), from.as_str())).collect();
    let line_root = |sid: &str| {
        let mut cur = sid;
        for _ in 0..64 {
            match predecessors.get(cur) {
                Some(prev) => cur = prev,
                None => break,
            }
        }
        Some(cur.to_string())
    };
    held_by_others_in(
        &records,
        &blocks,
        plan_snooze::now_ms(),
        &|sid| successors.get(sid).cloned(),
        &|sid| {
            crate::task_model::assignment_with(
                sid,
                &line_root,
                &crate::task_model::note_assignment,
            )
        },
        &gather_coverage,
        me,
    )
}

/// Pure core of [`plans_attended_by_others`]. A plan's owners are its direct
/// claimants plus, for a live-edge plan, the reviver's wider view (descendant
/// claimants, a borrowed ancestor claim) — the same two sources
/// [`resolve_attendance`] merges.
///
/// A sub-task's focus on the plan it was dispatched one step of (`assignment`,
/// [`crate::task_model::assignment`]) is not a claim: it is working that step,
/// not that plan's tree. Counted, it made the plan and — through the borrowed
/// claim — its unstarted child plans look taken, so the main conversation
/// walking those children was let go with one of them still undone.
pub fn attended_by_others(
    records: &[(String, TaskProgressRecord)],
    blocks: &[pt::SourcedBlock],
    now: u64,
    successor: &dyn Fn(&str) -> Option<String>,
    assignment: &dyn Fn(&str) -> Option<(String, String)>,
    coverage: &dyn Fn(&HashSet<String>) -> Coverage,
    me: &str,
) -> HashSet<String> {
    held_by_others_in(records, blocks, now, successor, assignment, coverage, me).plans
}

/// What other live sessions hold: whole plans, and single steps of a plan.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HeldByOthers {
    /// Plans another live session is on ([`attended_by_others`]).
    pub plans: HashSet<String>,
    /// `(plan, step)` pairs a live sub-task was dispatched to
    /// ([`crate::task_model::assignment`]).
    pub steps: HashSet<(String, String)>,
}

/// [`attended_by_others`] plus what live step sub-tasks hold.
///
/// A sub-task dispatched to step `S` of plan `P` does not claim `P`, but it
/// does hold `S`: without that, a main conversation that finished its other
/// work was pointed at `S` while the sub-task was on it. When `S`'s text
/// names a child plan of `P` (`P2 — run child plan b`), the sub-task holds
/// that plan too, even if it never moved its focus onto it — otherwise the
/// main conversation was sent into the very plan the sub-task was executing.
pub fn held_by_others_in(
    records: &[(String, TaskProgressRecord)],
    blocks: &[pt::SourcedBlock],
    now: u64,
    successor: &dyn Fn(&str) -> Option<String>,
    assignment: &dyn Fn(&str) -> Option<(String, String)>,
    coverage: &dyn Fn(&HashSet<String>) -> Coverage,
    me: &str,
) -> HeldByOthers {
    // Step holders and the sessions their line has reached since.
    let mut holders: Vec<((String, String), Vec<String>)> = Vec::new();
    let mut seen: HashSet<&str> = HashSet::new();
    for (sid, _) in records {
        if !seen.insert(sid.as_str()) {
            continue;
        }
        let Some(step) = assignment(sid) else { continue };
        let mut line = vec![sid.clone()];
        for _ in 0..64 {
            match successor(line.last().map(String::as_str).unwrap_or_default()) {
                Some(next) if !line.contains(&next) => line.push(next),
                _ => break,
            }
        }
        line.retain(|s| s != me);
        if !line.is_empty() {
            holders.push((step, line));
        }
    }
    let records: Vec<(String, TaskProgressRecord)> = records
        .iter()
        .filter(|(sid, r)| assignment(sid).is_none_or(|(plan, _)| plan != r.plan_id))
        .cloned()
        .collect();
    let records = records.as_slice();
    let mut owners: HashMap<String, Vec<String>> = HashMap::new();
    for (plan, (o, _, _)) in direct_claims(records, successor) {
        owners.entry(plan).or_default().extend(o);
    }
    for v in collect_views(records, now, successor, &|_| None, &|_| blocks.to_vec()) {
        owners.entry(v.plan_id).or_default().extend(v.owners);
    }
    for o in owners.values_mut() {
        o.retain(|sid| sid != me);
    }
    let all: HashSet<String> = owners
        .values()
        .flatten()
        .chain(holders.iter().flat_map(|(_, line)| line))
        .cloned()
        .collect();
    if all.is_empty() {
        return HeldByOthers::default();
    }
    let cov = coverage(&all);
    let mut held = HeldByOthers {
        plans: owners
            .into_iter()
            .filter(|(_, o)| cov.covering(o).is_some())
            .map(|(plan, _)| plan)
            .collect(),
        steps: HashSet::new(),
    };
    for ((plan, step), line) in holders {
        if cov.covering(&line).is_none() {
            continue;
        }
        held.plans.extend(plans_named_by_step(blocks, &plan, &step));
        held.steps.insert((plan, step));
    }
    held
}

/// Child plans of `plan` (at any depth) whose id appears as a word in the
/// still-open text of `plan`'s step `step`.
fn plans_named_by_step(blocks: &[pt::SourcedBlock], plan: &str, step: &str) -> Vec<String> {
    let label = format!("**{step}**");
    let Some(text) = blocks
        .iter()
        .find(|b| b.id.as_deref() == Some(plan))
        .and_then(|b| {
            pt::parse_task_items(&b.body)
                .into_iter()
                .find(|it| !it.done && it.text.contains(&label))
        })
        .map(|it| it.text)
    else {
        return Vec::new();
    };
    let words: HashSet<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
        .filter(|w| !w.is_empty())
        .collect();
    let parent: HashMap<&str, &str> = blocks
        .iter()
        .filter_map(|b| Some((b.id.as_deref()?, b.parent.as_deref()?)))
        .collect();
    let under_plan = |id: &str| {
        let mut cur = id;
        for _ in 0..64 {
            match parent.get(cur) {
                Some(p) if *p == plan => return true,
                Some(p) => cur = p,
                None => return false,
            }
        }
        false
    };
    parent
        .keys()
        .filter(|id| words.contains(*id) && under_plan(id))
        .map(|id| id.to_string())
        .collect()
}

/// Gather [`Coverage`] for `owners` from the real stores.
pub(crate) fn gather_coverage(owners: &HashSet<String>) -> Coverage {
    let mut c = Coverage::default();

    // Liveness: the process each launch note records (every Fleet spawn,
    // Claude and Codex alike) plus the CLI's own registrations (interactive
    // terminal sessions).
    for (id, spec) in crate::launch_spec::registry().iter() {
        if spec.live_pid().is_some() {
            c.alive.insert(id.clone());
        }
    }
    c.alive.extend(crate::live_inject::live_registered_session_ids());
    fill_coverage(&mut c, owners);
    c
}

/// [`gather_coverage`] for a handful of sessions: liveness is looked up for
/// `owners` alone instead of walking every launch note on the machine, which
/// a cold CLI process (the resource queue's lease check) cannot afford.
pub(crate) fn coverage_for(owners: &HashSet<String>) -> Coverage {
    let mut c = Coverage::default();
    let registered: HashSet<String> =
        crate::live_inject::live_registered_session_ids().into_iter().collect();
    for sid in owners {
        if registered.contains(sid) || crate::launch_spec::live_pid(sid).is_some() {
            c.alive.insert(sid.clone());
        }
    }
    fill_coverage(&mut c, owners);
    c
}

/// Everything of [`Coverage`] but `alive`.
fn fill_coverage(c: &mut Coverage, owners: &HashSet<String>) {
    let now = plan_snooze::now_ms();
    for w in crate::watch::list() {
        if w.is_live(now) {
            c.watching.insert(w.session_id);
        }
    }
    for s in crate::schedule::list() {
        if s.is_pending() {
            if let Some(by) = s.created_by_session {
                c.scheduled.insert(by);
            }
        }
    }
    for l in crate::agent_loop::list() {
        if l.is_live(now) {
            if let Some(by) = l.created_by_session {
                c.scheduled.insert(by);
            }
        }
    }

    for id in crate::mcp_ipc::list_pending_requests() {
        if let Some(r) = crate::mcp_ipc::read_request(&id) {
            c.carded.insert(r.session_id);
        }
    }
    for id in crate::elicitation::list_pending_requests() {
        if let Some(r) = crate::elicitation::read_request(&id) {
            c.carded.insert(r.session_id);
        }
    }
    for id in crate::plan_approval::list_pending_requests() {
        if let Some(r) = crate::plan_approval::read_request(&id) {
            c.carded.insert(r.session_id);
        }
    }
    for id in crate::mcp_a2ui_ipc::list_pending_requests() {
        if let Some(r) = crate::mcp_a2ui_ipc::read_request(&id) {
            c.carded.insert(r.session_id);
        }
    }
    for p in crate::parked::list() {
        c.carded.insert(p.session_id);
    }

    for sid in owners {
        if crate::handoff::read_pending(sid).is_some() {
            c.handing_off.insert(sid.clone());
        }
    }

    // The drive store's claims: without them a successor was started while a
    // retry was about to resume the predecessor (2026-09-25, 5/43 revives).
    let queued = crate::pending_message::all_pending();
    for sid in owners {
        if queued.get(sid).is_some_and(|m| !m.is_empty())
            || crate::session_driver::reservation(sid).is_some()
        {
            c.reserved.insert(sid.clone());
        }
    }
}

// ── The decision ────────────────────────────────────────────────────────────

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Step {
    Idle,
    Revive,
    AskBossClosed,
    AskGoAhead,
    GiveUp,
}

/// Advance one plan's state by one tick and say what to do. Pure: the caller
/// performs the step and records its effects.
pub fn decide(
    view: &PlanView,
    covered: bool,
    snoozed: bool,
    st: &mut PlanReviveState,
    now: u64,
    slot_free: bool,
) -> Step {
    if st.ask_card_id.is_some() {
        return Step::Idle;
    }
    if view.done > st.done_at_last_revive {
        st.attempts = 0;
    }
    if snoozed || covered || view.boss_closed == Some(BossClose::Abandoned) {
        st.orphan_since_ms = None;
        return Step::Idle;
    }
    let since = *st.orphan_since_ms.get_or_insert(now);
    if now.saturating_sub(since) < ORPHAN_GRACE_MS {
        return Step::Idle;
    }
    if !st.boss_approved {
        if view.needs_go_ahead {
            return Step::AskGoAhead;
        }
        if view.boss_closed.is_some() {
            return Step::AskBossClosed;
        }
    }
    if st.attempts >= MAX_FRUITLESS {
        return Step::GiveUp;
    }
    if !slot_free {
        return Step::Idle;
    }
    Step::Revive
}

/// Apply the boss's answer on one of our cards to the state. Returns the
/// snooze to set, if any: `Some(Some(ms))` for a timed one, `Some(None)` for
/// indefinite.
pub fn apply_answer(
    st: &mut PlanReviveState,
    declined: bool,
    answer: Option<&str>,
    now: u64,
) -> Option<Option<u64>> {
    let kind = st.ask_kind.take();
    st.ask_card_id = None;
    if declined {
        return Some(Some(WEEK_MS));
    }
    let wake_now = |st: &mut PlanReviveState| {
        st.orphan_since_ms = Some(now.saturating_sub(ORPHAN_GRACE_MS));
    };
    match answer.map(|a| current_label(a.trim())) {
        Some(OPT_WEEK) => Some(Some(WEEK_MS)),
        Some(OPT_FOREVER) => Some(None),
        Some(OPT_REVIVE) | Some(OPT_RETRY) | None | Some("") => {
            if kind == Some(AskKind::Fruitless) {
                st.attempts = MAX_FRUITLESS - 1;
            }
            st.boss_approved = true;
            wake_now(st);
            None
        }
        // Free text: treat as "go, and here is what I want".
        Some(other) => {
            if kind == Some(AskKind::Fruitless) {
                st.attempts = MAX_FRUITLESS - 1;
            }
            st.boss_approved = true;
            st.boss_note = Some(other.to_string());
            wake_now(st);
            None
        }
    }
}

// ── Side effects ────────────────────────────────────────────────────────────

fn plan_label(view: &PlanView) -> String {
    match &view.title {
        Some(t) => format!("`{}`（{t}）", view.plan_id),
        None => format!("`{}`", view.plan_id),
    }
}

/// The plan as the boss knows it on a card: its title, else its id, with no
/// markup — cards speak of tasks and steps, not plan ids.
fn card_label(view: &PlanView) -> String {
    view.title.clone().unwrap_or_else(|| view.plan_id.clone())
}

/// A step's text without its `**P3** — ` label.
fn step_text(task: &str) -> &str {
    let t = task.trim();
    match t.strip_prefix("**P").and_then(|r| r.split_once("** — ")) {
        Some((n, rest)) if n.chars().all(|c| c.is_ascii_digit()) => rest,
        _ => t,
    }
}

fn workspace_label(ws: &str) -> String {
    Path::new(ws)
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| ws.to_string())
}

fn transcript_of(sid: &str) -> Option<String> {
    let projects = crate::incognito::claude_projects_dir_for(sid)?;
    for dir in std::fs::read_dir(projects).ok()?.flatten() {
        let p = dir.path().join(format!("{sid}.jsonl"));
        if p.exists() {
            return Some(p.to_string_lossy().to_string());
        }
    }
    None
}

/// The account-level error a session died on, if it died on one before any
/// real reply: its main-chain assistant turns are all Claude Code's synthetic
/// error turns and at least one carries an [`ACCOUNT_ERRORS`] tag. A session
/// that got a single real reply is not dead, whatever failed later.
fn died_on_account_error(transcript: &Path) -> Option<String> {
    use std::io::BufRead;
    let file = std::fs::File::open(transcript).ok()?;
    let mut found = None;
    for line in std::io::BufReader::new(file).split(b'\n').map_while(Result::ok) {
        let Ok(e) = serde_json::from_slice::<serde_json::Value>(&line) else { continue };
        if e["type"] != "assistant" || e["isSidechain"] == true {
            continue;
        }
        if e["isApiErrorMessage"] != true {
            return None;
        }
        if found.is_none() && e["error"].as_str().is_some_and(|t| ACCOUNT_ERRORS.contains(&t)) {
            let text = e["message"]["content"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|b| b["text"].as_str())
                .collect::<Vec<_>>()
                .join(" ");
            found = Some(text);
        }
    }
    found
}

/// First line of [`revive_prompt`]; `fleet_event::classify` keys on it.
pub const REVIVE_PROMPT_HEADER: &str = "（Fleet 自动唤醒 —— 这是 Fleet 发起的接手，不是老板刚打的字）\n\n";

/// The revived session's opening prompt. Product text (Chinese).
pub fn revive_prompt(view: &PlanView, boss_note: Option<&str>, previous: Option<&str>) -> String {
    let pending = view.total.saturating_sub(view.done);
    let next = view.next_task.as_deref().unwrap_or("第一个未完成的 P");
    let mut s = format!(
        "{REVIVE_PROMPT_HEADER}\
         计划 {label} 还有 {pending} 个 P-task 没完成（{done}/{total}），下一个是：{next}。\
         但已经超过 30 分钟没有任何会话在负责它：没有活着的进程、没有挂着的 watch/schedule、\
         没有等答复的决策卡、也没有登记中的接力。你是 Fleet 为它起的新会话，已经归属到这个计划。\n\n\
         先恢复上下文：读 TASKS.md 里这个计划块（含子 bullet 备注），看 git log 和 `.worktrees/` \
         下对应的 worktree 分支有没有未合并的进度。",
        label = plan_label(view),
        done = view.done,
        total = view.total,
    );
    match previous {
        Some(path) => s.push_str(&format!(
            "上一个负责它的会话是 `{}`，转录在 `{path}`，从尾部往前读它最后在干什么、为什么停下。",
            view.newest_owner
        )),
        None => s.push_str(&format!(
            "上一个负责它的会话是 `{}`（本机没找到它的 Claude 转录）。",
            view.newest_owner
        )),
    }
    s.push_str(
        "\n\n然后三选一：\n\
         - **能推进** → 按 Rule 4 的节奏直接做下一个 P，不用先问。\n\
         - **被真实阻塞**（在等老板拍板、等外部条件、缺登录/权限、需要真机或人工）→ 不要硬干。\
         能用 `fleet__watch` 等的外部条件就挂 watch（挂着 watch 就算有人负责，不会再被唤醒）；\
         否则用 `fleet__plan` 的 `snooze`（`plan_id`、`duration` 如 `8h`/`3d`、`reason` 写清卡在哪）设静默期，\
         再用决策卡把阻塞报给老板。\n\
         - **计划已经没有意义了**（被别的计划取代、老板改了方向）→ 用决策卡问老板要不要删掉剩下的 P，别自己删。\n\n\
         注意：Fleet 连续唤醒这个计划 3 次都没勾掉任何一个框，就会自动静默并去问老板。",
    );
    if let Some(note) = boss_note {
        s.push_str(&format!("\n\n老板在 Fleet 的询问卡上回复了：{note}\n请按这句回复办。"));
    }
    s
}

fn spawn_revival(view: &PlanView, boss_note: Option<&str>) -> Result<String, String> {
    let prompt = revive_prompt(view, boss_note, transcript_of(&view.newest_owner).as_deref());
    spawn_for_plan(view, prompt, "唤醒", Some(&view.newest_owner))
}

/// Spawn a fresh Claude session on `view`'s plan and attribute it there.
/// `title_prefix` labels it in the session list (`唤醒：…`, `接续：…`).
///
/// `replaces` is the session this spawn takes the plan over from (a revive). It
/// goes through the drive lease, which refuses while anything still drives or
/// plans to bring that session back — a pending server-error retry, an armed
/// watch, a card waiting for an answer. The finish-button continuation passes
/// `None`: the session it follows was closed by the boss and the plan it starts
/// is a different one.
fn spawn_for_plan(
    view: &PlanView,
    prompt: String,
    title_prefix: &str,
    replaces: Option<&str>,
) -> Result<String, String> {
    let sid = uuid::Uuid::new_v4().to_string();
    // Continue on the model the plan was being worked on, when it is a Claude
    // one: the reviver pre-assigns a Claude session id so it can attribute the
    // spawn to the plan, which Codex (self-minted thread ids) cannot take.
    let model = crate::session::resolve_session_model_spec(&view.newest_owner)
        .filter(|m| m.starts_with("claude-"));
    let spec = crate::agent_source::SpawnSpec {
        workspace_path: view.workspace_path.clone(),
        prompt,
        model,
        effort: None,
        permission_mode: None,
        session_id: Some(sid.clone()),
        entrypoint: crate::session_launch::NEW_SESSION_ENTRYPOINT.to_string(),
        images: Vec::new(),
        spawned_by: None,
    };
    let resp = match replaces {
        Some(old) => crate::agent_source::spawn_takeover(
            "claude",
            &spec,
            old,
            crate::session_driver::Driver::takeover("plan_revive"),
        )?,
        None => crate::agent_source::spawn_session("claude", &spec)?,
    };
    let sid = resp.session_id.unwrap_or(sid);
    if let Some(old) = replaces {
        // Retire the replaced session: automatic drivers now leave it alone
        // and the UI warns before the boss resumes it by hand (2026-09-29: the
        // boss batch-continued a25d624f next to its revive d1aca5fb).
        crate::session_driver::record_takeover(old, &sid, "plan_revive");
    }
    let ws = Path::new(&view.workspace_path);
    let current = pt::resolve_current_task(ws, &view.plan_id, None).ok().flatten();
    if let Err(e) =
        crate::task_progress::set_current(&sid, &view.workspace_path, &view.plan_id, current)
    {
        crate::log_debug(&format!("plan revive: attribute {sid}: {e}"));
    }
    let title = format!("{title_prefix}：{}", view.title.as_deref().unwrap_or(&view.plan_id));
    let _ = crate::session_title::set_title(&sid, &view.workspace_path, Some(title));
    Ok(sid)
}

// ── Finish-button continuation ──────────────────────────────────────────────
//
// When the boss presses 「结束任务」 on a session whose plan is fully done, the
// plan tree may still have work elsewhere. Rather than wait out the orphan
// grace and then ask (the boss just closed that session, so `boss_closed`
// would hold the reviver back), continue the tree right away: the button *is*
// the boss's go-ahead. Only 「结束任务」 does this; 「放弃任务」 means stop.

/// The plan where the tree's work continues once `finished` is done — the same
/// [`pt::next_plan_in_tree`] order `plan check` and the plan gate follow.
/// `None` when `finished` itself still has pending tasks — the boss decided
/// that case keeps the existing ask-first behaviour — or when the whole tree is
/// done.
pub fn next_plan_after(blocks: &[pt::SourcedBlock], finished: &str) -> Option<String> {
    pt::next_plan_in_tree(blocks, finished).map(|t| t.plan_id)
}

/// The plan the finish button continues, and the plan it counts as finished,
/// for the session whose focus is `focus`.
///
/// Ticking a plan's last box makes `plan check` move the focus onto the next
/// plan in the tree, so by the time the boss presses finish the focus usually
/// names a plan with open boxes. Judged by that plan, the continuation saw
/// "unfinished, ask first" and never fired; the record's `backtracked_from`
/// names the plan the session actually finished.
pub fn finish_target(blocks: &[pt::SourcedBlock], focus: &TaskProgressRecord) -> Option<(String, String)> {
    let finished = focus.backtracked_from.as_deref().unwrap_or(&focus.plan_id);
    next_plan_after(blocks, finished).map(|t| (t, finished.to_string()))
}

/// Whether starting `target` needs the boss's go-ahead: the reviver's rule
/// ([`collect_views`]) that an unclaimed plan under an explore plan is that
/// plan's deliverable, for the boss to read before anyone starts it. Walks up
/// from `target` to the nearest plan in `claimed`, inclusive.
fn finish_needs_go_ahead(blocks: &[pt::SourcedBlock], target: &str, claimed: &HashSet<String>) -> bool {
    if claimed.contains(target) {
        return false;
    }
    let find = |id: &str| blocks.iter().find(|b| b.id.as_deref() == Some(id));
    let mut cur = target.to_string();
    for _ in 0..64 {
        let Some(p) = find(&cur).and_then(|b| b.parent.clone()) else { return false };
        if find(&p).is_some_and(|b| b.kind == pt::PlanKind::Explore) {
            return true;
        }
        if claimed.contains(&p) {
            return false;
        }
        cur = p;
    }
    false
}

/// Opening prompt for a session started by the finish button. Product text.
pub fn finish_prompt(view: &PlanView, finished_plan: &str, previous: Option<&str>) -> String {
    let pending = view.total.saturating_sub(view.done);
    let next = view.next_task.as_deref().unwrap_or("第一个未完成的 P");
    let mut s = format!(
        "（Fleet 自动接续 —— 这是 Fleet 发起的接手，不是老板刚打的字）\n\n\
         老板刚在计划 '{finished_plan}' 的会话上按了「结束任务」，那个计划已全部完成。\
         按计划树的顺序，下一个要做的是计划 {label}：还有 {pending} 个 P-task 没完成（{done}/{total}），\
         下一个是：{next}。你是 Fleet 为它起的新会话，已经归属到这个计划。\n\n\
         先恢复上下文：读 TASKS.md 里这个计划块（含子 bullet 备注）和它的父计划，看 git log 和 `.worktrees/` \
         下对应的 worktree 分支有没有未合并的进度。",
        label = plan_label(view),
        done = view.done,
        total = view.total,
    );
    if let Some(path) = previous {
        s.push_str(&format!(
            "刚结束的会话是 `{}`，转录在 `{path}`，需要时从尾部往前读它的结论。",
            view.newest_owner
        ));
    }
    s.push_str(
        "\n\n然后按 Rule 4 的节奏直接做下一个 P，不用先问。被真实阻塞（等老板拍板、等外部条件、\
         缺登录/权限、需要真机）就不要硬干：能等的外部条件挂 `fleet__watch`，否则用 `fleet__plan` 的 \
         `snooze` 写清卡在哪，再用决策卡报给老板。",
    );
    s
}

/// Called when the boss presses 「结束任务」 on `session_id`'s card: if the
/// plan that session (or the newest hop of its handoff chain) was focused on is
/// done and the tree has a next plan in DFS order that nobody is on, spawn a
/// session for it now. Best-effort — every failure is logged, never raised,
/// because the caller is unblocking an agent waiting on the card.
pub fn continue_after_finish(session_id: &str) {
    // Its own switch, independent of the reviver's: the boss may want the
    // finish button to carry on while leaving orphaned plans alone, or not.
    if !crate::resume_triggers::ResumeTriggersConfig::load().finish_continue {
        return;
    }
    let Some(focus) = crate::task_review::task_sessions(session_id)
        .iter()
        .rev()
        .find_map(|s| crate::task_progress::read(s))
    else {
        return;
    };
    let ws = focus.workspace_path.trim_end_matches('/').to_string();
    let blocks = load_workspace_blocks(&ws);
    let Some((target, finished)) = finish_target(&blocks, &focus) else { return };
    let Some(block) = blocks.iter().find(|b| b.id.as_deref() == Some(target.as_str())) else {
        return;
    };
    if plan_snooze::active(&ws, &target).is_some() {
        return;
    }
    let others: Vec<(String, TaskProgressRecord)> = crate::task_progress::all_records()
        .into_iter()
        .filter(|(sid, r)| sid != session_id && r.workspace_path.trim_end_matches('/') == ws)
        .collect();
    let owners: HashSet<String> = others
        .iter()
        .filter(|(_, r)| r.plan_id == target)
        .map(|(sid, _)| sid.clone())
        .collect();
    let owner_list: Vec<String> = owners.iter().cloned().collect();
    let coverage = gather_coverage(&owners);
    if let Some(why) = coverage.reason(&owner_list) {
        crate::log_debug(&format!("finish continuation: {target} already covered ({why})"));
        return;
    }
    // Same gates the reviver applies before it spawns. Each one leaves the
    // plan to the reviver, which asks the boss or waits as it would anyway.
    let claimed: HashSet<String> = others.iter().map(|(_, r)| r.plan_id.clone()).collect();
    if finish_needs_go_ahead(&blocks, &target, &claimed) {
        crate::log_debug(&format!("finish continuation: {target} waits for the boss's go-ahead"));
        return;
    }
    let Some(state_file) = state_path() else { return };
    let state = load_state(&state_file).unwrap_or_default();
    if state.pause.is_some() {
        crate::log_debug(&format!("finish continuation: reviver paused, {target} not started"));
        return;
    }
    let running = state
        .plans
        .values()
        .filter_map(|s| s.revived_session_id.as_deref())
        .filter(|sid| coverage.alive.contains(*sid))
        .count();
    if running >= MAX_CONCURRENT {
        crate::log_debug(&format!(
            "finish continuation: {running} revived sessions running, {target} left to the reviver"
        ));
        return;
    }
    let (done, total) = pt::count_tasks(&block.body);
    let view = PlanView {
        workspace_path: ws,
        plan_id: target.clone(),
        title: pt::extract_plan_name(&block.body),
        done,
        total,
        next_task: pt::first_pending_task(&block.body),
        owners: owner_list,
        newest_owner: session_id.to_string(),
        boss_closed: None,
        needs_go_ahead: false,
    };
    let prompt = finish_prompt(&view, &finished, transcript_of(session_id).as_deref());
    match spawn_for_plan(&view, prompt, "接续", None) {
        Ok(sid) => crate::log_debug(&format!(
            "finish continuation: {sid} picks up {target} after {finished}"
        )),
        Err(e) => crate::log_debug(&format!("finish continuation: spawn for {target}: {e}")),
    }
}

fn build_pause_card(pause: &RevivePause) -> ElicitationRequest {
    let question = format!(
        "自动接续的任务一启动就鉴权失败，Fleet 已暂停自动接续。\n---\n\
         刚接着做的 `{sid}` 第一条请求就被拒：{reason}\n\n\
         这是账号层面的问题，再试多少次都会死在同一处，所以 Fleet 停下了所有任务的自动接续；\
         这次失败不算进「连续 3 次没推进」。\n\n\
         登录修好后要恢复吗？",
        sid = pause.session_id,
        reason = pause.reason,
    );
    ElicitationRequest {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: pause.session_id.clone(),
        workspace_name: "Fleet".to_string(),
        ai_title: Some("自动接续已暂停".to_string()),
        task: None,
        questions: vec![ElicitationQuestion {
            question,
            header: "接续已暂停".to_string(),
            options: vec![
                ElicitationOption {
                    label: OPT_RESUME.into(),
                    description: "解除暂停，没人推进的任务照常在 30 分钟后自动接着做".into(),
                    preview: None,
                },
                ElicitationOption {
                    label: OPT_TURN_OFF.into(),
                    description: "关掉设置里的自动接续，要用时再手动打开".into(),
                    preview: None,
                },
            ],
            multi_select: false,
        }],
        timestamp: chrono::Utc::now().to_rfc3339(),
        parked: false,
        turn_completion: false,
    }
}

/// Advance the pause by one tick: notice a revived session that died on an
/// account error, collect the boss's answer, (re-)raise the card. Returns
/// whether spawning is held back this tick.
fn tick_pause(state: &mut StateFile, now: u64, transcript: &dyn Fn(&str) -> Option<PathBuf>) -> bool {
    // Answer first, so "resume" takes effect in this very tick.
    if let Some(card) = state.pause.as_ref().and_then(|p| p.card_id.clone()) {
        if let Some(resp) = crate::elicitation::try_read_response(&card) {
            crate::elicitation::cleanup(&card);
            let answer = resp
                .answers
                .values()
                .map(|s| s.trim())
                .find(|s| !s.is_empty())
                .map(current_label);
            match (resp.declined, answer) {
                (true, _) => {
                    if let Some(p) = state.pause.as_mut() {
                        p.card_id = None;
                    }
                }
                (false, Some(OPT_TURN_OFF)) => {
                    state.pause = None;
                    if let Err(e) = (PlanReviveConfig { enabled: false }).save() {
                        crate::log_debug(&format!("plan revive: turn off: {e}"));
                    }
                    return true;
                }
                // Resume, or free text: the boss is back and wants it going.
                _ => state.pause = None,
            }
        } else if crate::elicitation::read_request(&card).is_none() {
            if let Some(p) = state.pause.as_mut() {
                p.card_id = None;
            }
        }
    }

    // A revived session that died on an account error: the error is the
    // account's, not the plan's, so give the attempt back.
    for st in state.plans.values_mut() {
        let Some(sid) = st.revived_session_id.clone() else { continue };
        let Some(reason) = transcript(&sid).and_then(|t| died_on_account_error(&t)) else {
            continue;
        };
        st.attempts = st.attempts.saturating_sub(1);
        st.revived_session_id = None;
        if state.pause.is_none() {
            crate::log_debug(&format!("plan revive: paused, {sid} died on: {reason}"));
            state.pause = Some(RevivePause { since_ms: now, session_id: sid, reason, ..Default::default() });
        }
    }

    let Some(pause) = state.pause.as_mut() else { return false };
    let due = pause.asked_ms.is_none_or(|t| now.saturating_sub(t) >= PAUSE_REASK_MS);
    if pause.card_id.is_none() && due {
        let card = build_pause_card(pause);
        match crate::elicitation::write_request(&card) {
            Ok(()) => {
                pause.card_id = Some(card.id);
                pause.asked_ms = Some(now);
            }
            Err(e) => crate::log_debug(&format!("plan revive: pause card: {e}")),
        }
    }
    true
}

fn build_card(view: &PlanView, kind: AskKind) -> ElicitationRequest {
    let pending = view.total.saturating_sub(view.done);
    let next = view.next_task.as_deref().map(step_text).unwrap_or("—");
    let (header, question, first) = match kind {
        AskKind::BossClosed => (
            "任务接续",
            format!(
                "「{label}」还剩 {pending} 步没做，要接着做吗？\n---\n\
                 你之前已经收掉了它（按了「结束任务」或标了「已完成」），所以 Fleet 没有自动接着做，先来问你。\n\n\
                 - 进度：{done}/{total} 步，下一步：{next}\n\n\
                 要接着做吗？",
                label = card_label(view),
                done = view.done,
                total = view.total,
            ),
            ElicitationOption {
                label: OPT_REVIVE.into(),
                description: "从下一步接着做".into(),
                preview: None,
            },
        ),
        AskKind::ExploreChild => (
            "任务接续",
            format!(
                "调研拆出来的「{label}」还没开工，要开始做吗？\n---\n\
                 它是一次调研得出的待办，还没有人开工。Fleet 不替你拍板开工，先来问你。\n\n\
                 - 进度：{done}/{total} 步，第一步：{next}\n\n\
                 要开始做吗？",
                label = card_label(view),
                done = view.done,
                total = view.total,
            ),
            ElicitationOption {
                label: OPT_REVIVE.into(),
                description: "从第一步开始做".into(),
                preview: None,
            },
        ),
        AskKind::Fruitless => (
            "接续无进展",
            format!(
                "「{label}」连续自动接续 {n} 次都没推进，已暂停 24 小时。\n---\n\
                 Fleet 为它接着做了 {n} 次，没有一次完成任何一步，所以先停手来问你。\n\n\
                 - 进度：{done}/{total} 步，下一步：{next}\n\n\
                 接下来怎么处理？",
                label = card_label(view),
                n = MAX_FRUITLESS,
                done = view.done,
                total = view.total,
            ),
            ElicitationOption {
                label: OPT_RETRY.into(),
                description: "解除暂停，马上再试一次".into(),
                preview: None,
            },
        ),
    };
    ElicitationRequest {
        id: uuid::Uuid::new_v4().to_string(),
        session_id: view.newest_owner.clone(),
        workspace_name: workspace_label(&view.workspace_path),
        ai_title: view.title.clone(),
        task: None,
        questions: vec![ElicitationQuestion {
            question,
            header: header.to_string(),
            options: vec![
                first,
                ElicitationOption {
                    label: OPT_WEEK.into(),
                    description: "7 天内不再自动接着做，也不再问".into(),
                    preview: None,
                },
                ElicitationOption {
                    label: OPT_FOREVER.into(),
                    description: "一直不再自动接着做，直到你手动恢复".into(),
                    preview: None,
                },
            ],
            multi_select: false,
        }],
        timestamp: chrono::Utc::now().to_rfc3339(),
        parked: false,
        turn_completion: false,
    }
}

// ── The tick ────────────────────────────────────────────────────────────────

/// How often a host actually runs a pass. One pass reads every recently used
/// workspace's TASKS.md and scans the process table (measured 2026-09-23:
/// ~5 s wall in a debug build over 18 candidate plans), and the grace window
/// is 30 minutes, so the 30 s ticker cadence would be pure waste.
const PASS_INTERVAL_MS: u64 = 5 * 60 * 1000;
/// A gap between passes longer than this is read as the machine asleep.
const SLEEP_GAP_MS: u64 = 3 * PASS_INTERVAL_MS;

/// Stop the orphan clocks for the time nobody could have worked: the whole
/// interval since the last pass when the machine is offline now, or the part
/// of a sleep-sized gap beyond one pass interval. Pushing each
/// `orphan_since_ms` forward by that much means a plan is revived only after
/// [`ORPHAN_GRACE_MS`] of time its owner could have used. Until this, a Mac
/// waking from an hour of sleep saw every orphan clock expired at once and
/// revived a plan whose owner was only waiting for the network: 2026-09-25
/// semgap-recount, predecessor 5f2a53c7 dead of ENOTFOUND at 08:47:51Z,
/// replacement a1520529 woken at 09:52:31Z, 25 seconds after the lid opened.
fn freeze_orphan_clocks(state: &mut StateFile, now: u64, online: bool) {
    let gap = state.last_pass_ms.map_or(0, |t| now.saturating_sub(t));
    state.last_pass_ms = Some(now);
    let lost = if !online {
        gap
    } else if gap > SLEEP_GAP_MS {
        gap - PASS_INTERVAL_MS
    } else {
        0
    };
    if lost == 0 {
        return;
    }
    for st in state.plans.values_mut() {
        if let Some(since) = st.orphan_since_ms.as_mut() {
            *since = since.saturating_add(lost).min(now);
        }
    }
}

static LAST_PASS_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
static PASS_RUNNING: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called from the hosts' 30 s tickers. Runs a pass at most every
/// [`PASS_INTERVAL_MS`], on its own thread so the ticker's other jobs are not
/// held up. Never blocks.
pub fn maybe_tick_in_background() {
    use std::sync::atomic::Ordering;
    let now = plan_snooze::now_ms();
    if now.saturating_sub(LAST_PASS_MS.load(Ordering::Relaxed)) < PASS_INTERVAL_MS {
        return;
    }
    if PASS_RUNNING.swap(true, Ordering::AcqRel) {
        return;
    }
    LAST_PASS_MS.store(now, Ordering::Relaxed);
    let spawned = std::thread::Builder::new()
        .name("plan-revive".into())
        .spawn(|| {
            tick();
            PASS_RUNNING.store(false, Ordering::Release);
        });
    if spawned.is_err() {
        PASS_RUNNING.store(false, Ordering::Release);
    }
}

/// Run one reviver pass. Cheap when nothing is pending; safe to call from
/// several processes at once (see the module docs).
pub fn tick() {
    if !PlanReviveConfig::load().enabled {
        return;
    }
    let Some(path) = state_path() else { return };
    crate::atomic_json::with_file_lock(&path, || tick_locked(&path));
}

fn load_workspace_blocks(ws: &str) -> Vec<pt::SourcedBlock> {
    let root = Path::new(ws);
    let main_root = pt::discover_main_checkout_root(root);
    let sources = pt::collect_task_sources(root, main_root.as_deref());
    let (raw, _) = pt::collect_from_sources(&sources, false);
    pt::dedup_blocks_keep_latest_mtime(raw)
}

fn tick_locked(path: &Path) {
    let Some(mut state) = load_state(path) else { return };
    let now = plan_snooze::now_ms();
    let records = crate::task_progress::all_records();
    // One pass over the chain store: a per-claim lookup re-reads every chain
    // file, and there are thousands of claims.
    let successors = crate::handoff::successor_index();
    let views = collect_views(
        &records,
        now,
        &|sid| successors.get(sid).cloned(),
        &closed_by_boss,
        &load_workspace_blocks,
    );

    // Answers first: a card resolved since the last tick may unlock a revival
    // in this same tick.
    for st in state.plans.values_mut() {
        let Some(card) = st.ask_card_id.clone() else { continue };
        let snooze = if let Some(resp) = crate::elicitation::try_read_response(&card) {
            let answer = resp.answers.values().map(|s| s.trim()).find(|s| !s.is_empty());
            let out = apply_answer(st, resp.declined, answer, now);
            crate::elicitation::cleanup(&card);
            match out {
                Some(Some(ms)) => Some((Some(ms), "老板在 Fleet 的询问卡上选择了静默")),
                Some(None) => Some((None, "老板在 Fleet 的询问卡上选择了不再管这个计划")),
                None => {
                    plan_snooze::unsnooze(&st.workspace_path, &st.plan_id);
                    None
                }
            }
        } else if crate::elicitation::read_request(&card).is_none() {
            // Withdrawn without an answer; back off instead of re-asking at once.
            st.ask_card_id = None;
            st.ask_kind = None;
            Some((Some(WITHDRAWN_SNOOZE_MS), "Fleet 的询问卡被撤回、没有得到答复"))
        } else {
            None
        };
        if let Some((ms, reason)) = snooze {
            let r = match ms {
                Some(ms) => plan_snooze::snooze(&st.workspace_path, &st.plan_id, ms, reason, "fleet"),
                None => plan_snooze::snooze_indefinitely(&st.workspace_path, &st.plan_id, reason, "fleet"),
            };
            if let Err(e) = r {
                crate::log_debug(&format!("plan revive: snooze {}: {e}", st.plan_id));
            }
        }
    }

    let paused = tick_pause(&mut state, now, &|sid| transcript_of(sid).map(PathBuf::from));

    let owners: HashSet<String> = views.iter().flat_map(|v| v.owners.iter().cloned()).collect();
    // While paused nothing is decided, so every plan's clock and counters stay
    // where the pause found them.
    if views.is_empty() || paused {
        state.last_pass_ms = Some(now);
        write_state(path, &state, &views);
        return;
    }
    // Offline, a revived session would die on its first request and the
    // owner could not have worked either: stop the clocks and spawn nothing.
    let online = crate::connectivity::is_online();
    freeze_orphan_clocks(&mut state, now, online);
    if !online {
        write_state(path, &state, &views);
        return;
    }
    let coverage = gather_coverage(&owners);
    let mut running = state
        .plans
        .values()
        .filter_map(|s| s.revived_session_id.as_deref())
        .filter(|sid| coverage.alive.contains(*sid))
        .count();

    for view in &views {
        let key = plan_snooze::plan_key(&view.workspace_path, &view.plan_id);
        let st = state.plans.entry(key).or_insert_with(|| PlanReviveState {
            workspace_path: view.workspace_path.clone(),
            plan_id: view.plan_id.clone(),
            done_at_last_revive: view.done,
            ..Default::default()
        });
        let covered = coverage.reason(&view.owners);
        let snoozed = plan_snooze::active(&view.workspace_path, &view.plan_id).is_some();
        match decide(view, covered.is_some(), snoozed, st, now, running < MAX_CONCURRENT) {
            Step::Idle => {}
            Step::Revive => match spawn_revival(view, st.boss_note.as_deref()) {
                Ok(sid) => {
                    crate::log_debug(&format!(
                        "plan revive: woke {sid} for {} in {}",
                        view.plan_id, view.workspace_path
                    ));
                    st.attempts += 1;
                    st.done_at_last_revive = view.done;
                    st.last_revive_ms = Some(now);
                    st.revived_session_id = Some(sid);
                    st.orphan_since_ms = None;
                    st.boss_approved = false;
                    st.boss_note = None;
                    running += 1;
                }
                Err(e) => {
                    // Count it: a spawn that can never succeed must still hit
                    // the fruitless cap instead of retrying every tick.
                    crate::log_debug(&format!("plan revive: spawn for {}: {e}", view.plan_id));
                    st.attempts += 1;
                    st.orphan_since_ms = Some(now);
                }
            },
            step @ (Step::AskBossClosed | Step::AskGoAhead | Step::GiveUp) => {
                let kind = match step {
                    Step::AskBossClosed => AskKind::BossClosed,
                    Step::AskGoAhead => AskKind::ExploreChild,
                    _ => AskKind::Fruitless,
                };
                if kind == AskKind::Fruitless {
                    let _ = plan_snooze::snooze(
                        &view.workspace_path,
                        &view.plan_id,
                        FRUITLESS_SNOOZE_MS,
                        "Fleet 连续唤醒 3 次都没有推进，自动静默并询问老板",
                        "fleet",
                    );
                }
                let card = build_card(view, kind);
                match crate::elicitation::write_request(&card) {
                    Ok(()) => {
                        st.ask_card_id = Some(card.id);
                        st.ask_kind = Some(kind);
                        st.orphan_since_ms = None;
                    }
                    Err(e) => crate::log_debug(&format!("plan revive: card for {}: {e}", view.plan_id)),
                }
            }
        }
    }
    write_state(path, &state, &views);
}

/// Persist, dropping state for plans that are no longer candidates (finished,
/// deleted, gone stale) unless a card of ours is still out for them.
fn write_state(path: &Path, state: &StateFile, views: &[PlanView]) {
    let live: HashSet<String> = views
        .iter()
        .map(|v| plan_snooze::plan_key(&v.workspace_path, &v.plan_id))
        .collect();
    let kept = StateFile {
        plans: state
            .plans
            .iter()
            .filter(|(k, s)| live.contains(*k) || s.ask_card_id.is_some())
            .map(|(k, s)| (k.clone(), s.clone()))
            .collect(),
        pause: state.pause.clone(),
        last_pass_ms: state.last_pass_ms,
    };
    match serde_json::to_vec_pretty(&kept) {
        Ok(bytes) => {
            if let Err(e) = crate::atomic_json::write_atomic(path, &bytes) {
                crate::log_debug(&format!("plan revive: write state: {e}"));
            }
        }
        Err(e) => crate::log_debug(&format!("plan revive: encode state: {e}")),
    }
}

// ── Dry run (for `fleet plan orphans`) ──────────────────────────────────────

/// One line of the dry-run report.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct OrphanReport {
    pub workspace_path: String,
    pub plan_id: String,
    pub done: u32,
    pub total: u32,
    pub newest_owner: String,
    /// `covered: <why>`, `snoozed: <reason>`, `closed by boss`, or `orphan`.
    pub verdict: String,
}

/// What the reviver would conclude right now for every candidate plan, without
/// touching any state.
pub fn dry_run() -> Vec<OrphanReport> {
    let now = plan_snooze::now_ms();
    let records = crate::task_progress::all_records();
    // One pass over the chain store: a per-claim lookup re-reads every chain
    // file, and there are thousands of claims.
    let successors = crate::handoff::successor_index();
    let views = collect_views(
        &records,
        now,
        &|sid| successors.get(sid).cloned(),
        &closed_by_boss,
        &load_workspace_blocks,
    );
    let owners: HashSet<String> = views.iter().flat_map(|v| v.owners.iter().cloned()).collect();
    let coverage = gather_coverage(&owners);
    let pause = state_path().and_then(|p| load_state(&p)).and_then(|s| s.pause);
    views
        .into_iter()
        .map(|v| {
            let verdict = if let Some(s) = plan_snooze::active(&v.workspace_path, &v.plan_id) {
                format!("snoozed: {}", snooze_summary(&s, now))
            } else if let Some(why) = coverage.reason(&v.owners) {
                format!("covered: {why}")
            } else if v.boss_closed == Some(BossClose::Abandoned) {
                "orphan, abandoned by boss (left alone)".to_string()
            } else if v.needs_go_ahead {
                "orphan, unclaimed explore deliverable (would ask first)".to_string()
            } else if v.boss_closed.is_some() {
                "orphan, closed by boss (would ask first)".to_string()
            } else if let Some(p) = &pause {
                format!("orphan, reviver paused ({})", p.reason)
            } else {
                "orphan".to_string()
            };
            OrphanReport {
                workspace_path: v.workspace_path,
                plan_id: v.plan_id,
                done: v.done,
                total: v.total,
                newest_owner: v.newest_owner,
                verdict,
            }
        })
        .collect()
}

pub fn snooze_summary(s: &PlanSnooze, now: u64) -> String {
    match s.until_ms {
        Some(u) => format!("{} (for {}m more)", s.reason, u.saturating_sub(now) / 60_000),
        None => format!("{} (indefinitely)", s.reason),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const H: u64 = 3600 * 1000;

    fn rec(ws: &str, plan: &str, updated: u64) -> TaskProgressRecord {
        TaskProgressRecord {
            workspace_path: ws.into(),
            plan_id: plan.into(),
            current_task: None,
            updated,
            backtracked_from: None,
        }
    }

    fn block(id: &str, parent: Option<&str>, body: &str) -> pt::SourcedBlock {
        pt::SourcedBlock {
            id: Some(id.into()),
            body: body.into(),
            source: PathBuf::from("/w/TASKS.md"),
            mtime: std::time::UNIX_EPOCH,
            parent: parent.map(str::to_string),
            kind: pt::PlanKind::default(),
        }
    }

    const PENDING: &str = "**Plan:** t\n\n- [x] **P1** — a\n- [ ] **P2** — b\n";
    const DONE: &str = "**Plan:** t\n\n- [x] **P1** — a\n";

    fn views(
        records: &[(String, TaskProgressRecord)],
        blocks: Vec<pt::SourcedBlock>,
        now: u64,
    ) -> Vec<PlanView> {
        collect_views(records, now, &|_| None, &|_| None, &|_| blocks.clone())
    }

    /// Coverage in which exactly `alive` are running.
    fn alive(ids: &'static [&'static str]) -> impl Fn(&HashSet<String>) -> Coverage {
        move |_| Coverage {
            alive: ids.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    /// The backtrack's claim view: a plan counts when a live session other
    /// than the asking one is on it, directly or through the reviver's
    /// borrowed-ancestor view; the asker's own claim never does.
    #[test]
    fn attended_by_others_counts_live_claimants_except_me() {
        let now = 100 * 24 * H;
        let blocks = vec![
            block("par", None, PENDING),
            block("a", Some("par"), DONE),
            block("b", Some("par"), PENDING),
        ];
        let records = vec![
            ("A".to_string(), rec("/w", "a", now - H)),
            ("B".to_string(), rec("/w", "b", now - H)),
        ];
        let got = attended_by_others(&records, &blocks, now, &|_| None, &|_| None, &alive(&["A", "B"]), "A");
        assert_eq!(got, HashSet::from(["b".to_string()]));
        // B asking: its own claim on `b` is not "someone else", and A's claim
        // on the finished `a` counts but is harmless.
        let got = attended_by_others(&records, &blocks, now, &|_| None, &|_| None, &alive(&["A", "B"]), "B");
        assert!(!got.contains("b"), "{got:?}");
        // A dead claimant covers nothing.
        let got = attended_by_others(&records, &blocks, now, &|_| None, &|_| None, &alive(&["A"]), "A");
        assert!(got.is_empty(), "{got:?}");
    }

    /// A child plan nobody claimed yet borrows its parent's claimant, as the
    /// reviver does: a live main conversation on the parent covers it.
    #[test]
    fn attended_by_others_sees_an_unclaimed_child_through_its_parent() {
        let now = 100 * 24 * H;
        let blocks = vec![
            block("par", None, DONE),
            block("a", Some("par"), DONE),
            block("b", Some("par"), PENDING),
        ];
        let records = vec![
            ("M".to_string(), rec("/w", "par", now - H)),
            ("A".to_string(), rec("/w", "a", now - H)),
        ];
        let got = attended_by_others(&records, &blocks, now, &|_| None, &|_| None, &alive(&["M", "A"]), "A");
        assert!(got.contains("b"), "{got:?}");
        // The main conversation itself asking finds nobody else on `b`.
        let got = attended_by_others(&records, &blocks, now, &|_| None, &|_| None, &alive(&["M", "A"]), "M");
        assert!(!got.contains("b"), "{got:?}");
    }

    /// Main conversation M walks child plans `a` and `b` of `par`; a live
    /// sub-task S dispatched to step P2 of `par` has its focus on `par`. S is
    /// working a step, not `par`'s tree: neither `par` nor the unstarted `b`
    /// is someone else's, so M, done with `a`, is sent on to `b`.
    #[test]
    fn a_step_subtask_on_the_parent_does_not_claim_its_children() {
        let now = 100 * 24 * H;
        let blocks = vec![
            block("par", None, "**Plan:** p\n\n- [x] **P1** — x\n- [ ] **P2** — s's step\n"),
            block("a", Some("par"), DONE),
            block("b", Some("par"), PENDING),
        ];
        let records = vec![
            ("M".to_string(), rec("/w", "a", now - H)),
            ("S".to_string(), rec("/w", "par", now - H)),
        ];
        let assigned = |sid: &str| (sid == "S").then(|| ("par".to_string(), "P2".to_string()));
        let got =
            attended_by_others(&records, &blocks, now, &|_| None, &assigned, &alive(&["M", "S"]), "M");
        assert!(got.is_empty(), "{got:?}");
        let t = pt::next_plan_in_tree_avoiding(&blocks, "a", &|id| got.contains(id)).unwrap();
        assert_eq!(t.plan_id, "b");
        // Before the fix (no assignment known) S's focus claimed `par` and,
        // through the borrowed claim, `b` — and M was let go.
        let old =
            attended_by_others(&records, &blocks, now, &|_| None, &|_| None, &alive(&["M", "S"]), "M");
        assert!(old.contains("b") && old.contains("par"), "{old:?}");
        // A handoff successor of S carries the same assignment, read off the
        // line root, so its focus is no claim either.
        let records = vec![
            ("M".to_string(), rec("/w", "a", now - H)),
            ("S2".to_string(), rec("/w", "par", now - H)),
        ];
        let notes = |sid: &str| (sid == "S").then(|| ("par".to_string(), "P2".to_string()));
        let via_line = |sid: &str| {
            crate::task_model::assignment_with(sid, &|_| Some("S".to_string()), &notes)
        };
        let got =
            attended_by_others(&records, &blocks, now, &|_| None, &via_line, &alive(&["M", "S2"]), "M");
        assert!(got.is_empty(), "{got:?}");
    }

    /// M walks `par`'s child plans while a live sub-task S works `par` P2 with
    /// its focus on `par`. Once M has finished `a` and `b`, the only open box
    /// left is S's step: M is not pointed at it and may end its turn (it has
    /// the watch on S to wait with). Before, M was sent to `par` P2.
    #[test]
    fn the_main_conversation_is_not_sent_to_a_step_a_live_subtask_is_on() {
        let now = 100 * 24 * H;
        let blocks = vec![
            block("par", None, "**Plan:** p\n\n- [x] **P1** — x\n- [ ] **P2** — s's step\n"),
            block("a", Some("par"), DONE),
            block("b", Some("par"), DONE),
        ];
        let records = vec![
            ("M".to_string(), rec("/w", "b", now - H)),
            ("S".to_string(), rec("/w", "par", now - H)),
        ];
        let assigned = |sid: &str| (sid == "S").then(|| ("par".to_string(), "P2".to_string()));
        let held =
            held_by_others_in(&records, &blocks, now, &|_| None, &assigned, &alive(&["M", "S"]), "M");
        assert_eq!(held.steps, HashSet::from([("par".to_string(), "P2".to_string())]));
        assert!(held.plans.is_empty(), "{held:?}");
        let walked = pt::without_held_steps(blocks.clone(), &|p, s| {
            held.steps.contains(&(p.to_string(), s.to_string()))
        });
        assert_eq!(pt::next_plan_in_tree_avoiding(&walked, "b", &|id| held.plans.contains(id)), None);
        // What M got before.
        let old = pt::next_plan_in_tree_avoiding(&blocks, "b", &|id| held.plans.contains(id)).unwrap();
        assert_eq!(old.plan_id, "par");
        // Another open step of `par` is still M's to do.
        let blocks = vec![
            block("par", None, "**Plan:** p\n\n- [ ] **P2** — s's step\n- [ ] **P3** — mine\n"),
            block("b", Some("par"), DONE),
        ];
        let walked = pt::without_held_steps(blocks, &|p, s| p == "par" && s == "P2");
        let t = pt::next_plan_in_tree_avoiding(&walked, "b", &|_| false).unwrap();
        assert_eq!(t.next_task.as_deref(), Some("**P3** — mine"));
        // A dead S holds nothing.
        let held = held_by_others_in(&records, &[], now, &|_| None, &assigned, &alive(&["M"]), "M");
        assert_eq!(held, HeldByOthers::default());
        // S asking about itself holds nothing either.
        let held =
            held_by_others_in(&records, &[], now, &|_| None, &assigned, &alive(&["M", "S"]), "S");
        assert!(held.steps.is_empty(), "{held:?}");
    }

    /// S's step is "run child plan `b`" and S kept its focus on `par` instead
    /// of resuming `b`. M, done with `a`, is not sent into `b`; a child plan
    /// the step does not name is still M's.
    #[test]
    fn the_main_conversation_does_not_walk_into_the_plan_a_subtasks_step_names() {
        let now = 100 * 24 * H;
        let blocks = vec![
            block("par", None, "**Plan:** p\n\n- [ ] **P2** — 执行子计划 `b`\n"),
            block("a", Some("par"), DONE),
            block("b", Some("par"), PENDING),
            block("c", Some("par"), PENDING),
        ];
        let records = vec![
            ("M".to_string(), rec("/w", "a", now - H)),
            ("S".to_string(), rec("/w", "par", now - H)),
        ];
        let assigned = |sid: &str| (sid == "S").then(|| ("par".to_string(), "P2".to_string()));
        let held =
            held_by_others_in(&records, &blocks, now, &|_| None, &assigned, &alive(&["M", "S"]), "M");
        assert_eq!(held.plans, HashSet::from(["b".to_string()]));
        let t = pt::next_plan_in_tree_avoiding(&blocks, "a", &|id| held.plans.contains(id)).unwrap();
        assert_eq!(t.plan_id, "c");
        // With `c` done too, nothing is left for M.
        let blocks = vec![
            block("par", None, "**Plan:** p\n\n- [ ] **P2** — 执行子计划 `b`\n"),
            block("a", Some("par"), DONE),
            block("b", Some("par"), PENDING),
        ];
        let held =
            held_by_others_in(&records, &blocks, now, &|_| None, &assigned, &alive(&["M", "S"]), "M");
        let walked = pt::without_held_steps(blocks, &|p, s| {
            held.steps.contains(&(p.to_string(), s.to_string()))
        });
        assert_eq!(pt::next_plan_in_tree_avoiding(&walked, "a", &|id| held.plans.contains(id)), None);
        // A handoff successor of S that is alive keeps the hold.
        let succ = |sid: &str| (sid == "S").then(|| "S2".to_string());
        let held =
            held_by_others_in(&records, &[], now, &succ, &assigned, &alive(&["M", "S2"]), "M");
        assert!(held.steps.contains(&("par".to_string(), "P2".to_string())), "{held:?}");
    }

    /// Regression guard: M alone, with a dead claimant on `par`, still goes on
    /// to `b`.
    #[test]
    fn a_dead_claimant_on_the_parent_does_not_hold_the_main_conversation() {
        let now = 100 * 24 * H;
        let blocks = vec![
            block("par", None, "**Plan:** p\n\n- [x] **P1** — x\n- [ ] **P4** — tail\n"),
            block("a", Some("par"), DONE),
            block("b", Some("par"), PENDING),
        ];
        let records = vec![
            ("M".to_string(), rec("/w", "a", now - H)),
            ("D".to_string(), rec("/w", "par", now - H)),
        ];
        let got = attended_by_others(&records, &blocks, now, &|_| None, &|_| None, &alive(&["M"]), "M");
        let t = pt::next_plan_in_tree_avoiding(&blocks, "a", &|id| got.contains(id)).unwrap();
        assert_eq!(t.plan_id, "b");
    }

    #[test]
    fn stale_and_unclaimed_plans_are_out_of_scope() {
        let now = 100 * 24 * H;
        let records = vec![
            ("s-old".to_string(), rec("/w", "old", now - 8 * 24 * H)),
            ("s-new".to_string(), rec("/w", "fresh", now - H)),
        ];
        let v = views(
            &records,
            vec![block("old", None, PENDING), block("fresh", None, PENDING), block("never", None, PENDING)],
            now,
        );
        let ids: Vec<_> = v.iter().map(|v| v.plan_id.as_str()).collect();
        assert_eq!(ids, vec!["fresh"]);
    }

    #[test]
    fn sleep_and_offline_time_do_not_count_toward_the_orphan_grace() {
        let min = 60 * 1000;
        let mut state = StateFile::default();
        state.plans.insert("k".into(), PlanReviveState { orphan_since_ms: Some(0), ..Default::default() });
        state.last_pass_ms = Some(10 * min);
        // semgap-recount shape: orphaned, then an hour asleep. The first pass
        // after waking must not find the grace already spent.
        freeze_orphan_clocks(&mut state, 75 * min, true);
        let since = state.plans["k"].orphan_since_ms.unwrap();
        assert_eq!(since, 60 * min, "only one pass interval of the gap counts");
        assert!(75 * min - since < ORPHAN_GRACE_MS);
        // Normal cadence: the clock runs.
        freeze_orphan_clocks(&mut state, 80 * min, true);
        assert_eq!(state.plans["k"].orphan_since_ms, Some(60 * min));
        // Offline: the whole interval is lost, and the clock never passes now.
        freeze_orphan_clocks(&mut state, 85 * min, false);
        assert_eq!(state.plans["k"].orphan_since_ms, Some(65 * min));
        state.plans.get_mut("k").unwrap().orphan_since_ms = Some(88 * min);
        freeze_orphan_clocks(&mut state, 90 * min, false);
        assert_eq!(state.plans["k"].orphan_since_ms, Some(90 * min));
        assert_eq!(state.last_pass_ms, Some(90 * min));
        // First pass ever: nothing to measure.
        let mut fresh = StateFile::default();
        fresh.plans.insert("k".into(), PlanReviveState { orphan_since_ms: Some(0), ..Default::default() });
        freeze_orphan_clocks(&mut fresh, 999 * min, true);
        assert_eq!(fresh.plans["k"].orphan_since_ms, Some(0));
    }

    #[test]
    fn finish_continues_after_plan_check_moved_the_focus() {
        // The session ticks a's last box; `plan check` moves its focus to b.
        // The boss then presses finish: a is done, so b must be picked up.
        let tree = vec![
            block("root", None, PENDING),
            block("a", Some("root"), DONE),
            block("b", Some("root"), PENDING),
        ];
        let mut moved = rec("/w", "b", 0);
        moved.backtracked_from = Some("a".into());
        assert_eq!(finish_target(&tree, &moved), Some(("b".into(), "a".into())));
        // Focus the session set itself on an unfinished plan: ask first, as before.
        assert_eq!(finish_target(&tree, &rec("/w", "b", 0)), None);
        // Focus still on the finished plan (no backtrack happened).
        assert_eq!(finish_target(&tree, &rec("/w", "a", 0)), Some(("b".into(), "a".into())));
        // The boss re-opened a box of the finished plan: nothing continues.
        let reopened = vec![block("root", None, PENDING), block("a", Some("root"), PENDING), block("b", Some("root"), PENDING)];
        assert_eq!(finish_target(&reopened, &moved), None);
    }

    #[test]
    fn finish_waits_for_go_ahead_under_an_explore_plan() {
        let mut explore = block("probe", None, DONE);
        explore.kind = pt::PlanKind::Explore;
        let tree = vec![explore, block("fix", Some("probe"), PENDING), block("fix2", Some("fix"), PENDING)];
        let none = HashSet::new();
        // The explore plan's derived child, never started: the boss reads it first.
        assert!(finish_needs_go_ahead(&tree, "fix", &none));
        assert!(finish_needs_go_ahead(&tree, "fix2", &none));
        // Someone is already on it, or on a plan between it and the explore plan.
        assert!(!finish_needs_go_ahead(&tree, "fix", &HashSet::from(["fix".to_string()])));
        assert!(!finish_needs_go_ahead(&tree, "fix2", &HashSet::from(["fix".to_string()])));
        // A plain exec tree needs no go-ahead.
        let exec = vec![block("root", None, PENDING), block("a", Some("root"), PENDING)];
        assert!(!finish_needs_go_ahead(&exec, "a", &none));
    }

    #[test]
    fn finish_continues_the_tree_in_dfs_order() {
        // root ── a (done) ── a1 (done)
        //      ├─ b (done) ── b1 (pending) ── b1x (pending)
        //      └─ c (pending)
        let tree = vec![
            block("root", None, PENDING),
            block("a", Some("root"), DONE),
            block("a1", Some("a"), DONE),
            block("b", Some("root"), DONE),
            block("b1", Some("b"), PENDING),
            block("b1x", Some("b1"), PENDING),
            block("c", Some("root"), PENDING),
        ];
        // Climbs past a finished parent, descends into the first pending
        // sibling subtree, deepest plan first.
        assert_eq!(next_plan_after(&tree, "a1").as_deref(), Some("b1x"));
        // A finished plan's own pending children come before anything above it.
        assert_eq!(next_plan_after(&tree, "b").as_deref(), Some("b1x"));
        // A plan with boxes still open does not continue anywhere.
        assert_eq!(next_plan_after(&tree, "c"), None);

        // Only the root's own tasks left: continue on the root.
        let rest = vec![block("root", None, PENDING), block("a", Some("root"), DONE)];
        assert_eq!(next_plan_after(&rest, "a").as_deref(), Some("root"));
        // Whole tree done, and an unrelated top-level plan is not "next".
        let done = vec![
            block("root", None, DONE),
            block("a", Some("root"), DONE),
            block("other", None, PENDING),
        ];
        assert_eq!(next_plan_after(&done, "a"), None);
        // Parent cycle terminates.
        let cyc = vec![block("x", Some("y"), DONE), block("y", Some("x"), DONE)];
        assert_eq!(next_plan_after(&cyc, "x"), None);
    }

    #[test]
    fn completed_plans_are_ignored() {
        let now = 10 * H;
        let records = vec![("s".to_string(), rec("/w", "p", now - H))];
        assert!(views(&records, vec![block("p", None, DONE)], now).is_empty());
    }

    #[test]
    fn parent_with_pending_child_defers_to_the_child_and_child_owners_count() {
        let now = 10 * H;
        let records = vec![
            ("s-parent".to_string(), rec("/w", "parent", now - 2 * H)),
            ("s-child".to_string(), rec("/w", "child", now - H)),
        ];
        let v = views(
            &records,
            vec![block("parent", None, PENDING), block("child", Some("parent"), PENDING)],
            now,
        );
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].plan_id, "child");

        // Child done: the parent is the edge, and the child's claimant covers it.
        let v = views(
            &records,
            vec![block("parent", None, PENDING), block("child", Some("parent"), DONE)],
            now,
        );
        assert_eq!(v.len(), 1);
        assert_eq!(v[0].plan_id, "parent");
        assert_eq!(v[0].owners, vec!["s-child".to_string(), "s-parent".to_string()]);
        assert_eq!(v[0].newest_owner, "s-child");
    }

    #[test]
    fn unclaimed_pending_child_inherits_the_nearest_claimed_ancestor() {
        // Nobody ever claimed `c1`/`c2`, so they have no owners of their own,
        // and `parent` is skipped because it has a pending descendant. Without
        // the fallback the whole tree is invisible to the reviver.
        let now = 10 * H;
        let records = vec![("s-parent".to_string(), rec("/w", "parent", now - H))];
        let v = views(
            &records,
            vec![
                block("parent", None, PENDING),
                block("c1", Some("parent"), PENDING),
                block("c2", Some("parent"), PENDING),
            ],
            now,
        );
        // Only the first unclaimed child borrows the claim, so one ancestor
        // never fans out into several revived sessions at once.
        let ids: Vec<_> = v.iter().map(|v| v.plan_id.as_str()).collect();
        assert_eq!(ids, vec!["c1"]);
        assert_eq!(v[0].owners, vec!["s-parent".to_string()]);
        assert_eq!(v[0].newest_owner, "s-parent");

        // A child with a claim of its own keeps it; its unclaimed sibling
        // still falls back to the parent.
        let records = vec![
            ("s-parent".to_string(), rec("/w", "parent", now - 2 * H)),
            ("s-c1".to_string(), rec("/w", "c1", now - H)),
        ];
        let v = views(
            &records,
            vec![
                block("parent", None, PENDING),
                block("c1", Some("parent"), PENDING),
                block("c2", Some("parent"), PENDING),
            ],
            now,
        );
        let got: Vec<_> = v.iter().map(|v| (v.plan_id.as_str(), v.newest_owner.as_str())).collect();
        assert_eq!(got, vec![("c1", "s-c1"), ("c2", "s-parent")]);
    }

    #[test]
    fn handoff_successors_join_the_owners_and_become_newest() {
        let now = 10 * H;
        let records = vec![("s1".to_string(), rec("/w", "p", now - H))];
        let blocks = vec![block("p", None, PENDING)];
        let v = collect_views(
            &records,
            now,
            &|sid| (sid == "s1").then(|| "s2".to_string()),
            &|sid| (sid == "s2").then_some(BossClose::Finished),
            &|_| blocks.clone(),
        );
        assert_eq!(v[0].owners, vec!["s1".to_string(), "s2".to_string()]);
        assert_eq!(v[0].newest_owner, "s2");
        assert_eq!(v[0].boss_closed, Some(BossClose::Finished));
    }

    #[test]
    fn coverage_names_the_first_reason_found() {
        let mut c = Coverage::default();
        let owners = vec!["aaaaaaaa-1".to_string(), "bbbbbbbb-2".to_string()];
        assert_eq!(c.reason(&owners), None);
        c.watching.insert("bbbbbbbb-2".into());
        assert_eq!(c.reason(&owners).unwrap(), "session bbbbbbbb owns a live watch");
        c.alive.insert("aaaaaaaa-1".into());
        assert_eq!(c.reason(&owners).unwrap(), "session aaaaaaaa is running");
    }

    fn attendance(
        records: &[(String, TaskProgressRecord)],
        blocks: &[pt::SourcedBlock],
        now: u64,
        cov: impl Fn(&mut Coverage),
        state: Option<PlanReviveState>,
        closed: &[&str],
    ) -> WorkspaceAttendance {
        resolve_attendance(
            records,
            blocks,
            now,
            &|_| None,
            &|sid| closed.contains(&sid).then_some(BossClose::Finished),
            &|_| {
                let mut c = Coverage::default();
                cov(&mut c);
                c
            },
            &|_| state.clone(),
            &|_| false,
            true,
        )
    }

    #[test]
    fn attendance_names_the_covering_session_and_its_cover() {
        let now = 100 * H;
        let records = vec![
            ("s-parent".to_string(), rec("/w", "root", now - 2 * H)),
            ("s-child".to_string(), rec("/w", "child", now - H)),
        ];
        let blocks = [block("root", None, PENDING), block("child", Some("root"), PENDING)];
        let a = attendance(&records, &blocks, now, |c| {
            c.watching.insert("s-child".into());
        }, None, &[]);
        let child = &a.plans["child"];
        assert_eq!((child.session_id.as_str(), child.state), ("s-child", AttendanceState::Watching));
        // The parent's own claimant is gone, but the parent is not the live
        // edge, so the reviver has no outlook for it.
        assert_eq!(a.plans["root"].state, AttendanceState::Idle);
        assert!(a.outlook.is_empty());
    }

    #[test]
    fn a_relayed_claim_follows_the_successor_to_its_own_plan() {
        let now = 100 * H;
        let records = vec![
            ("s-old".to_string(), rec("/w", "first", now - 3 * H)),
            ("s-new".to_string(), rec("/w", "second", now - H)),
        ];
        let blocks = [block("first", None, DONE), block("second", None, PENDING)];
        let a = resolve_attendance(
            &records,
            &blocks,
            now,
            &|sid| (sid == "s-old").then(|| "s-new".to_string()),
            &|_| None,
            &|_| {
                let mut c = Coverage::default();
                c.alive.insert("s-new".into());
                c
            },
            &|_| None,
            &|_| false,
            true,
        );
        assert_eq!(a.plans["second"].state, AttendanceState::Running);
        assert!(!a.plans.contains_key("first"), "s-new moved on; it is not on `first`");
    }

    #[test]
    fn uncovered_live_edge_gets_a_revive_outlook() {
        let now = 100 * H;
        let records = vec![("s1".to_string(), rec("/w", "p", now - H))];
        let blocks = [block("p", None, PENDING)];
        let since = PlanReviveState { orphan_since_ms: Some(now - 60_000), ..Default::default() };
        let a = attendance(&records, &blocks, now, |_| {}, Some(since), &[]);
        assert_eq!(a.plans["p"].state, AttendanceState::Idle);
        assert_eq!(a.outlook["p"], ReviveOutlook::Revive { at: now - 60_000 + ORPHAN_GRACE_MS });

        let a = attendance(&records, &blocks, now, |_| {}, None, &["s1"]);
        assert_eq!(a.plans["p"].state, AttendanceState::BossClosed);
        assert_eq!(a.outlook["p"], ReviveOutlook::AskBoss);
    }

    #[test]
    fn old_claims_are_stale_and_get_no_outlook() {
        let now = 100 * 24 * H;
        let records = vec![("s1".to_string(), rec("/w", "p", now - 8 * 24 * H))];
        let a = attendance(&records, &[block("p", None, PENDING)], now, |_| {}, None, &[]);
        assert_eq!(a.plans["p"].state, AttendanceState::Stale);
        assert!(a.outlook.is_empty());
    }

    #[test]
    fn worktree_records_count_for_their_main_checkout() {
        assert!(in_workspace("/w/", "/w"));
        assert!(in_workspace("/w/.worktrees/x", "/w"));
        assert!(!in_workspace("/w2", "/w"));
    }

    fn view(done: u32, boss_closed: bool) -> PlanView {
        let boss_closed = boss_closed.then_some(BossClose::Finished);
        PlanView {
            workspace_path: "/w".into(),
            plan_id: "p".into(),
            title: None,
            done,
            total: 5,
            next_task: None,
            owners: vec!["s".into()],
            newest_owner: "s".into(),
            boss_closed,
            needs_go_ahead: false,
        }
    }

    #[test]
    fn a_done_mark_in_the_session_list_counts_as_closed_by_boss() {
        use crate::session_mark::SessionMark;
        let root = tempfile::tempdir().unwrap();
        let (outcomes, marks) = (root.path().join("outcome"), root.path().join("mark"));
        assert_eq!(closed_by_boss_in(&outcomes, &marks, "s"), None);
        crate::session_mark::set_mark_in(&marks, "s", "/w", Some(SessionMark::Pending)).unwrap();
        assert_eq!(closed_by_boss_in(&outcomes, &marks, "s"), None, "a pending mark is not a close");
        crate::session_mark::set_mark_in(&marks, "s", "/w", Some(SessionMark::Done)).unwrap();
        assert_eq!(closed_by_boss_in(&outcomes, &marks, "s"), Some(BossClose::Finished));
        crate::task_outcome::set_outcome_in(
            &outcomes,
            "t",
            "/w",
            Some(crate::task_outcome::TaskOutcome::Abandoned),
            "card",
            false,
        )
        .unwrap();
        // The terminal button also stamps a Done mark; the abandon still wins.
        crate::session_mark::set_mark_in(&marks, "t", "/w", Some(SessionMark::Done)).unwrap();
        assert_eq!(closed_by_boss_in(&outcomes, &marks, "t"), Some(BossClose::Abandoned));
    }

    #[test]
    fn abandoned_plans_are_left_alone() {
        let mut st = PlanReviveState::default();
        let mut v = view(1, false);
        v.boss_closed = Some(BossClose::Abandoned);
        decide(&v, false, false, &mut st, 0, true);
        assert_eq!(decide(&v, false, false, &mut st, 3 * ORPHAN_GRACE_MS, true), Step::Idle);
        assert_eq!(st.orphan_since_ms, None, "no orphan clock runs for it");

        let now = 100 * H;
        let records = vec![("s1".to_string(), rec("/w", "p", now - H))];
        let a = resolve_attendance(
            &records,
            &[block("p", None, PENDING)],
            now,
            &|_| None,
            &|_| Some(BossClose::Abandoned),
            &|_| Coverage::default(),
            &|_| None,
            &|_| false,
            true,
        );
        assert_eq!(a.plans["p"].state, AttendanceState::BossClosed);
        assert!(a.outlook.is_empty(), "no revive or ask outlook");
    }

    #[test]
    fn an_unclaimed_explore_deliverable_asks_before_starting() {
        let now = 100 * H;
        let records = vec![("s-x".to_string(), rec("/w", "x", now - H))];
        let mut x = block("x", None, DONE);
        x.kind = pt::PlanKind::Explore;
        let blocks = vec![x, block("impl", Some("x"), PENDING)];
        let v = views(&records, blocks.clone(), now);
        assert_eq!(v.len(), 1);
        assert_eq!((v[0].plan_id.as_str(), v[0].needs_go_ahead), ("impl", true));

        let mut st = PlanReviveState::default();
        decide(&v[0], false, false, &mut st, 0, true);
        assert_eq!(decide(&v[0], false, false, &mut st, ORPHAN_GRACE_MS, true), Step::AskGoAhead);
        st.ask_card_id = Some("c".into());
        st.ask_kind = Some(AskKind::ExploreChild);
        assert_eq!(apply_answer(&mut st, false, Some(OPT_REVIVE), ORPHAN_GRACE_MS), None);
        assert_eq!(decide(&v[0], false, false, &mut st, ORPHAN_GRACE_MS, true), Step::Revive);

        // Once somebody has claimed it, it is ordinary work.
        let mut claimed = records.clone();
        claimed.push(("s-i".to_string(), rec("/w", "impl", now - H)));
        assert!(!views(&claimed, blocks.clone(), now)[0].needs_go_ahead);
        // An exec parent lends its claim without any ask.
        let exec = vec![block("x", None, DONE), block("impl", Some("x"), PENDING)];
        assert!(!views(&records, exec, now)[0].needs_go_ahead);
    }

    #[test]
    fn revives_only_after_the_grace_window() {
        let mut st = PlanReviveState::default();
        let v = view(1, false);
        assert_eq!(decide(&v, false, false, &mut st, 0, true), Step::Idle);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS - 1, true), Step::Idle);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS, true), Step::Revive);
    }

    #[test]
    fn coverage_or_snooze_resets_the_orphan_clock() {
        let mut st = PlanReviveState::default();
        let v = view(1, false);
        decide(&v, false, false, &mut st, 0, true);
        assert_eq!(decide(&v, true, false, &mut st, ORPHAN_GRACE_MS, true), Step::Idle);
        assert_eq!(st.orphan_since_ms, None);
        decide(&v, false, false, &mut st, ORPHAN_GRACE_MS + 1, true);
        assert_eq!(decide(&v, false, true, &mut st, 3 * ORPHAN_GRACE_MS, true), Step::Idle);
        assert_eq!(st.orphan_since_ms, None);
    }

    #[test]
    fn no_free_slot_waits_without_losing_the_clock() {
        let mut st = PlanReviveState::default();
        let v = view(1, false);
        decide(&v, false, false, &mut st, 0, true);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS, false), Step::Idle);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS + 1, true), Step::Revive);
    }

    #[test]
    fn boss_closed_plans_ask_instead_of_reviving_until_approved() {
        let mut st = PlanReviveState::default();
        let v = view(1, true);
        decide(&v, false, false, &mut st, 0, true);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS, true), Step::AskBossClosed);
        st.ask_card_id = Some("c".into());
        st.ask_kind = Some(AskKind::BossClosed);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS * 2, true), Step::Idle);
        let snooze = apply_answer(&mut st, false, Some(OPT_REVIVE), ORPHAN_GRACE_MS * 3);
        assert_eq!(snooze, None);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS * 3, true), Step::Revive);
    }

    #[test]
    fn fruitless_revivals_give_up_and_progress_resets_the_count() {
        let mut st = PlanReviveState { attempts: MAX_FRUITLESS, done_at_last_revive: 1, ..Default::default() };
        let v = view(1, false);
        decide(&v, false, false, &mut st, 0, true);
        assert_eq!(decide(&v, false, false, &mut st, ORPHAN_GRACE_MS, true), Step::GiveUp);

        // A ticked box since the last revival wipes the slate.
        let v2 = view(2, false);
        assert_eq!(decide(&v2, false, false, &mut st, ORPHAN_GRACE_MS, true), Step::Revive);
        assert_eq!(st.attempts, 0);
    }

    #[test]
    fn pre_rename_labels_map_to_their_current_options() {
        let mut st = PlanReviveState::default();
        assert_eq!(apply_answer(&mut st, false, Some("静默 7 天"), 0), Some(Some(WEEK_MS)));
        assert!(!st.boss_approved);
        assert_eq!(apply_answer(&mut st, false, Some("别再管这个计划"), 0), Some(None));
        assert!(!st.boss_approved);
        assert_eq!(apply_answer(&mut st, false, Some(" 起新会话继续 "), 10 * ORPHAN_GRACE_MS), None);
        assert!(st.boss_approved);
        assert_eq!(st.boss_note, None, "an old label must not be kept as a free-text note");
        let mut st = PlanReviveState::default();
        assert_eq!(apply_answer(&mut st, false, Some("再唤醒一次"), 10 * ORPHAN_GRACE_MS), None);
        assert_eq!(st.boss_note, None);
        assert_eq!(current_label("关闭自动唤醒"), OPT_TURN_OFF);
        assert_eq!(current_label("登录已修好，恢复唤醒"), OPT_RESUME);
        assert_eq!(current_label("随便写点"), "随便写点");
    }

    #[test]
    fn answers_map_to_snoozes_or_a_retry() {
        let mut st = PlanReviveState { ask_card_id: Some("c".into()), ask_kind: Some(AskKind::Fruitless), attempts: 3, ..Default::default() };
        assert_eq!(apply_answer(&mut st, false, Some(OPT_RETRY), 10 * ORPHAN_GRACE_MS), None);
        assert_eq!(st.attempts, MAX_FRUITLESS - 1);
        assert_eq!(st.ask_card_id, None);

        let mut st = PlanReviveState::default();
        assert_eq!(apply_answer(&mut st, false, Some(OPT_WEEK), 0), Some(Some(WEEK_MS)));
        assert_eq!(apply_answer(&mut st, false, Some(OPT_FOREVER), 0), Some(None));
        assert_eq!(apply_answer(&mut st, true, None, 0), Some(Some(WEEK_MS)));

        let mut st = PlanReviveState::default();
        assert_eq!(apply_answer(&mut st, false, Some("先把 P3 拆成两步"), 0), None);
        assert_eq!(st.boss_note.as_deref(), Some("先把 P3 拆成两步"));
        assert!(st.boss_approved);
    }

    #[test]
    fn a_session_that_only_got_account_errors_counts_as_dead() {
        let dir = tempfile::tempdir().unwrap();
        let write = |name: &str, lines: &[&str]| {
            let p = dir.path().join(name);
            std::fs::write(&p, lines.join("\n")).unwrap();
            p
        };
        let user = r#"{"type":"user","message":{"content":"go"}}"#;
        let auth = r#"{"type":"assistant","isApiErrorMessage":true,"error":"authentication_failed","message":{"model":"<synthetic>","content":[{"type":"text","text":"Failed to authenticate. API Error: 403"}]}}"#;
        let org = r#"{"type":"assistant","isApiErrorMessage":true,"error":"oauth_org_not_allowed","message":{"content":[{"type":"text","text":"org disabled"}]}}"#;
        let offline = r#"{"type":"assistant","isApiErrorMessage":true,"error":"server_error","message":{"content":[{"type":"text","text":"ENOTFOUND"}]}}"#;
        let real = r#"{"type":"assistant","message":{"model":"claude-opus-5-5","content":[{"type":"text","text":"on it"}]}}"#;
        let side = r#"{"type":"assistant","isSidechain":true,"message":{"content":[]}}"#;

        let dead = write("dead.jsonl", &[user, auth, user, auth]);
        assert_eq!(died_on_account_error(&dead).as_deref(), Some("Failed to authenticate. API Error: 403"));
        assert!(died_on_account_error(&write("org.jsonl", &[user, org])).is_some());
        // Offline is not an account error; the plan's own counter handles it.
        assert_eq!(died_on_account_error(&write("off.jsonl", &[user, offline])), None);
        // One real reply means it got going, whatever failed after.
        assert_eq!(died_on_account_error(&write("ok.jsonl", &[user, real, auth])), None);
        assert_eq!(died_on_account_error(&write("late.jsonl", &[user, auth, side, real])), None);
        assert_eq!(died_on_account_error(&dir.path().join("missing.jsonl")), None);
    }

    #[test]
    fn a_pause_survives_the_state_round_trip() {
        let st = StateFile {
            plans: BTreeMap::new(),
            pause: Some(RevivePause { since_ms: 1, session_id: "s".into(), reason: "403".into(), ..Default::default() }),
            last_pass_ms: None,
        };
        let back: StateFile = serde_json::from_slice(&serde_json::to_vec(&st).unwrap()).unwrap();
        assert_eq!(back.pause, st.pause);
        // Files written before the field existed still load.
        let old: StateFile = serde_json::from_str(r#"{"plans":{}}"#).unwrap();
        assert_eq!(old.pause, None);
    }

    #[test]
    fn revive_prompt_names_the_plan_and_the_snooze_exit() {
        let mut v = view(1, false);
        v.title = Some("标题".into());
        v.next_task = Some("**P2** — b".into());
        let p = revive_prompt(&v, Some("先做 P3"), Some("/t/s.jsonl"));
        assert!(p.contains("`p`（标题）"));
        assert!(p.contains("**P2** — b"));
        assert!(p.contains("snooze"));
        assert!(p.contains("/t/s.jsonl"));
        assert!(p.contains("先做 P3"));
        // The transcript views fold it as a Fleet event, not the boss's bubble.
        assert_eq!(crate::fleet_event::classify(&p).unwrap()["status"], "revived");
    }
}
