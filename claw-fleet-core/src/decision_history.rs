//! Decision history — append-only per-session log of every AskUserQuestion
//! (`elicitation`) and ExitPlanMode (`plan-approval`) decision card the user
//! has seen, including the questions/options shown and the user's choice.
//!
//! Storage: `~/.fleet/decision-history/<session_id>.jsonl`, one record per
//! line. Records are written by the `fleet elicitation` and `fleet
//! plan-approval` CLIs at the moment a response (or terminal non-response —
//! timeout, declined, heartbeat lost) is observed, before the request file is
//! cleaned up.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex};

use serde::{Deserialize, Serialize};

use crate::elicitation::{ElicitationOption, ElicitationQuestion, ElicitationRequest};
use crate::mcp_ipc::{FleetAskQuestion, FleetAskRequest};
use crate::plan_approval::{PlanApprovalRequest, PlanApprovalResponse};

// ── Outcome enums ────────────────────────────────────────────────────────────

/// Terminal outcome of an elicitation card.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "kebab-case")]
pub enum ElicitationOutcome {
    /// User picked an option (or typed via "Other"). `answers` is populated.
    Answered,
    /// User explicitly closed the card.
    Declined,
    /// User pressed the card's terminal button — the task was closed as
    /// complete. Split out from `Declined` for the same reason as
    /// [`FleetAskOutcome::TaskCompleted`]: a verdict on the task is not the
    /// same event as a refusal to answer one question.
    TaskCompleted,
    /// User pressed the card's terminal button with an "unfinished" verdict.
    TaskAbandoned,
    /// Desktop consumer disappeared mid-flight; CLI fell back to native UI.
    HeartbeatLost,
    /// 600s elapsed without any response.
    Timeout,
}

impl ElicitationOutcome {
    /// The outcome a resolved card carries. `task_outcome` is `Some` only when
    /// the user used the card's terminal button. Mirrors
    /// [`FleetAskOutcome::for_resolution`].
    pub fn for_resolution(
        declined: bool,
        task_outcome: Option<crate::task_outcome::TaskOutcome>,
    ) -> Self {
        match (declined, task_outcome) {
            (_, Some(crate::task_outcome::TaskOutcome::Completed)) => Self::TaskCompleted,
            (_, Some(crate::task_outcome::TaskOutcome::Abandoned)) => Self::TaskAbandoned,
            (true, None) => Self::Declined,
            (false, None) => Self::Answered,
        }
    }
}

/// Terminal outcome of a plan-approval card.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "kebab-case")]
pub enum PlanApprovalOutcome {
    Approved,
    ApprovedWithEdits,
    Rejected,
    HeartbeatLost,
    Timeout,
}

/// Terminal outcome of a fleet__ask card.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "kebab-case")]
pub enum FleetAskOutcome {
    /// User submitted answers via the Decision Panel. `answers` is populated.
    Answered,
    /// User dismissed the card without answering and without a verdict on the
    /// task. Pre-v3 this also covered the two terminal presses below; they are
    /// split out because "the boss declared this done" and "the boss waved the
    /// card away" are not the same event, and folding them lost the only
    /// per-card record of which it was.
    Cancelled,
    /// User pressed End Task — the task was closed as complete.
    TaskCompleted,
    /// User pressed Abandon Task — the task was closed as unfinished.
    TaskAbandoned,
    /// Desktop consumer disappeared mid-flight.
    HeartbeatLost,
    /// Configured wait_seconds elapsed without any response.
    Timeout,
    /// The agent took its own card back (`fleet__ask action=withdraw`) after it
    /// stepped aside for a message. Not a refusal by the boss, so it stays out
    /// of `declined`.
    Withdrawn,
}

impl FleetAskOutcome {
    /// The outcome a resolved card carries. `task_outcome` is `Some` only when
    /// the user used the card's terminal button. Single source of truth for the
    /// mapping, shared by the MCP handler and the orphan-recovery path so the
    /// two cannot drift.
    pub fn for_resolution(
        cancelled: bool,
        task_outcome: Option<crate::task_outcome::TaskOutcome>,
    ) -> Self {
        match (cancelled, task_outcome) {
            (_, Some(crate::task_outcome::TaskOutcome::Completed)) => Self::TaskCompleted,
            (_, Some(crate::task_outcome::TaskOutcome::Abandoned)) => Self::TaskAbandoned,
            (true, None) => Self::Cancelled,
            (false, None) => Self::Answered,
        }
    }
}

// ── Selected-option enrichment ───────────────────────────────────────────────

/// What the user picked for one elicitation question, enriched with the
/// matching option's label/description so the history is readable without
/// cross-referencing.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SelectedOption {
    /// Option label as shown in the card. Falls back to the raw answer string
    /// when the user typed via "Other" (no matching option).
    pub label: String,
    /// Option description shown as helper text. `None` when the user typed
    /// via "Other".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Was this answer typed via the "Other" escape hatch?
    #[serde(default, skip_serializing_if = "is_false")]
    pub other: bool,
}

fn is_false(b: &bool) -> bool {
    !*b
}

// ── Record envelope ──────────────────────────────────────────────────────────

#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(tag = "kind", rename_all = "kebab-case")]
pub enum DecisionHistoryRecord {
    Elicitation(ElicitationRecord),
    PlanApproval(PlanApprovalRecord),
    UserPrompt(UserPromptRecord),
    FleetAsk(FleetAskRecord),
}

/// A real user-typed prompt extracted from the session JSONL.
///
/// Filter rules applied during extraction:
/// - `type == "user"` with `message.role == "user"`
/// - `isSidechain` is false (subagent task descriptions are not the user)
/// - `isCompactSummary` is false (those summaries are written by Claude Code)
/// - At least one `text` content block whose text does NOT begin with
///   `<ide_opened_file>` or `<ide_selection>` (IDE auto-injected context).
///
/// `id` is the jsonl entry's uuid, which is stable across re-scans and used
/// for de-duplication when syncing into `decision_history.jsonl`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(rename = "UserPromptHistoryRecord"))]
#[serde(rename_all = "camelCase")]
pub struct UserPromptRecord {
    pub id: String,
    pub session_id: String,
    /// Concatenated user-typed text (one block per `\n\n`). Injected blocks
    /// that match the filter list are stripped before joining.
    pub text: String,
    /// True when the user pasted at least one image alongside their prompt.
    #[serde(default, skip_serializing_if = "is_false")]
    pub has_image: bool,
    /// jsonl entry timestamp (ISO-8601 UTC).
    pub sent_at: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(rename = "ElicitationHistoryRecord"))]
#[serde(rename_all = "camelCase")]
pub struct ElicitationRecord {
    pub id: String,
    pub session_id: String,
    pub workspace_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_title: Option<String>,
    /// When the request was originally raised.
    pub requested_at: String,
    /// When the terminal outcome was recorded.
    pub resolved_at: String,
    pub outcome: ElicitationOutcome,
    pub questions: Vec<ElicitationQuestion>,
    /// `question text → selected option`. Empty unless `outcome = answered`.
    #[serde(default)]
    pub answers: HashMap<String, SelectedOption>,
}

/// Persisted shape of a resolved `fleet__ask` card. Mirrors the v2 MCP-IPC
/// `FleetAskRequest` + `FleetAskResponse` so the history view can reconstruct
/// what the user saw and what they submitted.
///
/// `answers` is the same flat map the response file carries: a question's
/// text → user's option / "Other" string (possibly with `@path` mention
/// suffixes from attachments), and each form-field's `name` → value. The
/// namespace overlap is benign in practice because question text is prose
/// and field names are identifiers.
///
/// The card may have shown sandboxed HTML at render time; the original HTML
/// content is preserved on each question so the record stays self-contained,
/// but the history viewer must NOT re-render it as an iframe — display only
/// an "[HTML preview was shown]" marker.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(rename = "FleetAskHistoryRecord"))]
#[serde(rename_all = "camelCase")]
pub struct FleetAskRecord {
    pub id: String,
    pub session_id: String,
    pub workspace_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_title: Option<String>,
    pub requested_at: String,
    pub resolved_at: String,
    pub outcome: FleetAskOutcome,
    pub questions: Vec<FleetAskQuestion>,
    #[serde(default)]
    pub answers: BTreeMap<String, String>,
    /// The card's review docs, kept so the session's material rail still lists
    /// them after the card is answered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub review_docs: Vec<crate::mcp_ipc::ReviewDoc>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[cfg_attr(feature = "ts-export", ts(rename = "PlanApprovalHistoryRecord"))]
#[serde(rename_all = "camelCase")]
pub struct PlanApprovalRecord {
    pub id: String,
    pub session_id: String,
    pub workspace_name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ai_title: Option<String>,
    pub requested_at: String,
    pub resolved_at: String,
    pub outcome: PlanApprovalOutcome,
    pub plan_content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan_file_path: Option<String>,
    /// Present when outcome = approved-with-edits.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_plan: Option<String>,
    /// Present when outcome = rejected and the user supplied feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
}

impl DecisionHistoryRecord {
    pub fn session_id(&self) -> &str {
        match self {
            DecisionHistoryRecord::Elicitation(r) => &r.session_id,
            DecisionHistoryRecord::PlanApproval(r) => &r.session_id,
            DecisionHistoryRecord::UserPrompt(r) => &r.session_id,
            DecisionHistoryRecord::FleetAsk(r) => &r.session_id,
        }
    }

    /// Stable per-session record id used for dedup on read-side merging.
    pub fn id(&self) -> &str {
        match self {
            DecisionHistoryRecord::Elicitation(r) => &r.id,
            DecisionHistoryRecord::PlanApproval(r) => &r.id,
            DecisionHistoryRecord::UserPrompt(r) => &r.id,
            DecisionHistoryRecord::FleetAsk(r) => &r.id,
        }
    }
}

// ── Builder helpers ──────────────────────────────────────────────────────────

/// Build an elicitation record given the original request and the user's raw
/// answer map (`question text → option label`). The `answers` map is enriched
/// with each matching option's description; unmatched answers are flagged as
/// `other = true`.
pub fn build_elicitation_record(
    req: &ElicitationRequest,
    outcome: ElicitationOutcome,
    raw_answers: &HashMap<String, String>,
    resolved_at: String,
) -> ElicitationRecord {
    let mut enriched: HashMap<String, SelectedOption> = HashMap::new();
    if matches!(outcome, ElicitationOutcome::Answered) {
        for q in &req.questions {
            let Some(answer) = raw_answers.get(&q.question) else {
                continue;
            };
            // Multi-select answers are joined with ", " by the desktop side;
            // try to match each piece against the question's option list.
            let pieces: Vec<&str> = answer.split(',').map(|p| p.trim()).collect();
            let matched: Vec<&ElicitationOption> = pieces
                .iter()
                .filter_map(|p| q.options.iter().find(|o| o.label == *p))
                .collect();

            let selected = if matched.len() == pieces.len() && !matched.is_empty() {
                let labels = matched
                    .iter()
                    .map(|o| o.label.clone())
                    .collect::<Vec<_>>()
                    .join(", ");
                let descriptions = matched
                    .iter()
                    .map(|o| o.description.clone())
                    .collect::<Vec<_>>()
                    .join(" / ");
                SelectedOption {
                    label: labels,
                    description: Some(descriptions),
                    other: false,
                }
            } else {
                SelectedOption {
                    label: answer.clone(),
                    description: None,
                    other: true,
                }
            };
            enriched.insert(q.question.clone(), selected);
        }
    }

    ElicitationRecord {
        id: req.id.clone(),
        session_id: req.session_id.clone(),
        workspace_name: req.workspace_name.clone(),
        ai_title: req.ai_title.clone(),
        requested_at: req.timestamp.clone(),
        resolved_at,
        outcome,
        questions: req.questions.clone(),
        answers: enriched,
    }
}

/// Build a plan-approval record. `resp` is `None` for timeout / heartbeat-lost;
/// otherwise it carries the user's decision and (on approve) any edited plan.
pub fn build_plan_approval_record(
    req: &PlanApprovalRequest,
    outcome: PlanApprovalOutcome,
    resp: Option<&PlanApprovalResponse>,
    resolved_at: String,
) -> PlanApprovalRecord {
    let edited_plan = resp.and_then(|r| r.edited_plan.clone());
    let feedback = resp.and_then(|r| r.feedback.clone());
    PlanApprovalRecord {
        id: req.id.clone(),
        session_id: req.session_id.clone(),
        workspace_name: req.workspace_name.clone(),
        ai_title: req.ai_title.clone(),
        requested_at: req.timestamp.clone(),
        resolved_at,
        outcome,
        plan_content: req.plan_content.clone(),
        plan_file_path: req.plan_file_path.clone(),
        edited_plan,
        feedback,
    }
}

/// Build a fleet__ask record. `answers` is the flat map from the response
/// file (empty for non-Answered outcomes). The original request's questions
/// are cloned so the history view stays self-contained even if the schema
/// changes later.
pub fn build_fleet_ask_record(
    req: &FleetAskRequest,
    outcome: FleetAskOutcome,
    answers: BTreeMap<String, String>,
    resolved_at: String,
) -> FleetAskRecord {
    let answers = if matches!(outcome, FleetAskOutcome::Answered) {
        answers
    } else {
        BTreeMap::new()
    };
    FleetAskRecord {
        id: req.id.clone(),
        session_id: req.session_id.clone(),
        workspace_name: req.workspace_name.clone(),
        ai_title: req.ai_title.clone(),
        requested_at: req.timestamp.clone(),
        resolved_at,
        outcome,
        questions: req.questions.clone(),
        answers,
        review_docs: req.review_docs.clone(),
    }
}

// ── Daily decision-card stats ────────────────────────────────────────────────

/// Per-type aggregate for one day's decision cards. `elicitation` and
/// `fleet-ask` are option-based so `recommendedHit` / `withRecommendation` /
/// `otherPick` are meaningful; `plan-approval` only populates the outcome
/// counters (approve counts as `answered`, reject as `declined`).
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DecisionTypeStats {
    /// Total cards of this type whose `requestedAt` falls on the day.
    pub triggered: u32,
    /// Terminal outcome = answered (fleet-ask) / approved (plan-approval).
    pub answered: u32,
    /// Declined / cancelled / rejected — the user refused to engage with the
    /// card. Does NOT include the v3 terminal presses; see the two below.
    pub declined: u32,
    /// fleet-ask cards resolved with End Task (task closed as a success).
    /// Absent (0) in reports generated before the terminal button existed.
    #[serde(default)]
    pub task_completed: u32,
    /// fleet-ask cards resolved with Abandon Task (task closed as unfinished).
    #[serde(default)]
    pub task_abandoned: u32,
    /// Desktop consumer disappeared mid-flight.
    pub heartbeat_lost: u32,
    /// Wait window elapsed with no response.
    pub timeout: u32,
    /// fleet-ask cards the agent withdrew itself — the boss never refused them.
    #[serde(default)]
    pub withdrawn: u32,
    /// Answered cards whose first question presented an explicit
    /// `(Recommended)` option — the denominator for the hit rate.
    pub with_recommendation: u32,
    /// Answered cards where the user picked that recommended option.
    pub recommended_hit: u32,
    /// Answered cards where the user's first-question pick was NOT one of the
    /// offered options (the "Other" free-text escape hatch).
    pub other_pick: u32,
    /// Sum of answer latency (resolvedAt − requestedAt) over answered cards.
    pub latency_secs_sum: f64,
    /// Count of answered cards contributing to `latencySecsSum` (the divisor
    /// for the average). May be < `answered` if a timestamp failed to parse.
    pub latency_count: u32,
}

/// A day's decision-card analytics, keyed by card type
/// (`elicitation` | `fleet-ask` | `plan-approval`). Embedded in `DailyMetrics`.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DecisionCardStats {
    #[serde(default)]
    pub by_type: BTreeMap<String, DecisionTypeStats>,
}

/// Parse an RFC-3339 timestamp and return its local calendar date (YYYY-MM-DD).
fn local_date_of(ts: &str) -> Option<String> {
    let dt = chrono::DateTime::parse_from_rfc3339(ts).ok()?;
    Some(
        dt.with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string(),
    )
}

fn add_latency(s: &mut DecisionTypeStats, requested_at: &str, resolved_at: &str) {
    if let (Ok(a), Ok(b)) = (
        chrono::DateTime::parse_from_rfc3339(requested_at),
        chrono::DateTime::parse_from_rfc3339(resolved_at),
    ) {
        let secs = (b - a).num_milliseconds() as f64 / 1000.0;
        if secs >= 0.0 {
            s.latency_secs_sum += secs;
            s.latency_count += 1;
        }
    }
}

/// Label suffix that marks the recommended option in a card.
fn is_recommended_label(label: &str) -> bool {
    label.trim_end().ends_with("(Recommended)")
}

fn accumulate_first_q_elicitation(s: &mut DecisionTypeStats, r: &ElicitationRecord) {
    let Some(q) = r.questions.first() else {
        return;
    };
    let rec_label = q
        .options
        .iter()
        .map(|o| o.label.as_str())
        .find(|l| is_recommended_label(l));
    let Some(sel) = r.answers.get(&q.question) else {
        return;
    };
    if sel.other {
        s.other_pick += 1;
    }
    if let Some(rl) = rec_label {
        s.with_recommendation += 1;
        if !sel.other && sel.label == rl {
            s.recommended_hit += 1;
        }
    }
}

fn accumulate_first_q_fleet_ask(s: &mut DecisionTypeStats, r: &FleetAskRecord) {
    let Some(q) = r.questions.first() else {
        return;
    };
    // Form-only / html-only cards have no options; skip pick classification.
    if q.options.is_empty() {
        return;
    }
    let Some(ans) = r.answers.get(&q.question) else {
        return;
    };
    // The fleet-ask answer map stores the picked option's label verbatim;
    // anything not matching a listed option came through the "Other" input.
    let matched_option = q.options.iter().any(|o| o.label == *ans);
    if !matched_option {
        s.other_pick += 1;
    }
    if let Some(rl) = q
        .options
        .iter()
        .map(|o| o.label.as_str())
        .find(|l| is_recommended_label(l))
    {
        s.with_recommendation += 1;
        if ans == rl {
            s.recommended_hit += 1;
        }
    }
}

/// Fold one record into `stats` if its `requestedAt` local date matches `date`.
/// `user-prompt` records are ignored. Public within the crate for unit tests.
fn accumulate_record(stats: &mut DecisionCardStats, rec: &DecisionHistoryRecord, date: &str) {
    let (type_key, requested_at, resolved_at) = match rec {
        DecisionHistoryRecord::Elicitation(r) => ("elicitation", &r.requested_at, &r.resolved_at),
        DecisionHistoryRecord::FleetAsk(r) => ("fleet-ask", &r.requested_at, &r.resolved_at),
        DecisionHistoryRecord::PlanApproval(r) => {
            ("plan-approval", &r.requested_at, &r.resolved_at)
        }
        DecisionHistoryRecord::UserPrompt(_) => return,
    };
    if local_date_of(requested_at).as_deref() != Some(date) {
        return;
    }
    let s = stats.by_type.entry(type_key.to_string()).or_default();
    s.triggered += 1;

    match rec {
        DecisionHistoryRecord::Elicitation(r) => match r.outcome {
            ElicitationOutcome::Answered => {
                s.answered += 1;
                add_latency(s, requested_at, resolved_at);
                accumulate_first_q_elicitation(s, r);
            }
            ElicitationOutcome::Declined => s.declined += 1,
            // Terminal presses stay out of `declined` for the same reason as
            // their fleet-ask twins below.
            ElicitationOutcome::TaskCompleted => s.task_completed += 1,
            ElicitationOutcome::TaskAbandoned => s.task_abandoned += 1,
            ElicitationOutcome::HeartbeatLost => s.heartbeat_lost += 1,
            ElicitationOutcome::Timeout => s.timeout += 1,
        },
        DecisionHistoryRecord::FleetAsk(r) => match r.outcome {
            FleetAskOutcome::Answered => {
                s.answered += 1;
                add_latency(s, requested_at, resolved_at);
                accumulate_first_q_fleet_ask(s, r);
            }
            FleetAskOutcome::Cancelled => s.declined += 1,
            // The two terminal presses stay OUT of `declined`: that bucket means
            // "the user refused to engage with the card", and ending a task is
            // the opposite — it is the user engaging decisively. They get their
            // own counters so a day's completion rate is readable.
            FleetAskOutcome::TaskCompleted => s.task_completed += 1,
            FleetAskOutcome::TaskAbandoned => s.task_abandoned += 1,
            FleetAskOutcome::HeartbeatLost => s.heartbeat_lost += 1,
            FleetAskOutcome::Timeout => s.timeout += 1,
            FleetAskOutcome::Withdrawn => s.withdrawn += 1,
        },
        DecisionHistoryRecord::PlanApproval(r) => match r.outcome {
            PlanApprovalOutcome::Approved | PlanApprovalOutcome::ApprovedWithEdits => {
                s.answered += 1;
                add_latency(s, requested_at, resolved_at);
            }
            PlanApprovalOutcome::Rejected => s.declined += 1,
            PlanApprovalOutcome::HeartbeatLost => s.heartbeat_lost += 1,
            PlanApprovalOutcome::Timeout => s.timeout += 1,
        },
        DecisionHistoryRecord::UserPrompt(_) => {}
    }
}

/// Visit every decision-history record that could belong to `date`, calling
/// `f` on each parsed record. Callers apply their own per-record date filter.
///
/// Files whose mtime is strictly before the start of `date` are skipped: since
/// records are only ever appended and `resolvedAt >= requestedAt`, such a file
/// cannot hold a card requested on `date`. This keeps the scan cheap even with
/// thousands of per-session history files.
fn for_each_record_on_date(date: &str, mut f: impl FnMut(&DecisionHistoryRecord)) {
    use chrono::TimeZone;

    let Some(dir) = history_dir() else {
        return;
    };

    // Compute the start-of-day SystemTime for mtime pruning.
    let start_sys: Option<std::time::SystemTime> =
        chrono::NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .ok()
            .and_then(|d| d.and_hms_opt(0, 0, 0))
            .and_then(|ndt| chrono::Local.from_local_datetime(&ndt).single())
            .and_then(|dt| {
                let secs = dt.timestamp();
                (secs >= 0)
                    .then(|| std::time::UNIX_EPOCH + std::time::Duration::from_secs(secs as u64))
            });

    // Incognito sessions' cards stay with their own session view; nothing
    // day-wide (stats, lessons) reads them.
    let incognito = crate::incognito::session_id_set();
    for path in history_files_since(&dir, start_sys) {
        if path
            .file_stem()
            .and_then(|s| s.to_str())
            .is_some_and(|sid| incognito.contains(sid))
        {
            continue;
        }
        let Ok(content) = fs::read_to_string(&path) else {
            continue;
        };
        // Collapse per file, not per line: a parked card that was answered later
        // carries two records, and counting both would inflate the day's totals.
        // All records for one card live in that card's session file.
        let parsed: Vec<DecisionHistoryRecord> = content
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str::<DecisionHistoryRecord>(l).ok())
            .collect();
        for rec in collapse_superseded(parsed) {
            f(&rec);
        }
    }
}

/// How recently a history file must have been written for [`history_files_since`]
/// to look at it again with no change reported.
const RECENT_HISTORY: std::time::Duration = std::time::Duration::from_secs(24 * 60 * 60);

/// The `*.jsonl` files in `dir` last written at or after `start` (all of them
/// when `None`), by name. In a dir this process watches
/// (`json_dir_cache::gate_tree`) the mtimes are kept between calls and only
/// files reported changed are `stat`ed: the ten-minute report pass used to
/// `stat` all ~11k, about 60 MB from disk each time (2026-12-26).
fn history_files_since(dir: &Path, start: Option<std::time::SystemTime>) -> Vec<PathBuf> {
    use crate::json_dir_cache::{begin_listing, entry_inode, is_gated, listing_fresh};
    type Mtimes =
        std::collections::BTreeMap<std::ffi::OsString, (Option<u64>, Option<std::time::SystemTime>)>;
    static CACHE: std::sync::Mutex<Option<(PathBuf, Mtimes)>> = std::sync::Mutex::new(None);

    let gated = is_gated(dir);
    let mut lock = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    let known = if gated {
        lock.take().filter(|(d, _)| d == dir).map(|(_, m)| m)
    } else {
        None
    };
    let mut mtimes = match known {
        Some(m) if listing_fresh(dir) => m,
        known => {
            // An empty map carries nothing over, so a first pass looks at all.
            let mut old = known.unwrap_or_default();
            let listing = begin_listing(dir);
            let mut fresh = Mtimes::new();
            for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                let name = entry.file_name();
                if Path::new(&name).extension().and_then(|e| e.to_str()) != Some("jsonl") {
                    continue;
                }
                let ino = entry_inode(&entry);
                let mtime = match old.remove(&name) {
                    Some((old_ino, mtime)) if listing.carries(&name, old_ino, ino) => mtime,
                    _ => entry.metadata().and_then(|m| m.modified()).ok(),
                };
                fresh.insert(name, (ino, mtime));
            }
            fresh
        }
    };
    if gated {
        // Records are appended in place, so a lost event leaves no trace in the
        // dir itself. A file still being written to is a recent one: look at
        // those again whatever was reported.
        let recent = std::time::SystemTime::now() - RECENT_HISTORY;
        for (name, (_, mtime)) in mtimes.iter_mut() {
            if mtime.is_some_and(|m| m >= recent) {
                *mtime = fs::metadata(dir.join(name)).and_then(|m| m.modified()).ok();
            }
        }
    }
    let out = mtimes
        .iter()
        .filter(|(_, (_, mtime))| !matches!((mtime, start), (Some(m), Some(s)) if *m < s))
        .map(|(name, _)| dir.join(name))
        .collect();
    if gated {
        *lock = Some((dir.to_path_buf(), mtimes));
    }
    out
}

/// Scan `~/.fleet/decision-history/*.jsonl` and aggregate every decision card
/// whose `requestedAt` falls on `date` (local calendar day).
pub fn compute_stats_for_date(date: &str) -> DecisionCardStats {
    let mut stats = DecisionCardStats::default();
    for_each_record_on_date(date, |rec| accumulate_record(&mut stats, rec, date));
    stats
}

/// A single decision card where the user rejected the AI's offered choices —
/// either by typing a free-text answer via "Other" (elicitation / fleet-ask)
/// or by rejecting a proposed plan. High-signal evidence that the AI misjudged
/// how to frame the decision. Fed into the daily lessons generator.
#[derive(Clone, Debug, PartialEq)]
pub struct OtherPickContext {
    /// "elicitation" | "fleet-ask" | "plan-approval".
    pub card_type: String,
    pub workspace_name: String,
    pub session_id: String,
    /// The question / decision prompt the AI raised.
    pub question: String,
    /// The options the AI offered, each rendered as `label — description`;
    /// the recommended option (if any) keeps its `(Recommended)` marker.
    /// Empty for plan-approval rejections.
    pub options: Vec<String>,
    /// What the user actually chose or typed instead (or their rejection
    /// feedback for a plan). Empty when the user gave no free text.
    pub user_choice: String,
}

/// Collect the day's "Other"-answered elicitation/fleet-ask questions and
/// rejected plan-approvals as `OtherPickContext` evidence, oldest files first.
/// Bounded to `max` contexts so the lessons prompt stays within budget.
pub fn collect_other_picks_for_date(date: &str, max: usize) -> Vec<OtherPickContext> {
    let mut out: Vec<OtherPickContext> = Vec::new();
    for_each_record_on_date(date, |rec| push_other_pick(rec, Some(date), max, &mut out));
    out
}

/// Same evidence extraction, scoped to one task's sessions instead of a
/// calendar day — the per-task retrospective (`task_review`) reads the whole
/// handoff chain, which routinely straddles midnight, so a date filter would
/// silently drop the earlier hops. `date: None` means "no date filter".
pub fn collect_other_picks_for_sessions(
    session_ids: &[String],
    max: usize,
) -> Vec<OtherPickContext> {
    let mut out: Vec<OtherPickContext> = Vec::new();
    for sid in session_ids {
        if crate::incognito::is_incognito(sid) {
            continue;
        }
        for rec in list_session_records(sid) {
            push_other_pick(&rec, None, max, &mut out);
        }
    }
    out
}

/// Append the "user overrode the AI here" evidence a single record carries, if
/// any. `date` filters by the record's local date when set.
fn push_other_pick(
    rec: &DecisionHistoryRecord,
    date: Option<&str>,
    max: usize,
    out: &mut Vec<OtherPickContext>,
) {
    if out.len() >= max {
        return;
    }
    {
        match rec {
            DecisionHistoryRecord::Elicitation(r) => {
                if r.outcome != ElicitationOutcome::Answered {
                    return;
                }
                if date.is_some() && local_date_of(&r.requested_at).as_deref() != date {
                    return;
                }
                for q in &r.questions {
                    let Some(sel) = r.answers.get(&q.question) else {
                        continue;
                    };
                    if !sel.other {
                        continue;
                    }
                    out.push(OtherPickContext {
                        card_type: "elicitation".into(),
                        workspace_name: r.workspace_name.clone(),
                        session_id: r.session_id.clone(),
                        question: q.question.clone(),
                        options: q
                            .options
                            .iter()
                            .map(|o| format!("{} — {}", o.label, o.description))
                            .collect(),
                        user_choice: sel.label.clone(),
                    });
                    if out.len() >= max {
                        break;
                    }
                }
            }
            DecisionHistoryRecord::FleetAsk(r) => {
                if r.outcome != FleetAskOutcome::Answered {
                    return;
                }
                if date.is_some() && local_date_of(&r.requested_at).as_deref() != date {
                    return;
                }
                for q in &r.questions {
                    if q.options.is_empty() {
                        continue;
                    }
                    let Some(ans) = r.answers.get(&q.question) else {
                        continue;
                    };
                    if q.options.iter().any(|o| o.label == *ans) {
                        continue; // picked a listed option, not "Other"
                    }
                    out.push(OtherPickContext {
                        card_type: "fleet-ask".into(),
                        workspace_name: r.workspace_name.clone(),
                        session_id: r.session_id.clone(),
                        question: q.question.clone(),
                        options: q
                            .options
                            .iter()
                            .map(|o| format!("{} — {}", o.label, o.description))
                            .collect(),
                        user_choice: ans.clone(),
                    });
                    if out.len() >= max {
                        break;
                    }
                }
            }
            DecisionHistoryRecord::PlanApproval(r) => {
                if r.outcome != PlanApprovalOutcome::Rejected {
                    return;
                }
                if date.is_some() && local_date_of(&r.requested_at).as_deref() != date {
                    return;
                }
                let excerpt: String = r.plan_content.chars().take(300).collect();
                out.push(OtherPickContext {
                    card_type: "plan-approval".into(),
                    workspace_name: r.workspace_name.clone(),
                    session_id: r.session_id.clone(),
                    question: format!("Proposed plan (rejected):\n{excerpt}"),
                    options: Vec::new(),
                    user_choice: r.feedback.clone().unwrap_or_default(),
                });
            }
            DecisionHistoryRecord::UserPrompt(_) => {}
        }
    }
}

// ── Storage ──────────────────────────────────────────────────────────────────

pub(crate) fn history_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("decision-history"))
}

pub(crate) fn history_file(session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty() || session_id.contains('/') || session_id.contains('\\') {
        return None;
    }
    history_dir().map(|d| d.join(format!("{session_id}.jsonl")))
}

/// Append a record to the per-session JSONL file.
///
/// The record and its trailing newline go out in a **single** `write_all`. Two
/// writes (payload, then `\n`) let a concurrent appender — another thread, or
/// the `fleet` CLI in another process — slip its bytes in between, producing a
/// line like `{…}{…}\n` that `read_persisted_records` then discards as
/// malformed. One `O_APPEND` write keeps each record intact.
///
/// An incognito session's cards are not recorded: the record copies the
/// questions and answers, and the session's own transcript already carries
/// them for the live view (`toolUseResult`).
pub fn append_record(record: &DecisionHistoryRecord) -> Result<(), String> {
    if crate::incognito::is_incognito(record.session_id()) {
        return Ok(());
    }
    let dir = history_dir().ok_or("cannot determine home dir")?;
    fs::create_dir_all(&dir).map_err(|e| format!("create decision-history dir: {e}"))?;
    let path = history_file(record.session_id())
        .ok_or_else(|| format!("invalid session_id: {:?}", record.session_id()))?;
    let mut line = serde_json::to_string(record).map_err(|e| format!("serialize: {e}"))?;
    line.push('\n');
    let mut file = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("open {}: {e}", path.display()))?;
    let written = file
        .write_all(line.as_bytes())
        .map_err(|e| format!("append: {e}"));
    crate::json_dir_cache::note_changed(&path);
    written
}

/// Read all records for a session, oldest-first. Missing file → empty Vec.
/// Malformed lines are skipped (logged via `eprintln!`) so a single corrupt
/// record can't take out the whole session view.
fn read_persisted_records(session_id: &str) -> Vec<DecisionHistoryRecord> {
    let Some(path) = history_file(session_id) else {
        return Vec::new();
    };
    let Ok(content) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    let records = content
        .lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| match serde_json::from_str::<DecisionHistoryRecord>(l) {
            Ok(r) => Some(r),
            Err(e) => {
                eprintln!(
                    "decision_history: skipping malformed line in {}: {e}",
                    path.display()
                );
                None
            }
        })
        .collect();
    collapse_superseded(records)
}

/// Keep only the **last** record for each id.
///
/// One card can legitimately be recorded twice. A card that times out is
/// recorded as `timeout` by its producer at park time; if the boss answers it
/// later, [`crate::parked::try_resolve`] appends the real outcome. The file is
/// append-only on purpose (several processes append to it concurrently, and
/// `append_record`'s single-write contract is what keeps their lines intact), so
/// superseding happens here on read instead of by rewriting the line.
///
/// Without this, every consumer sees the stale first record: the transcript card
/// would keep reading "Timed out" with no answer, and the daily stats would count
/// the same card twice.
fn collapse_superseded(records: Vec<DecisionHistoryRecord>) -> Vec<DecisionHistoryRecord> {
    let mut last_at: HashMap<String, usize> = HashMap::new();
    for (i, r) in records.iter().enumerate() {
        last_at.insert(r.id().to_string(), i);
    }
    let keep: std::collections::HashSet<usize> = last_at.into_values().collect();
    records
        .into_iter()
        .enumerate()
        .filter(|(i, _)| keep.contains(i))
        .map(|(_, r)| r)
        .collect()
}

/// Public legacy entry point: returns persisted records only, no jsonl sync.
/// Prefer `list_session_records_with_jsonl` from caller code that has a path.
pub fn list_session_records(session_id: &str) -> Vec<DecisionHistoryRecord> {
    let mut records = read_persisted_records(session_id);
    records.sort_by(|a, b| record_sort_ts(a).cmp(record_sort_ts(b)));
    records
}

/// Returns persisted records merged with user prompts extracted from the
/// session's jsonl, sorted oldest-first by timestamp. The jsonl-derived
/// `UserPrompt` records are also persisted (de-duped by entry uuid) so
/// future reads have them available even if the jsonl is rotated.
pub fn list_session_records_with_jsonl(
    session_id: &str,
    jsonl_path: Option<&Path>,
) -> Vec<DecisionHistoryRecord> {
    if let Some(path) = jsonl_path {
        if let Err(e) = sync_user_prompts_from_jsonl(session_id, path) {
            eprintln!("decision_history: jsonl sync failed for {session_id}: {e}");
        }
    }
    let mut records = read_persisted_records(session_id);
    records.sort_by(|a, b| record_sort_ts(a).cmp(record_sort_ts(b)));
    records
}

/// Used to order a heterogeneous record list on a single timeline.
fn record_sort_ts(r: &DecisionHistoryRecord) -> &str {
    match r {
        DecisionHistoryRecord::Elicitation(e) => &e.requested_at,
        DecisionHistoryRecord::PlanApproval(p) => &p.requested_at,
        DecisionHistoryRecord::UserPrompt(u) => &u.sent_at,
        DecisionHistoryRecord::FleetAsk(f) => &f.requested_at,
    }
}

// ── Session JSONL → UserPrompt extraction ───────────────────────────────────

/// Guards the read-then-append inside [`sync_user_prompts_from_jsonl`] so
/// concurrent callers in this process can't each observe the same prompt as
/// missing and append it twice. Cross-process appenders are still possible, but
/// `append_record`'s single-write contract keeps their lines intact.
static SYNC_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Prefixes that mark a user-role text block as auto-injected (not actually
/// typed by the user). When a content block's stripped text starts with one
/// of these, that block is dropped from the prompt.
const INJECTED_TEXT_PREFIXES: &[&str] = &["<ide_opened_file>", "<ide_selection>"];

/// Scan `jsonl_path` for real user prompts and append any not-yet-seen ones
/// to `~/.fleet/decision-history/<session_id>.jsonl` as `UserPrompt` records.
/// Existing record uuids are loaded once and used for de-dup.
pub fn sync_user_prompts_from_jsonl(session_id: &str, jsonl_path: &Path) -> Result<(), String> {
    // An incognito session's prompts stay in its own transcript only.
    if crate::incognito::is_incognito(session_id) {
        return Ok(());
    }
    // Serialise the read-then-append below. `list_session_decisions` used to be
    // a synchronous Tauri command, so the main thread was the de-facto lock;
    // now it runs on a threadpool and two cards mounting for the same session
    // would otherwise both see a prompt as missing and append it twice.
    // Poison-tolerant: a panicking appender must not wedge the history sync.
    let _guard = SYNC_LOCK.lock().unwrap_or_else(|e| e.into_inner());

    // Incremental scan: on the first sync of a session we read the whole
    // transcript, but each later sync (every SessionDetail open, every decision
    // poll) resumes from the byte offset where the previous scan stopped and
    // reads only the lines appended since. A 50 MB transcript was otherwise
    // re-read and re-parsed in full on every open (~35 ms, under the global
    // lock). The offset only ever advances past *complete* lines, so it can
    // never skip an unprocessed prompt; if the file is shorter than the cached
    // offset (rotated / a different session reusing the id) the scan resets to
    // the start. The `existing`-id de-dup below stays as a correctness backstop
    // independent of the offset.
    let start_offset = cached_sync_offset(session_id, jsonl_path);
    let (content, new_offset) = match read_appended_lines(jsonl_path, start_offset) {
        Ok(pair) => pair,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(format!("read {}: {e}", jsonl_path.display())),
    };

    let existing: HashSet<String> = read_persisted_records(session_id)
        .iter()
        .map(|r| r.id().to_string())
        .collect();

    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Some(rec) = parse_user_prompt_line(trimmed, session_id) else {
            continue;
        };
        if existing.contains(&rec.id) {
            continue;
        }
        // Best-effort append; failures are logged but do not abort the scan
        // (a single I/O error shouldn't lose every later record).
        if let Err(e) = append_record(&DecisionHistoryRecord::UserPrompt(rec)) {
            eprintln!("decision_history: append user prompt failed: {e}");
        }
    }
    store_sync_offset(session_id, jsonl_path, new_offset);
    Ok(())
}

/// Per-session byte offset into the transcript where the last
/// [`sync_user_prompts_from_jsonl`] scan stopped, so the next scan reads only
/// what was appended since. Keyed by `session_id`; the stored path guards
/// against a stale offset if the same id ever maps to a different file.
/// In-memory only — after a process restart the first sync re-reads in full,
/// which the id de-dup makes harmless.
static SYNC_OFFSETS: LazyLock<Mutex<HashMap<String, (PathBuf, u64)>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// The cached offset to resume from, or 0 when this session hasn't been scanned
/// in this process or the cached entry was for a different path.
fn cached_sync_offset(session_id: &str, jsonl_path: &Path) -> u64 {
    let map = SYNC_OFFSETS.lock().unwrap_or_else(|e| e.into_inner());
    match map.get(session_id) {
        Some((path, off)) if path == jsonl_path => *off,
        _ => 0,
    }
}

fn store_sync_offset(session_id: &str, jsonl_path: &Path, offset: u64) {
    let mut map = SYNC_OFFSETS.lock().unwrap_or_else(|e| e.into_inner());
    map.insert(session_id.to_string(), (jsonl_path.to_path_buf(), offset));
}

/// Read the transcript from `offset` to EOF, returning **all** appended text
/// (for parsing) together with the offset to resume from next time.
///
/// The returned text includes a trailing line with no final newline — matching
/// the old `read_to_string().lines()`, which processed a last unterminated line
/// too, so a finished transcript's closing prompt is never dropped. The resume
/// offset, however, only advances **past the last newline**: an unterminated
/// trailing line (the CLI mid-write, or a genuinely final line) is therefore
/// re-read on the next scan, where the id de-dup makes reprocessing a no-op.
/// This keeps the offset from ever skipping a line that later gains content.
///
/// If `offset` is past the current end (file truncated or replaced) the read
/// restarts from 0. No appended bytes yields an empty string and an unchanged
/// offset.
fn read_appended_lines(path: &Path, offset: u64) -> std::io::Result<(String, u64)> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    let start = if offset <= size { offset } else { 0 };
    file.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let resume = match buf.iter().rposition(|&b| b == b'\n') {
        Some(i) => start + (i + 1) as u64,
        None => start,
    };
    let text = String::from_utf8_lossy(&buf).into_owned();
    Ok((text, resume))
}

/// The typed text of one transcript line, when it is a real user prompt with
/// text (the same filter [`sync_user_prompts_from_jsonl`] applies). Used by
/// [`crate::task_origin`] to quote the message that opened a task.
pub(crate) fn user_prompt_text(line: &str) -> Option<String> {
    parse_user_prompt_line(line, "")
        .map(|r| r.text)
        .filter(|t| !t.trim().is_empty())
}

/// Parse a single jsonl line into a `UserPromptRecord`, applying the filter
/// rules. Returns `None` for lines that do not represent user-typed input.
fn parse_user_prompt_line(line: &str, session_id: &str) -> Option<UserPromptRecord> {
    let v: serde_json::Value = serde_json::from_str(line).ok()?;
    if v.get("type")?.as_str()? != "user" {
        return None;
    }
    if v.get("isSidechain")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    if v.get("isCompactSummary")
        .and_then(|x| x.as_bool())
        .unwrap_or(false)
    {
        return None;
    }
    if v.get("isMeta").and_then(|x| x.as_bool()).unwrap_or(false) {
        return None;
    }
    let msg = v.get("message")?;
    if msg.get("role")?.as_str()? != "user" {
        return None;
    }
    let content = msg.get("content")?;
    let mut texts: Vec<String> = Vec::new();
    let mut has_image = false;
    // Keep one text block unless it's purely IDE-injected context.
    let mut push_text = |text: &str| {
        let stripped = text.trim_start();
        if stripped.is_empty() {
            return;
        }
        if INJECTED_TEXT_PREFIXES
            .iter()
            .any(|p| stripped.starts_with(p))
        {
            return;
        }
        texts.push(text.to_string());
    };
    // The session's first typed prompt is stored as a bare string; later user
    // turns (tool_results, pasted images) use the block-array form.
    if let Some(text) = content.as_str() {
        push_text(text);
    } else if let Some(blocks) = content.as_array() {
        for block in blocks {
            let kind = block.get("type").and_then(|x| x.as_str()).unwrap_or("");
            match kind {
                "text" => {
                    let text = block.get("text").and_then(|x| x.as_str()).unwrap_or("");
                    push_text(text);
                }
                "image" => {
                    has_image = true;
                }
                // tool_result and others: not user-typed, drop.
                _ => {}
            }
        }
    } else {
        return None;
    }
    drop(push_text);
    if texts.is_empty() && !has_image {
        return None;
    }
    let id = v.get("uuid").and_then(|x| x.as_str())?.to_string();
    let sent_at = v
        .get("timestamp")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_string();
    Some(UserPromptRecord {
        id,
        session_id: session_id.to_string(),
        text: texts.join("\n\n"),
        has_image,
        sent_at,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::elicitation::{ElicitationOption, ElicitationQuestion, ElicitationRequest};

    fn tmp_jsonl(name: &str, content: &[u8]) -> std::path::PathBuf {
        let p = std::env::temp_dir().join(format!("dh_incr_{}_{}.jsonl", name, std::process::id()));
        std::fs::write(&p, content).unwrap();
        p
    }

    #[test]
    fn incremental_read_from_zero_returns_all_lines() {
        let p = tmp_jsonl("all", b"line1\nline2\nline3\n");
        let (text, off) = read_appended_lines(&p, 0).unwrap();
        assert_eq!(text, "line1\nline2\nline3\n");
        assert_eq!(off, 18);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn incremental_read_resumes_and_sees_only_appended() {
        let p = tmp_jsonl("resume", b"a\nb\n");
        let (_t1, off1) = read_appended_lines(&p, 0).unwrap();
        assert_eq!(off1, 4);
        // Append more, resume from the previous offset.
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(b"c\nd\n").unwrap();
        }
        let (t2, off2) = read_appended_lines(&p, off1).unwrap();
        assert_eq!(t2, "c\nd\n");
        assert_eq!(off2, 8);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn incremental_read_returns_final_unterminated_line_but_offset_stops_before_it() {
        // No trailing newline: the last line is still returned for parsing
        // (a finished transcript's closing prompt must not be dropped), but the
        // resume offset stops before it so the next scan re-reads it.
        let p = tmp_jsonl("partial", b"whole\npart");
        let (text, off) = read_appended_lines(&p, 0).unwrap();
        assert_eq!(text, "whole\npart");
        assert_eq!(off, 6, "resume offset stops before the unterminated 'part'");
        // Finish the line; next read from `off` picks up just the completion.
        {
            let mut f = OpenOptions::new().append(true).open(&p).unwrap();
            f.write_all(b"ial\n").unwrap();
        }
        let (t2, off2) = read_appended_lines(&p, off).unwrap();
        assert_eq!(t2, "partial\n");
        assert_eq!(off2, 14);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn incremental_read_resets_when_file_shorter_than_offset() {
        let p = tmp_jsonl("trunc", b"x\ny\n");
        // Cached offset points past a now-shorter file → restart from 0.
        let (text, off) = read_appended_lines(&p, 9999).unwrap();
        assert_eq!(text, "x\ny\n");
        assert_eq!(off, 4);
        std::fs::remove_file(p).ok();
    }

    #[test]
    fn incremental_read_no_new_bytes_is_empty() {
        let p = tmp_jsonl("noop", b"a\nb\n");
        let (text, off) = read_appended_lines(&p, 4).unwrap();
        assert_eq!(text, "");
        assert_eq!(off, 4);
        std::fs::remove_file(p).ok();
    }

    // real_home_dir() reads $FLEET_HOME, so tests must serialise and override
    // it. `crate::paths::fleet_home_guard` does both in one value — see its
    // docs for why hand-rolling the pair keeps going wrong.

    fn temp_dir(name: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "decision-history-test-{}-{}",
            name,
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        p
    }

    fn sample_request(session_id: &str, id: &str) -> ElicitationRequest {
        ElicitationRequest {
            parked: false,
            turn_completion: false,
            id: id.into(),
            session_id: session_id.into(),
            workspace_name: "claude-fleet".into(),
            ai_title: Some("test session".into()),
            task: None,
            timestamp: "2026-04-28T00:00:00Z".into(),
            questions: vec![ElicitationQuestion {
                question: "Pick one?".into(),
                header: "Pick".into(),
                multi_select: false,
                options: vec![
                    ElicitationOption {
                        label: "A".into(),
                        description: "the first".into(),
                        preview: None,
                    },
                    ElicitationOption {
                        label: "B".into(),
                        description: "the second".into(),
                        preview: None,
                    },
                ],
            }],
        }
    }

    #[test]
    fn answered_record_enriches_with_description() {
        let req = sample_request("s1", "req1");
        let mut answers = HashMap::new();
        answers.insert("Pick one?".into(), "A".into());
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            "2026-04-28T00:00:01Z".into(),
        );
        let sel = rec.answers.get("Pick one?").unwrap();
        assert_eq!(sel.label, "A");
        assert_eq!(sel.description.as_deref(), Some("the first"));
        assert!(!sel.other);
    }

    #[test]
    fn other_answer_is_flagged() {
        let req = sample_request("s1", "req2");
        let mut answers = HashMap::new();
        answers.insert("Pick one?".into(), "C — typed by user".into());
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            "2026-04-28T00:00:01Z".into(),
        );
        let sel = rec.answers.get("Pick one?").unwrap();
        assert_eq!(sel.label, "C — typed by user");
        assert!(sel.description.is_none());
        assert!(sel.other);
    }

    #[test]
    fn declined_record_has_empty_answers() {
        let req = sample_request("s1", "req3");
        let answers = HashMap::new();
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Declined,
            &answers,
            "2026-04-28T00:00:01Z".into(),
        );
        assert!(rec.answers.is_empty());
        assert_eq!(rec.outcome, ElicitationOutcome::Declined);
    }

    #[test]
    fn an_incognito_session_leaves_no_history_file() {
        let tmp = temp_dir("incognito");
        let _home = crate::paths::fleet_home_guard(&tmp);
        crate::incognito::register_new("inc-dh").unwrap();
        let req = sample_request("inc-dh", "req-1");
        let mut answers = HashMap::new();
        answers.insert("Pick one?".into(), "zqcanary".into());
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            "2026-04-28T00:00:01Z".into(),
        );
        append_record(&DecisionHistoryRecord::Elicitation(rec)).unwrap();
        let jsonl = tmp.join("inc.jsonl");
        fs::write(
            &jsonl,
            r#"{"type":"user","uuid":"u1","timestamp":"2026-04-28T00:00:00Z","message":{"role":"user","content":"zqcanary"}}"#,
        )
        .unwrap();
        sync_user_prompts_from_jsonl("inc-dh", &jsonl).unwrap();
        assert!(!history_file("inc-dh").unwrap().exists());
        assert!(list_session_records("inc-dh").is_empty());
    }

    #[test]
    fn append_then_list_roundtrips() {
        let tmp = temp_dir("roundtrip");
        let _home = crate::paths::fleet_home_guard(&tmp);

        let req = sample_request("session-xyz", "req-1");
        let mut answers = HashMap::new();
        answers.insert("Pick one?".into(), "B".into());
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            "2026-04-28T00:00:01Z".into(),
        );
        append_record(&DecisionHistoryRecord::Elicitation(rec)).unwrap();

        let req2 = sample_request("session-xyz", "req-2");
        let rec2 = build_elicitation_record(
            &req2,
            ElicitationOutcome::Timeout,
            &HashMap::new(),
            "2026-04-28T00:00:02Z".into(),
        );
        append_record(&DecisionHistoryRecord::Elicitation(rec2)).unwrap();

        let records = list_session_records("session-xyz");
        assert_eq!(records.len(), 2);
        match &records[0] {
            DecisionHistoryRecord::Elicitation(r) => {
                assert_eq!(r.id, "req-1");
                assert_eq!(r.outcome, ElicitationOutcome::Answered);
                assert_eq!(r.answers.get("Pick one?").unwrap().label, "B");
            }
            _ => panic!("expected elicitation"),
        }
        match &records[1] {
            DecisionHistoryRecord::Elicitation(r) => {
                assert_eq!(r.outcome, ElicitationOutcome::Timeout);
            }
            _ => panic!("expected elicitation"),
        }
    }

    #[test]
    fn invalid_session_id_rejected() {
        assert!(history_file("").is_none());
        assert!(history_file("a/b").is_none());
        assert!(history_file("a\\b").is_none());
        assert!(history_file("ok-id").is_some());
    }

    #[test]
    fn parse_user_prompt_keeps_real_text() {
        let line = r#"{"type":"user","isSidechain":false,"uuid":"u1","timestamp":"2026-04-28T00:00:00Z","message":{"role":"user","content":[{"type":"text","text":"hi boss"}]}}"#;
        let rec = parse_user_prompt_line(line, "ssn").unwrap();
        assert_eq!(rec.id, "u1");
        assert_eq!(rec.text, "hi boss");
        assert!(!rec.has_image);
    }

    #[test]
    fn parse_user_prompt_drops_ide_injection() {
        let line = r#"{"type":"user","uuid":"u2","timestamp":"t","message":{"role":"user","content":[{"type":"text","text":"<ide_selection>file foo.rs</ide_selection>"}]}}"#;
        assert!(parse_user_prompt_line(line, "ssn").is_none());
    }

    #[test]
    fn parse_user_prompt_drops_compact_summary() {
        let line = r#"{"type":"user","isCompactSummary":true,"uuid":"u3","timestamp":"t","message":{"role":"user","content":[{"type":"text","text":"summary..."}]}}"#;
        assert!(parse_user_prompt_line(line, "ssn").is_none());
    }

    #[test]
    fn parse_user_prompt_drops_sidechain() {
        let line = r#"{"type":"user","isSidechain":true,"uuid":"u4","timestamp":"t","message":{"role":"user","content":[{"type":"text","text":"task for subagent"}]}}"#;
        assert!(parse_user_prompt_line(line, "ssn").is_none());
    }

    #[test]
    fn parse_user_prompt_drops_tool_result_only() {
        let line = r#"{"type":"user","uuid":"u5","timestamp":"t","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"x","content":[]}]}}"#;
        assert!(parse_user_prompt_line(line, "ssn").is_none());
    }

    #[test]
    fn parse_user_prompt_keeps_text_with_image() {
        let line = r#"{"type":"user","uuid":"u6","timestamp":"t","message":{"role":"user","content":[{"type":"image","source":{}},{"type":"text","text":"看这个截图"}]}}"#;
        let rec = parse_user_prompt_line(line, "ssn").unwrap();
        assert!(rec.has_image);
        assert_eq!(rec.text, "看这个截图");
    }

    #[test]
    fn parse_user_prompt_keeps_text_alongside_injected_blocks() {
        // Real text + injected ide_opened_file block: the prompt survives,
        // and only the injected block is stripped out of the joined text.
        let line = r#"{"type":"user","uuid":"u7","timestamp":"t","message":{"role":"user","content":[{"type":"text","text":"<ide_opened_file>...injected..."},{"type":"text","text":"actual user words"}]}}"#;
        let rec = parse_user_prompt_line(line, "ssn").unwrap();
        assert_eq!(rec.text, "actual user words");
    }

    #[test]
    fn parse_user_prompt_keeps_string_content() {
        // The session's very first typed prompt is stored by Claude Code with
        // `message.content` as a bare string, not a block array. That opening
        // question must still surface in the decision timeline.
        let line = r#"{"type":"user","uuid":"u8","timestamp":"2026-07-15T00:00:00Z","message":{"role":"user","content":"现在应用对与codex，能支持决策卡么？"}}"#;
        let rec = parse_user_prompt_line(line, "ssn").unwrap();
        assert_eq!(rec.id, "u8");
        assert_eq!(rec.text, "现在应用对与codex，能支持决策卡么？");
        assert!(!rec.has_image);
    }

    #[test]
    fn parse_user_prompt_string_content_drops_ide_injection() {
        // A string-form prompt that is purely IDE-injected context is still
        // filtered out, matching the block-array behaviour.
        let line = r#"{"type":"user","uuid":"u9","timestamp":"t","message":{"role":"user","content":"<ide_selection>foo.rs</ide_selection>"}}"#;
        assert!(parse_user_prompt_line(line, "ssn").is_none());
    }

    #[test]
    fn sync_user_prompts_appends_and_dedups() {
        let tmp = temp_dir("syncprompts");
        let _home = crate::paths::fleet_home_guard(&tmp);

        // Write a tiny fake session jsonl with two real prompts and one
        // ide_selection injection that must be skipped.
        let jsonl = tmp.join("session.jsonl");
        let body = [
            r#"{"type":"user","uuid":"u1","timestamp":"2026-04-28T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":"first"}]}}"#,
            r#"{"type":"user","uuid":"u2","timestamp":"2026-04-28T00:00:02Z","message":{"role":"user","content":[{"type":"text","text":"<ide_selection>noise"}]}}"#,
            r#"{"type":"user","uuid":"u3","timestamp":"2026-04-28T00:00:03Z","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"x"}]}}"#,
            r#"{"type":"user","uuid":"u4","timestamp":"2026-04-28T00:00:04Z","message":{"role":"user","content":[{"type":"text","text":"second"}]}}"#,
        ]
        .join("\n");
        fs::write(&jsonl, body).unwrap();

        sync_user_prompts_from_jsonl("ssn", &jsonl).unwrap();
        let recs = read_persisted_records("ssn");
        assert_eq!(recs.len(), 2);
        let ids: Vec<&str> = recs.iter().map(|r| r.id()).collect();
        assert!(ids.contains(&"u1"));
        assert!(ids.contains(&"u4"));

        // Second sync must not duplicate.
        sync_user_prompts_from_jsonl("ssn", &jsonl).unwrap();
        let recs2 = read_persisted_records("ssn");
        assert_eq!(recs2.len(), 2);
    }

    #[test]
    fn list_with_jsonl_merges_sorted() {
        let tmp = temp_dir("merge");
        let _home = crate::paths::fleet_home_guard(&tmp);

        // Persist a decision card with timestamp BETWEEN two user prompts.
        let req = sample_request("ssn", "card-1");
        let mut answers = HashMap::new();
        answers.insert("Pick one?".into(), "A".into());
        let mut rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            "2026-04-28T00:00:03Z".into(),
        );
        rec.requested_at = "2026-04-28T00:00:02Z".into();
        append_record(&DecisionHistoryRecord::Elicitation(rec)).unwrap();

        // jsonl with two user prompts surrounding the card.
        let jsonl = tmp.join("session.jsonl");
        let body = [
            r#"{"type":"user","uuid":"u-before","timestamp":"2026-04-28T00:00:01Z","message":{"role":"user","content":[{"type":"text","text":"before"}]}}"#,
            r#"{"type":"user","uuid":"u-after","timestamp":"2026-04-28T00:00:05Z","message":{"role":"user","content":[{"type":"text","text":"after"}]}}"#,
        ]
        .join("\n");
        fs::write(&jsonl, body).unwrap();

        let merged = list_session_records_with_jsonl("ssn", Some(&jsonl));
        assert_eq!(merged.len(), 3);
        // Sorted ascending by timestamp.
        assert_eq!(merged[0].id(), "u-before");
        assert_eq!(merged[1].id(), "card-1");
        assert_eq!(merged[2].id(), "u-after");
    }

    #[test]
    fn malformed_line_is_skipped() {
        let tmp = temp_dir("malformed");
        let _home = crate::paths::fleet_home_guard(&tmp);

        let req = sample_request("ssn", "req-1");
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Declined,
            &HashMap::new(),
            "2026-04-28T00:00:01Z".into(),
        );
        append_record(&DecisionHistoryRecord::Elicitation(rec)).unwrap();

        // Inject a malformed line.
        let path = history_file("ssn").unwrap();
        let mut existing = fs::read_to_string(&path).unwrap();
        existing.push_str("not-json\n");
        fs::write(&path, existing).unwrap();

        let records = list_session_records("ssn");
        assert_eq!(records.len(), 1);
    }

    // ── FleetAsk record fixtures + tests ─────────────────────────────────

    fn sample_fleet_ask_request(session_id: &str, id: &str) -> FleetAskRequest {
        use crate::mcp_ipc::{FleetAskOption, FormFieldKind};
        FleetAskRequest {
            parked: false,
            id: id.into(),
            session_id: session_id.into(),
            workspace_name: "claude-fleet".into(),
            ai_title: Some("v2 test".into()),
            task: None,
            timestamp: "2026-05-28T00:00:00Z".into(),
            review_docs: vec![],
            task_complete: false,
            questions: vec![FleetAskQuestion {
                question: "Pick or fill?".into(),
                header: "Mix".into(),
                multi_select: false,
                options: vec![FleetAskOption {
                    label: "A".into(),
                    description: "the first".into(),
                    preview: None,
                }],
                html: Some("<p>preview</p>".into()),
                form_fields: vec![crate::mcp_ipc::FleetAskFormField {
                    name: "note".into(),
                    kind: FormFieldKind::Text,
                    label: "Note".into(),
                    placeholder: None,
                    options: vec![],
                    required: false,
                    default: None,
                    min: None,
                    max: None,
                    step: None,
                }],
                images: vec![],
            }],
        }
    }

    #[test]
    fn fleet_ask_record_round_trip_preserves_html_and_form_fields() {
        let req = sample_fleet_ask_request("ssn", "card-7");
        let mut answers = BTreeMap::new();
        answers.insert("Pick or fill?".into(), "A".into());
        answers.insert("note".into(), "hello world".into());
        let rec = build_fleet_ask_record(
            &req,
            FleetAskOutcome::Answered,
            answers,
            "2026-05-28T00:00:05Z".into(),
        );
        let wrapped = DecisionHistoryRecord::FleetAsk(rec);
        let line = serde_json::to_string(&wrapped).unwrap();
        let back: DecisionHistoryRecord = serde_json::from_str(&line).unwrap();
        match back {
            DecisionHistoryRecord::FleetAsk(r) => {
                assert_eq!(r.id, "card-7");
                assert_eq!(r.outcome, FleetAskOutcome::Answered);
                assert_eq!(r.answers.get("note"), Some(&"hello world".to_string()));
                assert_eq!(r.questions[0].html.as_deref(), Some("<p>preview</p>"));
                assert_eq!(r.questions[0].form_fields.len(), 1);
            }
            other => panic!("expected FleetAsk variant, got {other:?}"),
        }
    }

    #[test]
    fn fleet_ask_record_drops_answers_on_non_answered_outcome() {
        let req = sample_fleet_ask_request("ssn", "card-8");
        let mut answers = BTreeMap::new();
        answers.insert("Pick or fill?".into(), "A".into());
        let rec = build_fleet_ask_record(
            &req,
            FleetAskOutcome::Cancelled,
            answers.clone(),
            "2026-05-28T00:00:06Z".into(),
        );
        assert!(
            rec.answers.is_empty(),
            "cancelled should not retain answers"
        );

        let rec_hbl = build_fleet_ask_record(
            &req,
            FleetAskOutcome::HeartbeatLost,
            answers.clone(),
            "2026-05-28T00:00:07Z".into(),
        );
        assert!(rec_hbl.answers.is_empty());

        let rec_to = build_fleet_ask_record(
            &req,
            FleetAskOutcome::Timeout,
            answers,
            "2026-05-28T00:00:08Z".into(),
        );
        assert!(rec_to.answers.is_empty());
    }

    #[test]
    fn fleet_ask_record_persists_and_lists() {
        let tmp = temp_dir("fleet-ask-persist");
        let _home = crate::paths::fleet_home_guard(&tmp);

        let req = sample_fleet_ask_request("ssn-v2", "card-9");
        let mut answers = BTreeMap::new();
        answers.insert("Pick or fill?".into(), "A".into());
        let rec = build_fleet_ask_record(
            &req,
            FleetAskOutcome::Answered,
            answers,
            "2026-05-28T00:00:09Z".into(),
        );
        append_record(&DecisionHistoryRecord::FleetAsk(rec)).unwrap();

        let listed = list_session_records("ssn-v2");
        assert_eq!(listed.len(), 1);
        match &listed[0] {
            DecisionHistoryRecord::FleetAsk(r) => assert_eq!(r.id, "card-9"),
            other => panic!("expected FleetAsk, got {other:?}"),
        }
    }

    /// A parked card is recorded twice: `timeout` when it parked, then its real
    /// outcome when the boss finally resolved it. The reader must show only the
    /// later one — the transcript card reads the first match, and the daily stats
    /// would otherwise count one card as two.
    #[test]
    fn a_re_recorded_card_reads_as_its_latest_outcome_only() {
        let tmp = temp_dir("fleet-ask-supersede");
        let _home = crate::paths::fleet_home_guard(&tmp);

        let req = sample_fleet_ask_request("ssn-sup", "card-sup");
        append_record(&DecisionHistoryRecord::FleetAsk(build_fleet_ask_record(
            &req,
            FleetAskOutcome::Timeout,
            BTreeMap::new(),
            "2026-05-28T00:10:00Z".into(),
        )))
        .unwrap();
        let mut answers = BTreeMap::new();
        answers.insert("Pick or fill?".into(), "A".into());
        append_record(&DecisionHistoryRecord::FleetAsk(build_fleet_ask_record(
            &req,
            FleetAskOutcome::Answered,
            answers,
            "2026-05-28T01:00:00Z".into(),
        )))
        .unwrap();

        let listed = list_session_records("ssn-sup");
        assert_eq!(listed.len(), 1, "{listed:?}");
        match &listed[0] {
            DecisionHistoryRecord::FleetAsk(r) => {
                assert_eq!(r.outcome, FleetAskOutcome::Answered);
                assert_eq!(
                    r.answers.get("Pick or fill?").map(String::as_str),
                    Some("A")
                );
            }
            other => panic!("expected FleetAsk, got {other:?}"),
        }
    }

    #[test]
    fn fleet_ask_record_mixes_with_other_kinds_on_timeline() {
        let tmp = temp_dir("fleet-ask-mixed");
        let _home = crate::paths::fleet_home_guard(&tmp);

        // v1 elicitation first, then a v2 fleet-ask later — both should
        // come back oldest-first from list_session_records().
        let elic_req = sample_request("ssn-mix", "elic-1");
        let elic_rec = build_elicitation_record(
            &elic_req,
            ElicitationOutcome::Declined,
            &HashMap::new(),
            "2026-05-28T00:00:01Z".into(),
        );
        append_record(&DecisionHistoryRecord::Elicitation(elic_rec)).unwrap();

        let fa_req = FleetAskRequest {
            parked: false,
            id: "fa-1".into(),
            session_id: "ssn-mix".into(),
            workspace_name: "claude-fleet".into(),
            ai_title: None,
            task: None,
            timestamp: "2026-05-28T00:00:02Z".into(),
            review_docs: vec![],
            task_complete: false,
            questions: vec![],
        };
        let fa_rec = build_fleet_ask_record(
            &fa_req,
            FleetAskOutcome::Cancelled,
            BTreeMap::new(),
            "2026-05-28T00:00:03Z".into(),
        );
        append_record(&DecisionHistoryRecord::FleetAsk(fa_rec)).unwrap();

        let listed = list_session_records("ssn-mix");
        assert_eq!(listed.len(), 2);
        assert_eq!(listed[0].id(), "elic-1");
        assert_eq!(listed[1].id(), "fa-1");
    }

    // ── Decision-card stats ──────────────────────────────────────────────

    /// Build an elicitation request whose first option is explicitly marked
    /// `(Recommended)`.
    /// An RFC3339 timestamp at `hh:mm:ss` on 2026-04-28 **local** time.
    ///
    /// A test that queries by calendar day must not hardcode a UTC instant.
    /// `collect_other_picks_for_date` compares `local_date_of(requested_at)`
    /// against the requested day — deliberately, since the daily report is
    /// per local day. On a UTC-7 machine `2026-04-28T02:00:00Z` is
    /// 2026-04-27 locally, so the record was correctly filtered out and the
    /// assertion saw zero picks. Building the instant from local time keeps
    /// these tests true at any UTC offset; noon is far enough from midnight
    /// that no offset (or DST shift) can move the date.
    fn local_ts(h: u32, m: u32, sec: u32) -> String {
        use chrono::TimeZone;
        let naive = chrono::NaiveDate::from_ymd_opt(2026, 4, 28)
            .expect("valid date")
            .and_hms_opt(h, m, sec)
            .expect("valid time");
        chrono::Local
            .from_local_datetime(&naive)
            .single()
            .expect("midday is unambiguous in every zone")
            .to_rfc3339()
    }

    fn recommended_request(session_id: &str, id: &str) -> ElicitationRequest {
        ElicitationRequest {
            parked: false,
            turn_completion: false,
            id: id.into(),
            session_id: session_id.into(),
            workspace_name: "claude-fleet".into(),
            ai_title: None,
            task: None,
            timestamp: local_ts(12, 0, 0),
            questions: vec![ElicitationQuestion {
                question: "Which approach?".into(),
                header: "Approach".into(),
                multi_select: false,
                options: vec![
                    ElicitationOption {
                        label: "Do it inline (Recommended)".into(),
                        description: "fast".into(),
                        preview: None,
                    },
                    ElicitationOption {
                        label: "Refactor first".into(),
                        description: "clean".into(),
                        preview: None,
                    },
                ],
            }],
        }
    }

    /// Accumulate a record using the day derived from its own requestedAt so
    /// the local-timezone date filter always matches, regardless of the host
    /// timezone the test runs in.
    fn accumulate_self(stats: &mut DecisionCardStats, rec: &DecisionHistoryRecord) {
        let ts = match rec {
            DecisionHistoryRecord::Elicitation(r) => &r.requested_at,
            DecisionHistoryRecord::FleetAsk(r) => &r.requested_at,
            DecisionHistoryRecord::PlanApproval(r) => &r.requested_at,
            DecisionHistoryRecord::UserPrompt(u) => &u.sent_at,
        };
        let date = local_date_of(ts).expect("parse date");
        accumulate_record(stats, rec, &date);
    }

    #[test]
    fn stats_count_recommended_hit() {
        let req = recommended_request("s", "c1");
        let mut answers = HashMap::new();
        answers.insert(
            "Which approach?".into(),
            "Do it inline (Recommended)".into(),
        );
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            local_ts(12, 0, 5),
        );
        let mut stats = DecisionCardStats::default();
        accumulate_self(&mut stats, &DecisionHistoryRecord::Elicitation(rec));
        let s = &stats.by_type["elicitation"];
        assert_eq!(s.triggered, 1);
        assert_eq!(s.answered, 1);
        assert_eq!(s.with_recommendation, 1);
        assert_eq!(s.recommended_hit, 1);
        assert_eq!(s.other_pick, 0);
        assert_eq!(s.latency_count, 1);
        assert!((s.latency_secs_sum - 5.0).abs() < 0.001);
    }

    #[test]
    fn stats_count_other_pick_over_recommended() {
        let req = recommended_request("s", "c2");
        let mut answers = HashMap::new();
        // User typed something not in the option list → "Other".
        answers.insert(
            "Which approach?".into(),
            "Just delete the whole module".into(),
        );
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            local_ts(12, 0, 3),
        );
        let mut stats = DecisionCardStats::default();
        accumulate_self(&mut stats, &DecisionHistoryRecord::Elicitation(rec));
        let s = &stats.by_type["elicitation"];
        assert_eq!(s.answered, 1);
        assert_eq!(
            s.with_recommendation, 1,
            "card offered a recommended option"
        );
        assert_eq!(s.recommended_hit, 0);
        assert_eq!(s.other_pick, 1);
    }

    #[test]
    fn stats_no_recommendation_denominator_zero() {
        // sample_request has two plain options, neither marked (Recommended).
        let req = sample_request("s", "c3");
        let mut answers = HashMap::new();
        answers.insert("Pick one?".into(), "A".into());
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            "2026-04-28T00:00:02Z".into(),
        );
        let mut stats = DecisionCardStats::default();
        accumulate_self(&mut stats, &DecisionHistoryRecord::Elicitation(rec));
        let s = &stats.by_type["elicitation"];
        assert_eq!(s.answered, 1);
        assert_eq!(s.with_recommendation, 0);
        assert_eq!(s.recommended_hit, 0);
        assert_eq!(s.other_pick, 0);
    }

    #[test]
    fn stats_count_non_answered_outcomes() {
        let mut stats = DecisionCardStats::default();
        for (id, outcome) in [
            ("t1", ElicitationOutcome::Timeout),
            ("t2", ElicitationOutcome::Declined),
            ("t3", ElicitationOutcome::HeartbeatLost),
        ] {
            let req = sample_request("s", id);
            let rec = build_elicitation_record(
                &req,
                outcome,
                &HashMap::new(),
                "2026-04-28T00:00:02Z".into(),
            );
            accumulate_self(&mut stats, &DecisionHistoryRecord::Elicitation(rec));
        }
        let s = &stats.by_type["elicitation"];
        assert_eq!(s.triggered, 3);
        assert_eq!(s.answered, 0);
        assert_eq!(s.timeout, 1);
        assert_eq!(s.declined, 1);
        assert_eq!(s.heartbeat_lost, 1);
        assert_eq!(s.latency_count, 0);
    }

    #[test]
    fn stats_fleet_ask_matched_vs_other() {
        // Matched option → not other; recommended present → hit.
        let mut req = sample_fleet_ask_request("s", "fa1");
        req.questions[0].options = vec![
            crate::mcp_ipc::FleetAskOption {
                label: "Commit now (Recommended)".into(),
                description: "ship".into(),
                preview: None,
            },
            crate::mcp_ipc::FleetAskOption {
                label: "Hold".into(),
                description: "wait".into(),
                preview: None,
            },
        ];
        let q = req.questions[0].question.clone();

        let mut hit_ans = BTreeMap::new();
        hit_ans.insert(q.clone(), "Commit now (Recommended)".into());
        let hit = build_fleet_ask_record(
            &req,
            FleetAskOutcome::Answered,
            hit_ans,
            "2026-05-28T00:00:04Z".into(),
        );

        let mut other_ans = BTreeMap::new();
        other_ans.insert(q, "actually revert everything".into());
        let other = build_fleet_ask_record(
            &req,
            FleetAskOutcome::Answered,
            other_ans,
            "2026-05-28T00:00:04Z".into(),
        );

        let mut stats = DecisionCardStats::default();
        accumulate_self(&mut stats, &DecisionHistoryRecord::FleetAsk(hit));
        accumulate_self(&mut stats, &DecisionHistoryRecord::FleetAsk(other));
        let s = &stats.by_type["fleet-ask"];
        assert_eq!(s.triggered, 2);
        assert_eq!(s.answered, 2);
        assert_eq!(s.with_recommendation, 2);
        assert_eq!(s.recommended_hit, 1);
        assert_eq!(s.other_pick, 1);
    }

    #[test]
    fn stats_keep_withdrawn_fleet_ask_out_of_declined() {
        let mut stats = DecisionCardStats::default();
        for (id, outcome) in [
            ("w1", FleetAskOutcome::Withdrawn),
            ("c1", FleetAskOutcome::Cancelled),
        ] {
            let req = sample_fleet_ask_request("s", id);
            let rec = build_fleet_ask_record(
                &req,
                outcome,
                BTreeMap::new(),
                "2026-05-28T00:00:04Z".into(),
            );
            accumulate_self(&mut stats, &DecisionHistoryRecord::FleetAsk(rec));
        }
        let s = &stats.by_type["fleet-ask"];
        assert_eq!(s.triggered, 2);
        assert_eq!(s.withdrawn, 1);
        assert_eq!(s.declined, 1, "only the boss's dismissal is a refusal");
        assert_eq!(
            serde_json::to_value(FleetAskOutcome::Withdrawn).unwrap(),
            serde_json::json!("withdrawn")
        );
        // Stats written before the counter existed still parse.
        let old: DecisionTypeStats = serde_json::from_value(serde_json::json!({
            "triggered": 1, "answered": 1, "declined": 0, "heartbeatLost": 0,
            "timeout": 0, "withRecommendation": 0, "recommendedHit": 0,
            "otherPick": 0, "latencySecsSum": 0.0, "latencyCount": 0
        }))
        .unwrap();
        assert_eq!(old.withdrawn, 0);
    }

    #[test]
    fn stats_plan_approval_outcomes() {
        let mk = |id: &str, outcome: PlanApprovalOutcome| {
            let req = PlanApprovalRequest {
                parked: false,
                id: id.into(),
                session_id: "s".into(),
                workspace_name: "claude-fleet".into(),
                ai_title: None,
                task: None,
                timestamp: "2026-06-01T00:00:00Z".into(),
                plan_content: "do stuff".into(),
                plan_file_path: None,
            };
            DecisionHistoryRecord::PlanApproval(build_plan_approval_record(
                &req,
                outcome,
                None,
                "2026-06-01T00:00:10Z".into(),
            ))
        };
        let mut stats = DecisionCardStats::default();
        accumulate_self(&mut stats, &mk("p1", PlanApprovalOutcome::Approved));
        accumulate_self(&mut stats, &mk("p2", PlanApprovalOutcome::Rejected));
        let s = &stats.by_type["plan-approval"];
        assert_eq!(s.triggered, 2);
        assert_eq!(s.answered, 1);
        assert_eq!(s.declined, 1);
        assert_eq!(s.with_recommendation, 0);
        assert_eq!(s.latency_count, 1);
    }

    #[test]
    fn collect_other_picks_only_grabs_other_answers() {
        let tmp = temp_dir("collect-other");
        let _home = crate::paths::fleet_home_guard(&tmp);

        // Card 1: user typed a free-text answer via "Other" → should be collected.
        let req_other = recommended_request("sess-collect", "other-1");
        let mut a1 = HashMap::new();
        a1.insert(
            "Which approach?".into(),
            "just rewrite it from scratch".into(),
        );
        let rec_other = build_elicitation_record(
            &req_other,
            ElicitationOutcome::Answered,
            &a1,
            local_ts(12, 0, 5),
        );
        append_record(&DecisionHistoryRecord::Elicitation(rec_other)).unwrap();

        // Card 2: user picked a listed option → must NOT be collected.
        let req_picked = recommended_request("sess-collect", "picked-1");
        let mut a2 = HashMap::new();
        a2.insert("Which approach?".into(), "Refactor first".into());
        let rec_picked = build_elicitation_record(
            &req_picked,
            ElicitationOutcome::Answered,
            &a2,
            local_ts(12, 0, 6),
        );
        append_record(&DecisionHistoryRecord::Elicitation(rec_picked)).unwrap();

        let picks = collect_other_picks_for_date("2026-04-28", 40);
        assert_eq!(
            picks.len(),
            1,
            "only the Other-answered card should be collected"
        );
        let ctx = &picks[0];
        assert_eq!(ctx.card_type, "elicitation");
        assert_eq!(ctx.question, "Which approach?");
        assert_eq!(ctx.user_choice, "just rewrite it from scratch");
        assert_eq!(ctx.options.len(), 2);
        assert!(ctx.options[0].contains("(Recommended)"));

        // A different day yields nothing.
        assert!(collect_other_picks_for_date("2020-01-01", 40).is_empty());
    }

    #[test]
    fn collect_other_picks_grabs_rejected_plan() {
        let tmp = temp_dir("collect-reject");
        let _home = crate::paths::fleet_home_guard(&tmp);

        let req = PlanApprovalRequest {
            parked: false,
            id: "plan-rej".into(),
            session_id: "sess-plan".into(),
            workspace_name: "claude-fleet".into(),
            ai_title: None,
            task: None,
            timestamp: local_ts(13, 0, 0),
            plan_content: "Step 1: delete everything\nStep 2: rewrite".into(),
            plan_file_path: None,
        };
        let resp = PlanApprovalResponse {
            id: "plan-rej".into(),
            decision: "reject".into(),
            edited_plan: None,
            feedback: Some("don't delete the tests".into()),
        };
        let rec = build_plan_approval_record(
            &req,
            PlanApprovalOutcome::Rejected,
            Some(&resp),
            local_ts(13, 0, 20),
        );
        append_record(&DecisionHistoryRecord::PlanApproval(rec)).unwrap();

        let picks = collect_other_picks_for_date("2026-04-28", 40);
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].card_type, "plan-approval");
        assert_eq!(picks[0].user_choice, "don't delete the tests");
        assert!(picks[0].question.contains("delete everything"));
    }

    #[test]
    fn stats_date_filter_excludes_other_days() {
        let req = recommended_request("s", "c-other-day");
        let mut answers = HashMap::new();
        answers.insert("Which approach?".into(), "Refactor first".into());
        let rec = build_elicitation_record(
            &req,
            ElicitationOutcome::Answered,
            &answers,
            local_ts(12, 0, 5),
        );
        let mut stats = DecisionCardStats::default();
        // Ask for a different day than the record's requestedAt.
        accumulate_record(
            &mut stats,
            &DecisionHistoryRecord::Elicitation(rec),
            "2020-01-01",
        );
        assert!(
            stats.by_type.is_empty(),
            "record on another day must be excluded"
        );
    }

    /// `list_session_decisions` used to be a synchronous Tauri command, so the
    /// main thread serialised every call and the read-then-append inside
    /// `sync_user_prompts_from_jsonl` could never interleave. Now that the
    /// command runs on a threadpool, two concurrent calls for the same session
    /// must still not append the same user prompt twice.
    #[test]
    fn concurrent_sync_does_not_duplicate_user_prompts() {
        let tmp = temp_dir("concurrent-sync");
        let _home = crate::paths::fleet_home_guard(&tmp);

        let session = "sess-concurrent";
        let jsonl = tmp.join("transcript.jsonl");
        let mut content = String::new();
        for i in 0..5 {
            content.push_str(&format!(
                r#"{{"type":"user","uuid":"u{i}","timestamp":"2026-04-28T00:00:0{i}Z","message":{{"role":"user","content":[{{"type":"text","text":"hello {i}"}}]}}}}"#
            ));
            content.push('\n');
        }
        fs::write(&jsonl, content).unwrap();

        const THREADS: usize = 8;
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(THREADS));
        let mut handles = Vec::new();
        for _ in 0..THREADS {
            let b = barrier.clone();
            let p = jsonl.clone();
            handles.push(std::thread::spawn(move || {
                // All threads enter the read-then-append window together.
                b.wait();
                let _ = sync_user_prompts_from_jsonl("sess-concurrent", &p);
            }));
        }
        for h in handles {
            h.join().unwrap();
        }

        let records = read_persisted_records(session);
        let ids: Vec<String> = records.iter().map(|r| r.id().to_string()).collect();
        let unique: std::collections::HashSet<&String> = ids.iter().collect();
        assert_eq!(
            ids.len(),
            unique.len(),
            "concurrent sync appended duplicate user-prompt records: {ids:?}"
        );
        assert_eq!(
            unique.len(),
            5,
            "each of the 5 prompts recorded exactly once"
        );
    }

    /// An old session answered today is appended in place, which moves neither
    /// the dir mtime nor the inode: the report must follow the reported change.
    #[test]
    fn a_watched_history_dir_picks_up_a_file_written_again() {
        use std::time::{Duration, SystemTime};
        let dir = tempfile::tempdir().unwrap();
        let start = SystemTime::now() - Duration::from_secs(3600);
        let put = |name: &str, age_secs: u64| {
            let p = dir.path().join(name);
            std::fs::write(&p, "{}\n").unwrap();
            std::fs::File::options()
                .write(true)
                .open(&p)
                .unwrap()
                .set_modified(SystemTime::now() - Duration::from_secs(age_secs))
                .unwrap();
            p
        };
        let old = put("old.jsonl", 7200);
        let recent = put("recent.jsonl", 10);
        put("notes.txt", 10);
        for gated in [false, true] {
            if gated {
                crate::json_dir_cache::gate_tree(dir.path());
            }
            assert_eq!(history_files_since(dir.path(), Some(start)), [recent.clone()]);
            assert_eq!(history_files_since(dir.path(), None).len(), 2);
        }
        put("old.jsonl", 5);
        crate::json_dir_cache::note_changed(&old);
        assert_eq!(history_files_since(dir.path(), Some(start)), [old.clone(), recent]);
        // The event for a file written to lately can be lost.
        put("recent.jsonl", 7200);
        assert_eq!(history_files_since(dir.path(), Some(start)), [old]);
    }
}
