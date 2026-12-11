//! Handoff — session-to-session relay for long-running work.
//!
//! When an agent senses its context is running long mid-plan, it registers a
//! handoff (`fleet handoff --note "..."`) instead of grinding to a halt. The
//! Stop hook (`fleet session idle`) then consumes the pending record the
//! moment the session yields its turn and spawns a fresh successor session
//! whose opening prompt carries the mandatory handoff note (plus plan/P
//! pointers when the work is a TASKS.md plan — the prd-context hook re-injects
//! the macro plan into the successor automatically).
//!
//! Why the Stop hook and not a desktop watcher: the hook runs on the machine
//! the session lives on, so local and remote workspaces behave identically,
//! there is zero polling latency, and the relay works even when the Fleet
//! desktop app is closed.
//!
//! File layout:
//! - `~/.fleet/handoffs/pending/<session_id>.json` — at most one un-consumed
//!   handoff per session; re-registering overwrites.
//! - `~/.fleet/handoffs/chain/<chain_id>.json` — consumed links, append-only.
//!   Chain membership is derived (last link's `to_session_id` == registering
//!   session) rather than threaded through process envs, so a successor that
//!   registers its own handoff continues the same chain without plumbing.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// A registered-but-not-yet-consumed handoff, keyed by the source session.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PendingHandoff {
    pub from_session_id: String,
    /// Workspace the successor session must be spawned in — the *session's* cwd,
    /// not the agent's shell cwd. See `predecessor_cwd`.
    pub workspace_path: String,
    /// Where the predecessor's shell was working when it registered the handoff,
    /// recorded only when it differs from `workspace_path` — under the Rule-3
    /// worktree workflow that is `<repo>/.worktrees/<task>`. The successor is
    /// told about it but is NOT spawned there: the same plan ends by merging and
    /// removing that worktree, which would delete the successor's own cwd and
    /// make the session invisible to the scan (its workspace dir is gone).
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub predecessor_cwd: Option<String>,
    /// Mandatory relay note: what's done, what's next, key files, gotchas.
    pub note: String,
    /// TASKS.md plan the relay continues, when the work is plan-bound.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub plan_id: Option<String>,
    /// Next P-item token (e.g. `P4`), when plan-bound.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_task: Option<String>,
    /// Model spec the source session was running, so the successor continues on
    /// the same model instead of silently falling back to the CLI default.
    /// `None` — including on pending files written before this field existed —
    /// means "let the CLI pick", preserving the old behaviour.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub model: Option<String>,
    /// Reasoning effort the source session was running; same rationale as
    /// `model`.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub effort: Option<String>,
    /// The goal of the stage this hop hands on — one sentence of "this stage is
    /// done when …". `None` leaves whatever the chain already has untouched.
    ///
    /// A stage is a step toward the task, never the task: the task's own goal
    /// lives in its profile ([`crate::task_profile`]) and a relay never writes
    /// it. Before 2026-12-07 this was mirrored into a goal-less task's profile,
    /// and on esp-os the first stage the boss picked became the whole task's
    /// finish line for three hops.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub goal: Option<String>,
    /// Optional note on why the stage goal changed, kept in
    /// [`HandoffChain::goal_history`]. Not required: a stage goal is expected
    /// to move from stage to stage, and the guard against narrowing the work
    /// sits on the task goal, which a relay cannot touch.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub goal_reason: Option<String>,
    /// Chain this handoff extends; a fresh uuid when the session starts one.
    pub chain_id: String,
    /// 1-based position of the *source* session in the chain.
    pub hop: u32,
    /// Epoch ms of registration — consumption past `EXPIRY_MS` is refused.
    pub created: u64,
    /// Agent source of the predecessor, so the successor is spawned with the
    /// same tool (`claude` handoffs relay to `claude`, `codex` to `codex`).
    /// Uses config/`agent_source` names ("claude-code" / "codex"). Defaults to
    /// "claude-code" for records written before this field existed.
    #[serde(default = "default_agent_source")]
    pub agent_source: String,
}

/// Serde default for [`PendingHandoff::agent_source`]: pending files written
/// before Codex support relayed only Claude sessions.
fn default_agent_source() -> String {
    "claude-code".to_string()
}

/// One consumed relay step: `from` yielded its turn and `to` was spawned.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct HandoffLink {
    pub from_session_id: String,
    pub to_session_id: String,
    pub note: String,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub plan_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub next_task: Option<String>,
    /// Epoch ms the successor was spawned.
    pub handed_at: u64,
}

/// One recorded change to a chain's stage goal. The first entry (a stage goal
/// being set at all) carries `from: None`; later ones carry the goal they
/// replaced and, when the hop gave one, its reason.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct GoalRevision {
    /// 1-based hop of the session that made the change.
    pub hop: u32,
    pub session_id: String,
    /// The objective being replaced; `None` the first time one is set.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub from: Option<String>,
    pub to: String,
    /// Why, in the words of the hop that changed it. `None` only on the first
    /// entry.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub reason: Option<String>,
    /// Epoch ms the change was recorded.
    pub at: u64,
}

/// A full relay chain. `links.len()` handoffs connect `links.len() + 1`
/// sessions; session N's transcript ends where session N+1's begins.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct HandoffChain {
    pub chain_id: String,
    pub workspace_path: String,
    /// Plan of the most recent plan-bound link, for grouping in the UI.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub plan_id: Option<String>,
    /// The current stage's goal, as of the latest hop that stated one. It is
    /// **not** the finish line: that is the task's goal (or, without one, the
    /// words that opened the task) — see [`crate::task_profile::FinishLine`].
    /// Chains recorded before 2026-12-07 used this field as the chain's whole
    /// objective; they now read as a stage goal too. `None` when no hop stated
    /// one.
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub goal: Option<String>,
    /// Every change to the stage goal, oldest first.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub goal_history: Vec<GoalRevision>,
    pub links: Vec<HandoffLink>,
}

impl HandoffChain {
    /// Ordered session ids on this chain (from -> ... -> latest to).
    pub fn session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::with_capacity(self.links.len() + 1);
        for l in &self.links {
            if ids.last().map(|s| s != &l.from_session_id).unwrap_or(true) {
                ids.push(l.from_session_id.clone());
            }
            ids.push(l.to_session_id.clone());
        }
        ids
    }

    /// 1-based hop of `session_id` on this chain, if present.
    pub fn hop_of(&self, session_id: &str) -> Option<u32> {
        self.session_ids()
            .iter()
            .position(|s| s == session_id)
            .map(|i| i as u32 + 1)
    }
}

/// Clip `note` to `limit` chars on a char boundary, marking the elision.
fn clip_note(note: &str, limit: usize) -> String {
    let note = note.trim();
    match note.char_indices().nth(limit) {
        None => note.to_string(),
        Some((byte, _)) => format!("{}…（已截断，全文见 show）", &note[..byte]),
    }
}

/// Render a roster of chains: identity and hop order only, no notes.
///
/// Notes are the bulk of a chain — on this developer's machine the 97 recorded
/// chains serialise to ~2.9 MB of JSON, which is not something an agent can
/// read. The index tells you *which* chain to ask about; `render_chain` (via
/// the `show` action) is where the notes live. Ordered most-recently-handed
/// first, since the chains an agent asks about are almost always recent.
pub fn render_chain_list(chains: &[HandoffChain]) -> String {
    if chains.is_empty() {
        return "no handoff chains recorded\n".to_string();
    }
    let last_handed = |c: &HandoffChain| c.links.iter().map(|l| l.handed_at).max().unwrap_or(0);
    let mut ordered: Vec<&HandoffChain> = chains.iter().collect();
    ordered.sort_by_key(|c| std::cmp::Reverse(last_handed(c)));
    let mut out = format!(
        "{} 条接力链（每一棒的 note 全文用 show 单独取）\n",
        ordered.len()
    );
    for c in ordered {
        let ids = c.session_ids();
        out.push_str(&format!(
            "\n{}  [{} 棒]  plan={}  ws={}\n",
            c.chain_id,
            ids.len(),
            c.plan_id.as_deref().unwrap_or("-"),
            c.workspace_path
        ));
        for (i, sid) in ids.iter().enumerate() {
            out.push_str(&format!("  {}. {sid}\n", i + 1));
        }
    }
    out
}

/// How much of each hop's note [`render_chain`] prints.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NoteView {
    /// Every version in full — the `show` action and the debug bundle.
    Full,
    /// Every version clipped to this many chars.
    Clipped(usize),
    /// Only version 1 (the chain's origin), clipped to this many chars; later
    /// versions are omitted. Used in the successor's opening prompt, which
    /// already carries the latest version in full — the versions in between
    /// are superseded by it.
    OriginOnly(usize),
}

/// Render a chain as agent-readable text: one block per hop, each carrying the
/// note that hop wrote when it handed the baton on.
///
/// The note is the chain's living brief: hop N writes version N by revising
/// version N-1, so the links double as its version history.
///
/// This is the affordance a relayed session needs to answer "what did the boss
/// originally ask?" — the chain's hop 1 is the origin of the work, which is not
/// necessarily the plan the current hop happens to be executing.
pub fn render_chain(chain: &HandoffChain, viewer: Option<&str>, notes: NoteView) -> String {
    render_chain_inner(chain, viewer, notes, None)
}

/// [`render_chain`] for the `show` entry points (`fleet__handoff action=show`,
/// `fleet handoff show`): the profile of the task the chain belongs to goes
/// right under the header, so the reader sees what kind of work this is and
/// the task's finish line before the hops.
pub fn render_chain_for_show(chain: &HandoffChain, viewer: Option<&str>) -> String {
    let head = chain.session_ids().into_iter().next().unwrap_or_default();
    let profile = crate::task_profile::view_for_session(&head);
    render_chain_inner(chain, viewer, NoteView::Full, Some((&head, &profile)))
}

/// The task-profile block of [`render_chain_for_show`]. `head` is the chain's
/// first hop: when the profile's task differs, the chain is a sub-task line
/// and the profile is its parent task's.
fn render_profile_block(head: &str, p: &crate::task_profile::TaskProfile) -> String {
    let whose = if p.task_id == head {
        format!("任务 {}", p.task_id)
    } else {
        format!("本链是子任务，所属任务 {}", p.task_id)
    };
    if p.updated == 0 {
        return format!("\n任务画像（{whose}）：未设置（类型按 general 处理）\n");
    }
    format!(
        "\n任务画像（{whose}）：类型 {}，任务目标：{}\n",
        p.task_type.as_str(),
        p.goal.as_deref().unwrap_or("（未设置）")
    )
}

fn render_chain_inner(
    chain: &HandoffChain,
    viewer: Option<&str>,
    notes: NoteView,
    profile: Option<(&str, &crate::task_profile::TaskProfile)>,
) -> String {
    let ids = chain.session_ids();
    let mut out = format!(
        "接力链 {}（{} 棒，plan={}，workspace={}）\n",
        chain.chain_id,
        ids.len(),
        chain.plan_id.as_deref().unwrap_or("-"),
        chain.workspace_path
    );
    if let Some((head, p)) = profile {
        out.push_str(&render_profile_block(head, p));
    }
    // The stage goal goes above the hops, next to the task profile, so a
    // reader sees which step the chain is on without reading every note.
    if let Some(goal) = chain.goal.as_deref() {
        out.push_str(&format!("\n本阶段目标（交接时写，不是任务的收工判据）：{goal}\n"));
        // Only revisions — the initial setting is the goal itself, already above.
        for rev in chain.goal_history.iter().filter(|r| r.from.is_some()) {
            out.push_str(&format!(
                "  改于第 {} 棒：「{}」→「{}」，理由：{}\n",
                rev.hop,
                rev.from.as_deref().unwrap_or(""),
                rev.to,
                rev.reason.as_deref().unwrap_or("（未说明）"),
            ));
        }
    }
    for (i, sid) in ids.iter().enumerate() {
        let mut marks = Vec::new();
        if i == 0 {
            marks.push("链的起点");
        }
        if viewer == Some(sid.as_str()) {
            marks.push("你自己");
        }
        let mark = if marks.is_empty() {
            String::new()
        } else {
            format!("  ← {}", marks.join("，"))
        };
        out.push_str(&format!("\n第 {} 棒  {sid}{mark}\n", i + 1));
        // Link i is the baton hop i handed to hop i+1; the last hop has none.
        if let Some(link) = chain.links.get(i) {
            let plan = match (&link.plan_id, &link.next_task) {
                (Some(p), Some(t)) => format!("（plan={p}, next={t}）"),
                (Some(p), None) => format!("（plan={p}）"),
                _ => String::new(),
            };
            let note = match notes {
                NoteView::Full => link.note.trim().to_string(),
                NoteView::Clipped(n) => clip_note(&link.note, n),
                NoteView::OriginOnly(n) if i == 0 => clip_note(&link.note, n),
                NoteView::OriginOnly(_) => continue,
            };
            out.push_str(&format!(
                "  第 {} 版交接文档（交给第 {} 棒时写）{plan}：\n",
                i + 1,
                i + 2
            ));
            for line in note.lines() {
                out.push_str("  ");
                out.push_str(line);
                out.push('\n');
            }
        }
    }
    out
}

/// Lightweight per-session relay position, embedded into `SessionInfo` so the
/// session card can render the "接力" (handoff) n/N chip without an extra round-trip.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct SessionHandoffInfo {
    pub chain_id: String,
    /// This session's 1-based position on the chain.
    pub hop: u32,
    /// Total sessions currently on the chain.
    pub chain_len: u32,
}

/// A pending handoff older than this is treated as abandoned and discarded
/// instead of spawning a successor (e.g. hook was disabled when the session
/// stopped, and it only fires again much later).
pub const EXPIRY_MS: u64 = 30 * 60 * 1000;

/// Hard ceiling on chain length — a relay loop (successor immediately hands
/// off again without progress) must not spawn sessions forever.
pub const MAX_CHAIN_HOPS: u32 = 1000;

fn handoffs_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("handoffs"))
}

fn pending_dir() -> Option<PathBuf> {
    handoffs_dir().map(|d| d.join("pending"))
}

pub(crate) fn chain_dir() -> Option<PathBuf> {
    handoffs_dir().map(|d| d.join("chain"))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

// ── registration ──────────────────────────────────────────────────────────────

/// Returned by [`register`] while the boss has switched handoff successors off.
/// Worded for the agent that reads it: no successor will come.
pub const HANDOFF_DISABLED_ERR: &str = "handoff successors are switched off in Fleet settings; \
     no successor session will be started — keep working in this session or report to the boss";

/// Register a handoff for `session_id`. Overwrites any previous un-consumed
/// registration by the same session. Fails when the chain the session sits on
/// has already reached `MAX_CHAIN_HOPS`.
#[allow(clippy::too_many_arguments)]
pub fn register(
    session_id: &str,
    workspace_path: &str,
    predecessor_cwd: Option<&str>,
    note: &str,
    plan_id: Option<&str>,
    next_task: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    goal: Option<&str>,
    goal_reason: Option<&str>,
    agent_source: &str,
) -> Result<PendingHandoff, String> {
    // Refuse up front rather than accept and never spawn: an agent told "ok"
    // ends its turn expecting a successor, and the plan would die with it.
    if !crate::resume_triggers::ResumeTriggersConfig::load().handoff_successor {
        return Err(HANDOFF_DISABLED_ERR.to_string());
    }
    let pdir = pending_dir().ok_or("cannot determine home dir")?;
    let cdir = chain_dir().ok_or("cannot determine home dir")?;
    // `goal` is the stage goal and stays on the chain. The task's goal lives in
    // its profile and a relay never writes it — not even to fill one that is
    // missing, which is how a single stage once became a whole task's goal.
    register_in(
        &pdir,
        &cdir,
        session_id,
        workspace_path,
        predecessor_cwd,
        note,
        plan_id,
        next_task,
        model,
        effort,
        goal,
        goal_reason,
        agent_source,
        now_ms(),
    )
}

#[allow(clippy::too_many_arguments)]
fn register_in(
    pending_dir: &Path,
    chain_dir: &Path,
    session_id: &str,
    workspace_path: &str,
    predecessor_cwd: Option<&str>,
    note: &str,
    plan_id: Option<&str>,
    next_task: Option<&str>,
    model: Option<&str>,
    effort: Option<&str>,
    goal: Option<&str>,
    goal_reason: Option<&str>,
    agent_source: &str,
    now: u64,
) -> Result<PendingHandoff, String> {
    let note = note.trim();
    if note.is_empty() {
        return Err("handoff note is required".to_string());
    }
    let goal = goal.map(str::trim).filter(|g| !g.is_empty());
    // Continue the chain this session was itself handed, if any.
    let (chain_id, hop) = match chain_containing_in(chain_dir, session_id) {
        Some(chain) => {
            if let Some(successor) = successor_of(&chain, session_id) {
                return Err(format!(
                    "session {session_id} already handed off to {successor} (chain {}) — \
                     refusing to relay the same baton twice; that successor owns the work now. \
                     If you were woken up after handing off (a parked card answered late, a watch \
                     firing, the user prompting you), answer and stop — do not register again.",
                    chain.chain_id
                ));
            }
            let hop = chain.hop_of(session_id).unwrap_or(1);
            if hop >= MAX_CHAIN_HOPS {
                return Err(format!(
                    "handoff chain {} already has {} hops (max {}) — refusing to extend; \
                     finish or surface the work instead",
                    chain.chain_id, hop, MAX_CHAIN_HOPS
                ));
            }
            (chain.chain_id, hop)
        }
        None => (uuid::Uuid::new_v4().to_string(), 1),
    };
    let blank = |s: &str| s.trim().is_empty();
    let rec = PendingHandoff {
        from_session_id: session_id.to_string(),
        workspace_path: workspace_path.to_string(),
        predecessor_cwd: predecessor_cwd
            .filter(|c| !c.trim().is_empty() && *c != workspace_path)
            .map(str::to_string),
        note: note.to_string(),
        plan_id: plan_id.map(str::to_string),
        next_task: next_task.map(str::to_string),
        model: model.filter(|m| !blank(m)).map(str::to_string),
        effort: effort.filter(|e| !blank(e)).map(str::to_string),
        goal: goal.map(str::to_string),
        goal_reason: goal_reason.filter(|r| !blank(r)).map(str::to_string),
        chain_id,
        hop,
        created: now,
        agent_source: {
            let s = agent_source.trim();
            if s.is_empty() {
                default_agent_source()
            } else {
                s.to_string()
            }
        },
    };
    fs::create_dir_all(pending_dir).map_err(|e| format!("create pending dir: {e}"))?;
    let path = pending_dir.join(format!("{session_id}.json"));
    let json = serde_json::to_string_pretty(&rec).map_err(|e| format!("serialize: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("write pending handoff: {e}"))?;
    Ok(rec)
}

/// Read a session's pending handoff without consuming it.
pub fn read_pending(session_id: &str) -> Option<PendingHandoff> {
    let dir = pending_dir()?;
    read_pending_in(&dir, session_id)
}

fn read_pending_in(dir: &Path, session_id: &str) -> Option<PendingHandoff> {
    let s = fs::read_to_string(dir.join(format!("{session_id}.json"))).ok()?;
    serde_json::from_str(&s).ok()
}

/// Cancel a session's pending handoff (e.g. the user prompted the session
/// again, taking over manually). Idempotent.
pub fn cancel_pending(session_id: &str) {
    if let Some(dir) = pending_dir() {
        let _ = fs::remove_file(dir.join(format!("{session_id}.json")));
    }
}

fn take_pending_in(dir: &Path, session_id: &str, now: u64) -> Option<PendingHandoff> {
    let path = dir.join(format!("{session_id}.json"));
    // Claim by rename before reading: two processes can watch the same turn end
    // (a dsh `turn/end` reaches the desktop and `fleet serve` alike), and only
    // the one whose rename lands may fire. The claimed name does not end in
    // `.json`, so nothing listing pending records sees it. Removing it before
    // anything else means even the expired path never fires twice.
    let claimed = dir.join(format!(
        "{session_id}.json.claim-{}-{}",
        std::process::id(),
        now
    ));
    fs::rename(&path, &claimed).ok()?;
    let rec = fs::read_to_string(&claimed)
        .ok()
        .and_then(|s| serde_json::from_str::<PendingHandoff>(&s).ok());
    let _ = fs::remove_file(&claimed);
    let rec = rec?;
    if now.saturating_sub(rec.created) > EXPIRY_MS {
        crate::log_debug(&format!(
            "handoff: pending record for {session_id} expired ({}ms old), discarded",
            now.saturating_sub(rec.created)
        ));
        return None;
    }
    Some(rec)
}

// ── chain archive ─────────────────────────────────────────────────────────────

fn record_link_in(
    dir: &Path,
    pending: &PendingHandoff,
    to_session_id: &str,
    now: u64,
) -> Result<(), String> {
    fs::create_dir_all(dir).map_err(|e| format!("create chain dir: {e}"))?;
    let path = dir.join(format!("{}.json", pending.chain_id));
    let mut chain = read_chain_file(&path).unwrap_or_else(|| HandoffChain {
        chain_id: pending.chain_id.clone(),
        workspace_path: pending.workspace_path.clone(),
        plan_id: None,
        goal: None,
        goal_history: Vec::new(),
        links: Vec::new(),
    });
    if pending.plan_id.is_some() {
        chain.plan_id = pending.plan_id.clone();
    }
    // The goal lands here rather than at registration because the chain file is
    // only created once a handoff is actually consumed; a registration that is
    // cancelled must leave no trace on the chain.
    if let Some(goal) = pending.goal.as_deref() {
        if chain.goal.as_deref() != Some(goal) {
            chain.goal_history.push(GoalRevision {
                hop: pending.hop,
                session_id: pending.from_session_id.clone(),
                from: chain.goal.clone(),
                to: goal.to_string(),
                reason: pending.goal_reason.clone(),
                at: now,
            });
            chain.goal = Some(goal.to_string());
        }
    }
    chain.links.push(HandoffLink {
        from_session_id: pending.from_session_id.clone(),
        to_session_id: to_session_id.to_string(),
        note: pending.note.clone(),
        plan_id: pending.plan_id.clone(),
        next_task: pending.next_task.clone(),
        handed_at: now,
    });
    let json = serde_json::to_string_pretty(&chain).map_err(|e| format!("serialize: {e}"))?;
    crate::atomic_json::write_atomic(&path, json.as_bytes())
        .map_err(|e| format!("write chain: {e}"))?;
    crate::json_dir_cache::note_changed(&path);
    Ok(())
}

/// Remove one `from -> to` link from a chain file (best effort — the callers
/// are already on an error path or fixing up after a spawn). A chain left with
/// no links is deleted rather than kept as an empty shell.
fn unlink_in(dir: &Path, chain_id: &str, from_session_id: &str, to_session_id: &str) {
    let path = dir.join(format!("{chain_id}.json"));
    let Some(mut chain) = read_chain_file(&path) else {
        return;
    };
    chain
        .links
        .retain(|l| !(l.from_session_id == from_session_id && l.to_session_id == to_session_id));
    if chain.links.is_empty() {
        let _ = fs::remove_file(&path);
    } else if let Ok(json) = serde_json::to_string_pretty(&chain) {
        let _ = crate::atomic_json::write_atomic(&path, json.as_bytes());
    }
    crate::json_dir_cache::note_changed(&path);
}

fn read_chain_file(path: &Path) -> Option<HandoffChain> {
    let s = fs::read_to_string(path).ok()?;
    serde_json::from_str(&s).ok()
}

/// One chain read in full, notes included. `None` when it is not recorded (or
/// does not parse). Reads the file on every call — nothing is cached.
pub fn read_chain(chain_id: &str) -> Option<HandoffChain> {
    let dir = chain_dir()?;
    read_chain_in(&dir, chain_id)
}

fn read_chain_in(dir: &Path, chain_id: &str) -> Option<HandoffChain> {
    // Chain ids name files; refuse anything that could step out of the dir.
    if chain_id.is_empty() || chain_id.contains(['/', '\\']) || chain_id.starts_with('.') {
        return None;
    }
    read_chain_file(&dir.join(format!("{chain_id}.json")))
}

/// Every recorded chain *without its notes*, unordered: each link's `note` is
/// empty and `goal_history` is empty; everything else (ids, workspace, plan,
/// stage goal, link order, `plan_id`/`next_task`/`handed_at`) is as on disk.
///
/// This is what listings and selection passes need. It comes from the
/// members-only cache, so it never parses or keeps the notes — which are
/// nearly all of the store's bytes (65 MB over 2,265 chains on 2026-12-09).
/// Callers that need the notes of a few chains fetch them with [`read_chain`].
pub fn list_chain_summaries() -> Vec<HandoffChain> {
    let Some(dir) = chain_dir() else {
        return Vec::new();
    };
    list_chain_summaries_in(&dir)
}

fn list_chain_summaries_in(dir: &Path) -> Vec<HandoffChain> {
    list_members_in(dir)
        .iter()
        .map(|(_, m)| m.to_summary())
        .collect()
}

/// Every chain recorded for `workspace_path`, in full (notes included). Only
/// that workspace's chain files are read; the rest are matched from the
/// members-only cache.
pub fn list_chains_for_workspace(workspace_path: &str) -> Vec<HandoffChain> {
    let Some(dir) = chain_dir() else {
        return Vec::new();
    };
    list_members_in(&dir)
        .iter()
        .filter(|(_, m)| m.workspace_path == workspace_path)
        .filter_map(|(stem, _)| read_chain_file(&dir.join(format!("{stem}.json"))))
        .collect()
}

/// A chain file read for membership only: who is on it, without the notes.
///
/// Notes are nearly all of a chain's bytes, and the lookups that run hottest —
/// `tools/list` in every session's `fleet mcp`, every desktop rescan — only ask
/// which chain a session id sits on. Caching whole [`HandoffChain`]s for that
/// kept the entire store resident (31 MB of JSON on 2026-10-30) in each of
/// those processes, held twice by [`crate::json_dir_cache::JsonDirCache`] and
/// cloned a third time per call: one `fleet mcp` went from 6 MB to ~110 MB
/// after its first `tools/list`. The same whole-chain cache behind the old
/// `list_chains` cost the desktop +126 MB resident (+189 MB peak) on its first
/// drift-check pass on 2026-12-09, so it is gone: this is the only chain cache.
#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct ChainMembers {
    chain_id: String,
    #[serde(default)]
    workspace_path: String,
    #[serde(default)]
    plan_id: Option<String>,
    /// The stage goal — a sentence, so it rides along without pulling in notes.
    #[serde(default)]
    goal: Option<String>,
    links: Vec<MemberLink>,
}

#[derive(Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct MemberLink {
    from_session_id: String,
    to_session_id: String,
    #[serde(default)]
    plan_id: Option<String>,
    #[serde(default)]
    next_task: Option<String>,
    #[serde(default)]
    handed_at: u64,
}

impl ChainMembers {
    /// The chain as a [`HandoffChain`] with empty notes and goal history.
    fn to_summary(&self) -> HandoffChain {
        HandoffChain {
            chain_id: self.chain_id.clone(),
            workspace_path: self.workspace_path.clone(),
            plan_id: self.plan_id.clone(),
            goal: self.goal.clone(),
            goal_history: Vec::new(),
            links: self
                .links
                .iter()
                .map(|l| HandoffLink {
                    from_session_id: l.from_session_id.clone(),
                    to_session_id: l.to_session_id.clone(),
                    note: String::new(),
                    plan_id: l.plan_id.clone(),
                    next_task: l.next_task.clone(),
                    handed_at: l.handed_at,
                })
                .collect(),
        }
    }

    /// Same order and dedup as [`HandoffChain::session_ids`].
    fn session_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = Vec::with_capacity(self.links.len() + 1);
        for l in &self.links {
            if ids.last().map(|s| s != &l.from_session_id).unwrap_or(true) {
                ids.push(l.from_session_id.clone());
            }
            ids.push(l.to_session_id.clone());
        }
        ids
    }
}

/// `(file stem, members)` for every chain file in `dir`.
fn list_members_in(dir: &Path) -> Vec<(String, ChainMembers)> {
    static CACHE: crate::json_dir_cache::JsonDirCache<ChainMembers> =
        crate::json_dir_cache::JsonDirCache::new();
    CACHE.load(dir)
}

/// Ordered session ids of every recorded chain — [`list_chain_summaries`] mapped
/// through [`HandoffChain::session_ids`], without loading any notes.
pub fn chain_session_ids() -> Vec<Vec<String>> {
    let Some(dir) = chain_dir() else {
        return Vec::new();
    };
    list_members_in(&dir)
        .iter()
        .map(|(_, m)| m.session_ids())
        .collect()
}

/// Chain id → stage goal, for every chain that has one. Read from the
/// members-only cache, so no notes are loaded.
pub fn chain_goal_index() -> std::collections::HashMap<String, String> {
    let Some(dir) = chain_dir() else {
        return Default::default();
    };
    list_members_in(&dir)
        .into_iter()
        .filter_map(|(_, m)| Some((m.chain_id, m.goal.filter(|g| !g.trim().is_empty())?)))
        .collect()
}

/// The chain a session appears on (as source or successor of any link).
pub fn chain_containing(session_id: &str) -> Option<HandoffChain> {
    let dir = chain_dir()?;
    chain_containing_in(&dir, session_id)
}

/// The session `session_id` already relayed to, if it has one.
///
/// A session appears as a link's `from` exactly once per baton it handed over,
/// so a hit here means the session is *retired*: its successor owns the work.
/// Both the registration path and the Stop-hook consumption path refuse on it,
/// because a retired session that gets woken up late (parked card answered
/// hours later, a watch firing again, a manual prompt) resumes with a context
/// that ends at "I just registered a handoff" and re-registers the same stale
/// baton — forking the chain into two successors at one hop number.
fn successor_of(chain: &HandoffChain, session_id: &str) -> Option<String> {
    chain
        .links
        .iter()
        .find(|l| l.from_session_id == session_id)
        .map(|l| l.to_session_id.clone())
}

/// [`successor_of`] against the chain store, for callers outside this module
/// that are about to *resume* a session: a hit means the session is retired and
/// waking it would run a second agent alongside the successor that owns the
/// work. Reads the store at call time rather than trusting a
/// [`crate::session::SessionInfo`] snapshot, whose `handoff` stamp can predate
/// the link.
pub fn successor_session_of(session_id: &str) -> Option<String> {
    let dir = chain_dir()?;
    successor_session_of_in(&dir, session_id)
}

fn successor_session_of_in(dir: &Path, session_id: &str) -> Option<String> {
    let chain = chain_containing_in(dir, session_id)?;
    successor_of(&chain, session_id)
}

/// Whether this session has passed its baton on — either a registration is
/// still pending (the Stop hook has not fired yet) or a link already records
/// the successor it spawned.
///
/// The wider of the two predicates: [`successor_session_of`] only sees the
/// second half, which is enough for a caller deciding whether to *resume* a
/// session (the successor is what it would collide with). A caller deciding
/// whether the turn should be *reported* as a finished task needs the first
/// half too — between `register` and the Stop hook firing there is no link yet,
/// and the turn has already ended in the plain text that the turn-completion
/// card reads as "forgot to use a card". Either way the task moved; it did not
/// end.
pub fn has_relayed(session_id: &str) -> bool {
    if session_id.is_empty() {
        return false;
    }
    read_pending(session_id).is_some() || successor_session_of(session_id).is_some()
}

/// Session-id → successor for every link in the store, built in one pass.
/// Same answer as [`successor_session_of`] per session, for callers that ask
/// about hundreds of sessions: that one re-reads every chain file per call.
pub fn successor_index() -> std::collections::HashMap<String, String> {
    let Some(dir) = chain_dir() else {
        return Default::default();
    };
    let mut map = std::collections::HashMap::new();
    for (_, chain) in list_members_in(&dir) {
        for l in &chain.links {
            // First link wins, matching `successor_of`'s `find`.
            map.entry(l.from_session_id.clone())
                .or_insert_with(|| l.to_session_id.clone());
        }
    }
    map
}

/// The first session of the relay chain `session_id` sits on, or `None` when
/// it sits on no chain. Reads chain membership only — never the notes — so it
/// is cheap enough to run on every `claude` launch.
pub fn chain_root_of(session_id: &str) -> Option<String> {
    let dir = chain_dir()?;
    chain_root_of_in(&dir, session_id)
}

fn chain_root_of_in(dir: &Path, session_id: &str) -> Option<String> {
    list_members_in(dir)
        .into_iter()
        .map(|(_, m)| m.session_ids())
        .find(|ids| ids.iter().any(|s| s == session_id))
        .and_then(|ids| ids.into_iter().next())
}

fn chain_containing_in(dir: &Path, session_id: &str) -> Option<HandoffChain> {
    let (stem, _) = list_members_in(dir).into_iter().find(|(_, m)| {
        m.links
            .iter()
            .any(|l| l.from_session_id == session_id || l.to_session_id == session_id)
    })?;
    read_chain_file(&dir.join(format!("{stem}.json")))
}

/// Session-id → relay position for every session on any chain. Built once per
/// scanner pass so per-session enrichment stays O(1).
pub fn session_handoff_index() -> std::collections::HashMap<String, SessionHandoffInfo> {
    let Some(dir) = chain_dir() else {
        return Default::default();
    };
    session_handoff_index_in(&dir)
}

fn session_handoff_index_in(dir: &Path) -> std::collections::HashMap<String, SessionHandoffInfo> {
    let mut map = std::collections::HashMap::new();
    for (_, chain) in list_members_in(dir) {
        let ids = chain.session_ids();
        let len = ids.len() as u32;
        for (i, sid) in ids.into_iter().enumerate() {
            map.insert(
                sid,
                SessionHandoffInfo {
                    chain_id: chain.chain_id.clone(),
                    hop: i as u32 + 1,
                    chain_len: len,
                },
            );
        }
    }
    map
}

/// Stamp relay positions onto scanned sessions. Called at scan-aggregation
/// time (not inside the mtime-cached per-session parse) because a
/// predecessor's chain membership changes when its successor spawns, without
/// its own jsonl ever being touched.
pub fn enrich_sessions(sessions: &mut [crate::session::SessionInfo]) {
    let idx = session_handoff_index();
    if idx.is_empty() {
        return;
    }
    for s in sessions.iter_mut() {
        s.handoff = idx.get(&s.id).cloned();
    }
}

// ── successor prompt + consumption ────────────────────────────────────────────

/// Opening prompt for the successor session. The prd-context hook re-injects
/// the full TASKS.md plan on top of this, so the prompt only needs the relay
/// note, the chain it sits on, and the concrete "resume here" pointer.
///
/// `prior` is the chain the predecessor is on (`None` when it is starting one).
/// From hop 3 onward the immediate note alone is a lossy view of the work: the
/// plan being relayed is frequently a mid-chain spinoff, so a successor asked
/// "what did the boss originally want" would otherwise answer from its own plan
/// and silently narrow the scope. Handing it the hop roster up front costs a few
/// hundred tokens and removes the need to know the affordance exists.
pub fn compose_successor_prompt(p: &PendingHandoff, prior: Option<&HandoffChain>) -> String {
    let mut out = String::new();
    out.push_str(&format!(
        "你是一次接力开发的第 {} 棒，接替上一个 session（{}）继续未完成的工作。\n\n",
        p.hop + 1,
        p.from_session_id
    ));
    out.push_str("上一棒留下的交接信息：\n\n---\n");
    out.push_str(&p.note);
    out.push_str("\n---\n\n");
    // Placed *after* the note delimiters so `codex_source::derive_codex_title`
    // still finds the note between them.
    //
    // The note is the chain's living brief, not a one-off message: whatever the
    // successor does not carry into its own `--note` is gone for every later
    // hop, so the revise-don't-rewrite instruction rides on every relay.
    out.push_str(&format!(
        "上面是这条链共用的**交接文档**（第 {v} 版，由第 {v} 棒写成），不是一次性留言。\
         你若再交棒，`--note` 要在这一版上改写出第 {next} 版，而不是从零写：\
         与老板对齐过的结论、踩过的坑原样保留（确已失效的写明为什么再删），\
         进度和下一步按你的实际情况重写。你没带过去的内容，后面每一棒都看不到。\
         上下文被压缩后要找回这份全文，调 `fleet__handoff` 传 action=\"show\"，末一版就是它。\n\n",
        v = p.hop,
        next = p.hop + 1
    ));
    // This prompt is where a successor picks up "棒" and the predecessor's
    // session id, and it then repeated both to the user verbatim ("上一棒
    // （cc38bdf4）"). The words stay here — parsers key on the lines above —
    // so the prompt says outright that they are not for the user.
    out.push_str(
        "「棒」「接力」和上面的 session id 是 Fleet 内部的说法，老板没见过定义。\
         跟老板提到之前的工作时说「之前那次调研」「前面已经做完的部分」，不说「上一棒」「第 3 棒」，也不报 session id；\
         交接文档里前任自己起的代号（方案 A/B、T0/Tc 这类）同样先换成它指的内容再说。\n\n",
    );
    if let Some(chain) = prior.filter(|c| !c.links.is_empty()) {
        let ran = chain.session_ids().len();
        out.push_str(&format!(
            "在你之前这条链已经跑过 {ran} 棒（你是第 {}，尚未记入链；末棒即交接给你的那一棒）。\
             老板若问「最开始的问题」「这个 chain 一开始要干什么」，指的是**第 1 棒的起点**，\
             不是你手上的 plan——链中段常派生出新 plan，别拿它当原始诉求。\n\n",
            ran + 1
        ));
        out.push_str(&render_chain(chain, None, NoteView::OriginOnly(200)));
        out.push_str(
            "\n交接文档的每一个历史版本：调 `fleet__handoff` 传 action=\"show\"（CLI 等价 \
             `fleet handoff show <session id>`）。",
        );
        if p.agent_source == "claude-code" {
            out.push_str(
                "要看某一棒当时真正发生了什么（含老板逐字的原始 prompt），读它的 transcript：\
                 `find ~/.claude/projects -name \"<session id>.jsonl\"`。",
            );
        }
        out.push_str("\n\n");
    }
    if let Some(cwd) = &p.predecessor_cwd {
        out.push_str(&format!(
            "上一棒的代码工作在 `{cwd}`（多半是 Rule 3 的 worktree），而你被启动在会话原本的 workspace 里。\
             该目录若仍存在，先 `cd` 进去再继续；若计划已合并、worktree 已清理，就留在当前目录。\n\n"
        ));
    }
    if let Some(plan) = &p.plan_id {
        match &p.next_task {
            Some(t) => out.push_str(&format!(
                "本次接力属于 TASKS.md plan `{plan}`，Fleet 已把你归属到该 plan 的 {t}。直接从 {t} 继续执行，直到整个 plan 完成。\n"
            )),
            None => out.push_str(&format!(
                "本次接力属于 TASKS.md plan `{plan}`，Fleet 已把你归属到该 plan。从第一个未完成的 P 继续执行，直到整个 plan 完成。\n"
            )),
        }
        out.push_str(
            "plan 的完整任务清单会由 prd-context hook 自动注入你的上下文，以 TASKS.md 为准。\n",
        );
        out.push_str(
            "若该 plan 在一棵计划树里（带 `parent=` 或有子 plan），做完最后一个 P 后 Fleet 会按树的顺序\
             把你的焦点切到下一个未完成的 plan 并指示下一个 P——按提示继续，别因为一个 plan 完成就收工。\n",
        );
    } else {
        out.push_str("按交接信息继续完成这项工作。\n");
    }
    out.push_str(
        "\n接手第一件事：交接信息里若含「测试已过 / build 绿 / 接口返回 X」这类**声称的**验证结论，\
         别直接信任——先自己重跑对应的验证命令，确认它当下仍然成立，再据此往下做。\
         上一棒的声称可能是伪造的，也可能在交接后已经失效；不核实就继续，会把未经证实的结论沿接力链一路传下去。\n",
    );
    out.push_str(
        "\n若你的上下文也接近上限，先用 `fleet handoff --note \"<在这一版交接文档上改写出的新一版>\"` 注册下一棒再结束 turn，不要中途弃工。",
    );
    out
}

/// The paragraph appended to the successor's prompt for each watch that moved
/// with the baton, so it doesn't re-arm a duplicate of a wait it already owns.
///
/// Empty when nothing moved — the common case, and the prompt must not grow a
/// dangling header for zero watches.
fn carried_watch_notice(carried: &[crate::watch::WatchRecord]) -> String {
    if carried.is_empty() {
        return String::new();
    }
    let mut out = String::from(
        "\n\n上一棒挂的 watch 已随接力棒转到**你**名下（条件满足时叫醒的是你，不是它）：\n",
    );
    for r in carried {
        out.push_str(&format!(
            "- `{}` —— 等的是：{}\n",
            r.id,
            r.note.as_deref().unwrap_or(&r.until_cmd)
        ));
    }
    out.push_str(
        "别重挂一个条件相同的 watch（会变成两个 watch 叫醒同一个你）；\
         确定不再需要就 `fleet__watch` 传 action=\"stop\" 停掉。\n",
    );
    out
}

/// Stamp the successor's plan attribution in the `task_progress` side-channel.
///
/// Fleet spawns the successor, so it alone knows both the new session id and the
/// plan being relayed. Recording it here means the successor's card shows plan
/// progress from its first scan, instead of depending on the agent noticing the
/// `fleet plan resume` instruction in its opening prompt. A free-form relay
/// (no `plan_id`) attributes nothing — there is no plan to point at.
///
/// Takes an explicit record dir so tests don't race the process-global
/// `FLEET_HOME` that other suites mutate.
fn attribute_successor_in(dir: &Path, pending: &PendingHandoff, to_sid: &str) {
    let Some(plan_id) = pending.plan_id.as_deref() else {
        return;
    };
    let ws = Path::new(&pending.workspace_path);
    let current = crate::prd_tasks::resolve_current_task(ws, plan_id, pending.next_task.as_deref())
        .unwrap_or(None);
    // `register` stores the raw cwd, which may be a worktree. Stamp the main
    // checkout instead, matching what `fleet plan resume/check` record — the
    // card's workspace check compares main roots.
    let ws_root =
        crate::prd_tasks::discover_main_checkout_root(ws).unwrap_or_else(|| ws.to_path_buf());
    if let Err(e) = crate::task_progress::set_current_in(
        dir,
        to_sid,
        &ws_root.to_string_lossy(),
        plan_id,
        current,
    ) {
        crate::log_debug(&format!(
            "handoff: could not attribute successor {to_sid} to plan {plan_id}: {e}"
        ));
    }
}

/// Stop-hook entrypoint: consume `session_id`'s pending handoff (if any),
/// spawn the successor session, and archive the chain link. Returns the new
/// session id when a relay fired. Errors never propagate to the hook exit
/// code — callers log and move on.
pub fn consume_and_spawn(session_id: &str) -> Result<Option<String>, String> {
    // A registration made before the switch was turned off: drop it, so it
    // cannot fire on some later Stop after the switch comes back on.
    if !crate::resume_triggers::ResumeTriggersConfig::load().handoff_successor {
        if read_pending(session_id).is_some() {
            cancel_pending(session_id);
            crate::log_debug(&format!("handoff: dropped {session_id}'s pending relay, {HANDOFF_DISABLED_ERR}"));
        }
        return Ok(None);
    }
    let pdir = pending_dir().ok_or("cannot determine home dir")?;
    let cdir = chain_dir().ok_or("cannot determine home dir")?;
    let progress = crate::task_progress::progress_dir();
    consume_and_spawn_full(
        &pdir,
        &cdir,
        progress.as_deref(),
        crate::watch::watches_dir().as_deref(),
        crate::resource_queue::state_path().ok().as_deref(),
        session_id,
        now_ms(),
        spawn_successor_by_source,
    )
}

/// Real successor spawner: routes to the predecessor's agent source via
/// [`crate::agent_source::spawn_session`], so a Claude handoff relays to
/// `claude` and a Codex handoff to `codex`. The [`HANDOFF_ENTRYPOINT`] stamp is
/// honoured by the Claude source (`CLAUDE_CODE_ENTRYPOINT`); the Codex source
/// ignores it and instead carries its Fleet-owned marker via the launch env
/// (see `codex_launch`).
fn spawn_successor_by_source(
    agent_source: &str,
    workspace_path: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
    entrypoint: &str,
    session_id: Option<&str>,
) -> Result<crate::session_launch::SpawnSessionResponse, String> {
    crate::agent_source::spawn_session(
        agent_source,
        &crate::agent_source::SpawnSpec {
            workspace_path: workspace_path.to_string(),
            prompt: prompt.to_string(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            permission_mode: permission_mode.map(str::to_string),
            session_id: session_id.map(str::to_string),
            entrypoint: entrypoint.to_string(),
            images: Vec::new(),
            spawned_by: None,
        },
    )
}

/// `consume_and_spawn` against explicit record dirs and an injectable spawner,
/// so tests can observe exactly which launch flags the successor receives
/// without starting a real `claude` process. The spawner's first argument is
/// the predecessor's `agent_source`, so tests can assert the relay routes to
/// the right tool.
#[cfg(test)]
fn consume_and_spawn_in<S>(
    pending_dir: &Path,
    chain_dir: &Path,
    progress_dir: Option<&Path>,
    watches_dir: Option<&Path>,
    session_id: &str,
    now: u64,
    spawn: S,
) -> Result<Option<String>, String>
where
    S: FnOnce(
        &str,
        &str,
        &str,
        Option<&str>,
        Option<&str>,
        Option<&str>,
        &str,
        Option<&str>,
    ) -> Result<crate::session_launch::SpawnSessionResponse, String>,
{
    consume_and_spawn_full(pending_dir, chain_dir, progress_dir, watches_dir, None, session_id, now, spawn)
}

/// [`consume_and_spawn_in`], also moving the predecessor's session leases
/// (`resources_state`: the resource queue's state file) to the successor.
#[allow(clippy::too_many_arguments)]
fn consume_and_spawn_full<S>(
    pending_dir: &Path,
    chain_dir: &Path,
    progress_dir: Option<&Path>,
    watches_dir: Option<&Path>,
    resources_state: Option<&Path>,
    session_id: &str,
    now: u64,
    spawn: S,
) -> Result<Option<String>, String>
where
    S: FnOnce(
        &str,
        &str,
        &str,
        Option<&str>,
        Option<&str>,
        Option<&str>,
        &str,
        Option<&str>,
    ) -> Result<crate::session_launch::SpawnSessionResponse, String>,
{
    let Some(pending) = take_pending_in(pending_dir, session_id, now) else {
        return Ok(None);
    };
    // Backstop for the refusal in `register_in`: a record written by an older
    // build — or between a take and its link — must not spawn a second
    // successor for a session that already relayed. The record is already gone
    // (take removes first), so dropping it here retires it for good.
    // Doubles as the successor's chain view: the same lookup answers both "has
    // this session already relayed?" and "what ran before it?".
    let prior = chain_containing_in(chain_dir, session_id);
    if let Some(chain) = &prior {
        if let Some(successor) = successor_of(chain, session_id) {
            crate::log_debug(&format!(
                "handoff: {session_id} already relayed to {successor} (chain {}); \
                 discarding a second pending record instead of forking the chain",
                chain.chain_id
            ));
            return Ok(None);
        }
    }
    // Watches the predecessor armed move to the successor below, once the spawn
    // has actually produced an id. Read them here, before the spawn, so the
    // successor's opening prompt can name what it inherited.
    let carried: Vec<crate::watch::WatchRecord> = watches_dir
        .map(|d| crate::watch::for_session_in(d, session_id))
        .unwrap_or_default();
    let leases: Vec<crate::resource_queue::ResourceRequest> = resources_state
        .map(|p| crate::resource_queue::lease::leases_of_at(p, session_id))
        .unwrap_or_default();
    let mut prompt = compose_successor_prompt(&pending, prior.as_ref());
    prompt.push_str(&carried_watch_notice(&carried));
    prompt.push_str(&carried_lease_notice(&leases));
    // Link before spawn when the id is ours to assign. The successor's first
    // act is its SessionStart hook, and Fleet's notes-hint hook answers "whose
    // notes may this session read?" by finding the session on a chain — so the
    // link must be on disk before the child can possibly look. Claude takes a
    // caller-assigned `--session-id`; Codex mints its own thread id after
    // launch, so for Codex the link can only follow the spawn (its rollout has
    // no SessionStart hook to race anyway).
    let pre_assigned = (crate::agent_source::normalize_tool(&pending.agent_source) == "claude")
        .then(|| uuid::Uuid::new_v4().to_string());
    if let Some(id) = &pre_assigned {
        record_link_in(chain_dir, &pending, id, now)?;
    }
    // The relay continues the predecessor's work, so it continues on the
    // predecessor's model and effort. Falling through to the CLI default here
    // would silently switch models mid-plan. `permission_mode` is deliberately
    // left to the default: a relay should not inherit an elevated mode.
    // A codex successor's first prompt is rendered before it has an id; the
    // predecessor tells it which task — and which role — it continues.
    let spawned = crate::codex_launch::with_continuation(&pending.from_session_id, || {
        spawn(
            &pending.agent_source,
            &pending.workspace_path,
            &prompt,
            pending.model.as_deref(),
            pending.effort.as_deref(),
            None,
            HANDOFF_ENTRYPOINT,
            pre_assigned.as_deref(),
        )
    })
    .and_then(|resp| {
        resp.session_id
            .ok_or_else(|| "spawn returned no session id".to_string())
    });
    let to_sid = match spawned {
        Ok(id) => id,
        Err(e) => {
            // A link to a successor that never started would make the
            // consume-side backstop refuse to relay this session ever again.
            if let Some(id) = &pre_assigned {
                unlink_in(chain_dir, &pending.chain_id, &pending.from_session_id, id);
            }
            return Err(e);
        }
    };
    if let Some(dir) = progress_dir {
        attribute_successor_in(dir, &pending, &to_sid);
    }
    // The baton carries the waits with it: whatever the predecessor was
    // watching for now resumes the successor instead. Without this the retired
    // session gets resurrected by its own timer and works the same tree as its
    // successor (see `watch::transfer_session`).
    if let Some(dir) = watches_dir {
        let moved = crate::watch::transfer_session_in(
            dir,
            session_id,
            &to_sid,
            pending.model.as_deref(),
            pending.effort.as_deref(),
            Some(&pending.agent_source),
        );
        if !moved.is_empty() {
            crate::log_debug(&format!(
                "handoff: moved {} watch(es) from {session_id} to {to_sid}: {}",
                moved.len(),
                moved
                    .iter()
                    .map(|r| r.id.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    // Leases go with the work, so the resources stay held across the relay
    // (the queue's own lease check would move them too, lazily).
    if let (Some(path), false) = (resources_state, leases.is_empty()) {
        if let Err(e) = crate::resource_queue::lease::transfer_session_at(path, session_id, &to_sid) {
            crate::log_debug(&format!("handoff: moving {session_id}'s leases failed: {e}"));
        }
    }
    match pre_assigned.as_deref() {
        Some(id) if id == to_sid => {}
        Some(id) => {
            // The source ignored the pre-assigned id; keep the chain truthful.
            unlink_in(chain_dir, &pending.chain_id, &pending.from_session_id, id);
            record_link_in(chain_dir, &pending, &to_sid, now)?;
        }
        None => record_link_in(chain_dir, &pending, &to_sid, now)?,
    }
    crate::log_debug(&format!(
        "handoff: relayed session {} -> {} (chain {}, hop {} -> {})",
        session_id,
        to_sid,
        pending.chain_id,
        pending.hop,
        pending.hop + 1
    ));
    Ok(Some(to_sid))
}

/// The successor's note on the leases it inherits (agent-facing, Chinese like
/// the rest of the relay prompt).
fn carried_lease_notice(leases: &[crate::resource_queue::ResourceRequest]) -> String {
    if leases.is_empty() {
        return String::new();
    }
    let mut out = String::from("\n\n**你继承了上一棒的资源租约**（已转到你名下，用完记得 `fleet resource release`）：\n");
    for l in leases {
        let state = if l.granted_ms.is_some() { "持有中" } else { "排队中，用 `fleet resource mine` 查" };
        out.push_str(&format!(
            "- {} [{}] {state}{}\n",
            l.id,
            crate::resource_queue::format_needs(&l.needs),
            l.note.as_deref().map(|n| format!(" — {n}")).unwrap_or_default()
        ));
    }
    out
}

/// `CLAUDE_CODE_ENTRYPOINT` for relay-spawned sessions, so the scanner (and
/// humans reading transcripts) can tell them apart from user-initiated ones.
pub const HANDOFF_ENTRYPOINT: &str = "claw-fleet-handoff";

#[cfg(test)]
mod tests {
    use super::*;

    /// Live end-to-end (M3 P11 acceptance): a Codex handoff must relay to a
    /// *Codex* successor, not silently fall back to `claude`. Register a
    /// pending handoff whose `agent_source` is "codex", consume it through the
    /// real source-routing spawner, and confirm a Codex session was launched
    /// (non-empty successor thread id). Ignored — spawns a real `codex`.
    ///   `cargo test -p claw-fleet-core handoff::tests::live_codex_handoff -- --ignored`
    #[test]
    #[ignore = "spawns a real codex session; run manually with --ignored"]
    fn live_codex_handoff_relays_to_codex_successor() {
        let (root, pdir, cdir) = fresh_dirs("live-codex-relay");
        let ws = std::env::temp_dir().join(format!("fleet-codex-relay-ws-{}", std::process::id()));
        fs::create_dir_all(&ws).unwrap();
        register_in(
            &pdir,
            &cdir,
            "pred-thread",
            ws.to_str().unwrap(),
            None,
            "relay to codex",
            None,
            None,
            None,
            None,
            None,
            None,
            "codex",
            now_ms(),
        )
        .unwrap();

        // Real spawner: routes by agent_source → CodexSource::spawn → codex exec.
        let to = consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "pred-thread",
            now_ms(),
            spawn_successor_by_source,
        )
        .expect("consume should not error")
        .expect("a successor session id");

        assert!(
            to.len() >= 8 && to.contains('-'),
            "successor is a codex thread id (uuid-shaped): {to}"
        );
        // The successor rollout must carry the Fleet originator (proves it went
        // through the codex launcher, not the claude spawner).
        let owned = crate::agent_source::build_sources()
            .iter()
            .find(|s| s.api_name() == "codex")
            .map(|s| s.scan_sessions())
            .unwrap_or_default()
            .into_iter()
            .any(|si| si.id == to && si.entrypoint.as_deref() == Some("fleet"));
        assert!(owned, "successor {to} scans as a Fleet-owned codex session");

        let _ = fs::remove_dir_all(&root);
        let _ = fs::remove_dir_all(&ws);
    }

    /// Hop 1 states the stage goal; it lands on the chain as revision 1 with
    /// no reason (nothing was revised).
    #[test]
    fn the_first_stage_goal_carries_to_the_chain() {
        let (_root, pdir, cdir) = fresh_dirs("goal-first");
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "note",
            None,
            None,
            None,
            None,
            Some("27 页前端全重写并切到 Go 后端上线"),
            None,
            "claude-code",
            1000,
        )
        .unwrap();
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();

        let chain = chain_containing_in(&cdir, "s2").unwrap();
        assert_eq!(
            chain.goal.as_deref(),
            Some("27 页前端全重写并切到 Go 后端上线")
        );
        assert_eq!(chain.goal_history.len(), 1);
        let rev = &chain.goal_history[0];
        assert_eq!(rev.hop, 1);
        assert_eq!(rev.from, None, "nothing was replaced");
        assert_eq!(rev.reason, None, "setting the first goal revises nothing");
    }

    /// A stage goal is meant to move from stage to stage: a later hop states
    /// the next one without owing a reason, and the change is still on record.
    /// (Narrowing the *task* is what the task goal's reason rule guards, and a
    /// relay cannot touch the task goal at all.)
    #[test]
    fn a_later_hop_moves_to_the_next_stage_without_a_reason() {
        let (_root, pdir, cdir) = fresh_dirs("goal-stage");
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "note",
            None,
            None,
            None,
            None,
            Some("Passport 运行中不再写 Flash"),
            None,
            "claude-code",
            1000,
        )
        .unwrap();
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();

        register_in(
            &pdir,
            &cdir,
            "s2",
            "/ws",
            None,
            "note",
            None,
            None,
            None,
            None,
            Some("muu 的 SD 卡虚拟 Flash 落地"),
            None,
            "claude-code",
            2000,
        )
        .expect("a new stage goal needs no reason");
        let taken = take_pending_in(&pdir, "s2", 2001).unwrap();
        record_link_in(&cdir, &taken, "s3", 2002).unwrap();

        let chain = chain_containing_in(&cdir, "s3").unwrap();
        assert_eq!(chain.goal.as_deref(), Some("muu 的 SD 卡虚拟 Flash 落地"));
        let rev = chain.goal_history.last().unwrap();
        assert_eq!(rev.from.as_deref(), Some("Passport 运行中不再写 Flash"));
        assert_eq!(rev.reason, None);
    }

    /// Relay one hop of the main line `from` -> `to` through the real
    /// registration path, stating `stage` as the stage goal.
    fn relay_with_stage_goal(from: &str, to: &str, stage: &str) {
        register(
            from, "/ws", None, "note", None, None, None, None, Some(stage), None, "claude-code",
        )
        .expect("register");
        let taken = take_pending_in(&pending_dir().unwrap(), from, now_ms()).unwrap();
        record_link_in(&chain_dir().unwrap(), &taken, to, now_ms()).unwrap();
    }

    /// Replay of esp-os 2026-12-06 (chain 9bdcf716): the boss opened the task
    /// with a whole-architecture brief and no task goal was ever written; hop 1
    /// handed off with a `--goal` naming only the first stage the boss picked.
    /// The task goal must stay unwritten, the stage goal must land on the
    /// chain, and hop 2's injection must anchor on the boss's opening words
    /// with the stage as a separate line — judging "done" by the former.
    #[test]
    fn replay_a_narrow_relay_goal_never_becomes_the_task_goal() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(home.path());
        let transcript = home.path().join("lead.jsonl");
        fs::write(
            &transcript,
            concat!(
                r#"{"type":"summary","summary":"s"}"#,
                "\n",
                r#"{"type":"user","uuid":"u1","message":{"role":"user","content":"四档设备 + 四条架构原则：把系统架构统一起来"}}"#,
                "\n",
            ),
        )
        .unwrap();
        crate::launch_spec::record("lead", None, None);
        crate::launch_spec::note_transcript("lead", transcript.to_str().unwrap());

        relay_with_stage_goal("lead", "hop2", "Passport（C3）运行中不再写 Flash");

        let profile_goal = crate::task_profile::read("lead").and_then(|p| p.goal);
        assert_eq!(profile_goal, None, "a relay never writes the task goal");
        let chain = chain_containing("hop2").unwrap();
        assert_eq!(chain.goal.as_deref(), Some("Passport（C3）运行中不再写 Flash"));

        let ws = home.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let out = crate::prd_tasks::render_active_plans_reminder(&ws, Some("hop2"))
            .expect("the goal block injects on its own");
        assert!(
            out.contains("老板在这个任务里的第一句原话：「四档设备 + 四条架构原则：把系统架构统一起来」"),
            "{out}"
        );
        assert!(out.contains("fleet__task action=set"), "asks for the task goal: {out}");
        assert!(
            out.contains("本阶段目标（你是第 2/2 棒）：Passport（C3）运行中不再写 Flash"),
            "{out}"
        );
        assert!(out.contains("收工的判据是**老板原话所说的那件事**达成"), "{out}");
        assert!(!out.contains("本任务目标："), "the stage is not presented as the task goal: {out}");

        assert_eq!(
            crate::task_profile::finish_line_for_session("hop2"),
            Some(crate::task_profile::FinishLine::OpeningWords(
                "四档设备 + 四条架构原则：把系统架构统一起来".into()
            ))
        );
        let gate = crate::chain_completion_gate::refusal_for("hop2", true).expect("hop 2 is gated");
        assert!(gate.contains("把系统架构统一起来"), "the gate quotes the boss: {gate}");
        assert!(gate.contains("Passport"), "the stage rides along as context: {gate}");
    }

    /// A task that already has a goal: a hop handing off with a different
    /// `--goal` is not refused (it is a stage, not a rewrite of the task), and
    /// the task goal stays exactly as it was.
    #[test]
    fn a_stage_goal_neither_conflicts_with_nor_rewrites_the_task_goal() {
        let home = tempfile::tempdir().unwrap();
        let _home = crate::paths::fleet_home_guard(home.path());
        let by = crate::task_profile::ProfileSetter::Agent;
        crate::task_profile::set("lead", None, Some("四档设备的系统架构统一"), None, by).unwrap();

        relay_with_stage_goal("lead", "hop2", "Passport 运行中不再写 Flash");
        relay_with_stage_goal("hop2", "hop3", "muu 的 SD 卡虚拟 Flash");

        let p = crate::task_profile::read("lead").unwrap();
        assert_eq!(p.goal.as_deref(), Some("四档设备的系统架构统一"));
        assert_eq!(p.goal_history.len(), 1, "no relay touched the task goal");
        assert_eq!(chain_containing("hop3").unwrap().goal.as_deref(), Some("muu 的 SD 卡虚拟 Flash"));

        let ws = home.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        let out = crate::prd_tasks::render_active_plans_reminder(&ws, Some("hop3")).unwrap();
        assert!(out.contains("本任务目标：四档设备的系统架构统一"), "{out}");
        assert!(out.contains("本阶段目标（你是第 3/3 棒）：muu 的 SD 卡虚拟 Flash"), "{out}");
        assert!(out.contains("收工的判据是**任务目标**达成"), "{out}");
    }

    /// A reason, when a hop gives one, is kept with the revision.
    #[test]
    fn a_reasoned_change_is_recorded() {
        let (_root, pdir, cdir) = fresh_dirs("goal-revise");
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "note",
            None,
            None,
            None,
            None,
            Some("原目标"),
            None,
            "claude-code",
            1000,
        )
        .unwrap();
        let t1 = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &t1, "s2", 1002).unwrap();

        register_in(
            &pdir,
            &cdir,
            "s2",
            "/ws",
            None,
            "note",
            None,
            None,
            None,
            None,
            Some("新目标"),
            Some("老板本回合改了路线"),
            "claude-code",
            2000,
        )
        .unwrap();
        let t2 = take_pending_in(&pdir, "s2", 2001).unwrap();
        record_link_in(&cdir, &t2, "s3", 2002).unwrap();

        let chain = chain_containing_in(&cdir, "s3").unwrap();
        assert_eq!(chain.goal.as_deref(), Some("新目标"));
        assert_eq!(
            chain.goal_history.len(),
            2,
            "both the set and the change are on record"
        );
        let rev = chain.goal_history.last().unwrap();
        assert_eq!(rev.hop, 2);
        assert_eq!(rev.from.as_deref(), Some("原目标"));
        assert_eq!(rev.reason.as_deref(), Some("老板本回合改了路线"));
    }

    /// A chain nobody stated a stage goal for keeps working exactly as before.
    #[test]
    fn a_chain_with_no_goal_stays_untouched() {
        let (_root, pdir, cdir) = fresh_dirs("goal-absent");
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "note",
            None,
            None,
            None,
            None,
            None,
            None,
            "claude-code",
            1000,
        )
        .unwrap();
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();

        let chain = chain_containing_in(&cdir, "s2").unwrap();
        assert_eq!(chain.goal, None);
        assert!(chain.goal_history.is_empty());
    }

    /// Every hop resolves to the chain's first session, so a task keeps one
    /// agent name across relays.
    #[test]
    fn chain_root_is_the_first_session_for_every_hop() {
        let (_root, pdir, cdir) = fresh_dirs("chain-root");
        for (from, to, t) in [("r1", "r2", 1000u64), ("r2", "r3", 2000)] {
            register_in(
                &pdir,
                &cdir,
                from,
                "/ws",
                None,
                "note",
                None,
                None,
                None,
                None,
                None,
                None,
                "claude-code",
                t,
            )
            .unwrap();
            let taken = take_pending_in(&pdir, from, t + 1).unwrap();
            record_link_in(&cdir, &taken, to, t + 2).unwrap();
        }
        for sid in ["r1", "r2", "r3"] {
            assert_eq!(chain_root_of_in(&cdir, sid).as_deref(), Some("r1"), "hop {sid}");
        }
        assert_eq!(chain_root_of_in(&cdir, "elsewhere"), None);
    }

    #[test]
    fn show_rendering_puts_the_task_profile_under_the_header() {
        use crate::task_profile::{TaskProfile, TaskType};
        let chain = HandoffChain {
            chain_id: "c1".into(),
            workspace_path: "/ws".into(),
            plan_id: None,
            goal: None,
            goal_history: vec![],
            links: vec![HandoffLink {
                from_session_id: "s1".into(),
                to_session_id: "s2".into(),
                note: "n".into(),
                plan_id: None,
                next_task: None,
                handed_at: 1,
            }],
        };
        let set = TaskProfile {
            task_id: "s1".into(),
            task_type: TaskType::Dev,
            goal: Some("合入 main".into()),
            updated: 5,
            ..Default::default()
        };
        let out = render_chain_inner(&chain, None, NoteView::Full, Some(("s1", &set)));
        let line = "任务画像（任务 s1）：类型 dev，任务目标：合入 main";
        assert!(out.contains(line), "{out}");
        assert!(out.find(line) < out.find("第 1 棒"), "profile goes above the hops: {out}");

        let parent = TaskProfile { task_id: "top".into(), ..set.clone() };
        let out = render_chain_inner(&chain, None, NoteView::Full, Some(("s1", &parent)));
        assert!(out.contains("任务画像（本链是子任务，所属任务 top）：类型 dev"), "{out}");

        let unset = TaskProfile { task_id: "s1".into(), ..Default::default() };
        let out = render_chain_inner(&chain, None, NoteView::Full, Some(("s1", &unset)));
        assert!(out.contains("任务画像（任务 s1）：未设置（类型按 general 处理）"), "{out}");

        assert!(!render_chain(&chain, None, NoteView::Full).contains("任务画像"));
    }

    #[test]
    fn render_chain_leads_with_the_stage_goal_and_its_revisions() {
        let chain = HandoffChain {
            chain_id: "c1".into(),
            workspace_path: "/ws".into(),
            plan_id: None,
            goal: Some("新目标".into()),
            goal_history: vec![
                GoalRevision {
                    hop: 1,
                    session_id: "s1".into(),
                    from: None,
                    to: "原目标".into(),
                    reason: None,
                    at: 1,
                },
                GoalRevision {
                    hop: 2,
                    session_id: "s2".into(),
                    from: Some("原目标".into()),
                    to: "新目标".into(),
                    reason: Some("老板改了路线".into()),
                    at: 2,
                },
            ],
            links: vec![HandoffLink {
                from_session_id: "s1".into(),
                to_session_id: "s2".into(),
                note: "n".into(),
                plan_id: None,
                next_task: None,
                handed_at: 1,
            }],
        };
        let out = render_chain(&chain, None, NoteView::Full);
        assert!(out.contains("本阶段目标（交接时写，不是任务的收工判据）：新目标"), "{out}");
        assert!(
            out.contains("改于第 2 棒"),
            "the revision is visible: {out}"
        );
        assert!(out.contains("老板改了路线"), "with its reason: {out}");
        // The initial setting is the goal itself, not a "change" worth a line.
        assert!(!out.contains("改于第 1 棒"), "{out}");
    }

    fn fresh_dirs(tag: &str) -> (PathBuf, PathBuf, PathBuf) {
        let root = std::env::temp_dir().join(format!(
            "fleet-handoff-{}-{}-{}",
            tag,
            std::process::id(),
            now_ms()
        ));
        let pending = root.join("pending");
        let chain = root.join("chain");
        fs::create_dir_all(&pending).unwrap();
        fs::create_dir_all(&chain).unwrap();
        (root, pending, chain)
    }

    fn register_simple(
        pdir: &Path,
        cdir: &Path,
        sid: &str,
        note: &str,
        now: u64,
    ) -> Result<PendingHandoff, String> {
        register_in(
            pdir,
            cdir,
            sid,
            "/ws",
            None,
            note,
            Some("my-plan"),
            Some("P4"),
            None,
            None,
            None,
            None,
            "claude-code",
            now,
        )
    }

    /// Observed 2026-09-14 on the mslug3 chain: hop 72 armed a watch, handed
    /// off to hop 73, and 17 seconds after hop 73 woke and started merging, hop
    /// 72's own watch fired and resurrected it — two hops alive in one
    /// workspace, both holding the same "merge it if green" instruction. The
    /// relay must take the watch with it, and tell the successor it now owns
    /// it so it doesn't arm a duplicate the way hop 73 was told to.
    #[test]
    fn relay_moves_the_predecessors_watch_to_the_successor() {
        let (root, pdir, cdir) = fresh_dirs("watch-carry");
        let wdir = root.join("watches");
        fs::create_dir_all(&wdir).unwrap();
        crate::watch::create_in_for_test(
            &wdir,
            "s1",
            "/ws",
            "! pgrep -f run_gates.sh >/dev/null",
            None,
            Some("套件跑完"),
            "w-carry",
            1000,
        );
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "note",
            None,
            None,
            Some("claude-opus-5"),
            Some("high"),
            None,
            None,
            "claude-code",
            1000,
        )
        .unwrap();

        let seen_prompt = std::cell::RefCell::new(String::new());
        let to = consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            Some(&wdir),
            "s1",
            1001,
            |_src, _w, prompt, _m, _e, _pm, _ep, sid| {
                *seen_prompt.borrow_mut() = prompt.to_string();
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 1,
                    session_id: sid.map(str::to_string),
                })
            },
        )
        .unwrap()
        .unwrap();

        assert!(
            crate::watch::for_session_in(&wdir, "s1").is_empty(),
            "the retired hop keeps no watch — nothing can wake it behind its successor"
        );
        let carried = crate::watch::for_session_in(&wdir, &to);
        assert_eq!(carried.len(), 1, "the wait moved to the successor");
        assert_eq!(carried[0].id, "w-carry");
        assert_eq!(
            carried[0].model.as_deref(),
            Some("claude-opus-5"),
            "it will resume on the successor's model, not a default"
        );
        let prompt = seen_prompt.borrow();
        assert!(
            prompt.contains("w-carry") && prompt.contains("套件跑完"),
            "the successor is told which wait it inherited: {prompt}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn relay_moves_the_predecessors_resource_lease_to_the_successor() {
        use crate::resource_queue::lease;
        let (root, pdir, cdir) = fresh_dirs("lease-carry");
        let state = root.join("resources").join("state.json");
        let spec = lease::LeaseSpec {
            session_id: "s1".into(),
            needs: crate::resource_queue::parse_needs(&["board"]).unwrap(),
            priority: Default::default(),
            after_ms: None,
            note: Some("flash the board".into()),
            workspace: None,
        };
        assert!(lease::take_at(&state, &spec).unwrap().is_held());
        register_in(
            &pdir, &cdir, "s1", "/ws", None, "note", None, None, None, None, None, None,
            "claude-code", 1000,
        )
        .unwrap();
        let seen_prompt = std::cell::RefCell::new(String::new());
        let to = consume_and_spawn_full(
            &pdir,
            &cdir,
            None,
            None,
            Some(&state),
            "s1",
            1001,
            |_src, _w, prompt, _m, _e, _pm, _ep, sid| {
                *seen_prompt.borrow_mut() = prompt.to_string();
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 1,
                    session_id: sid.map(str::to_string),
                })
            },
        )
        .unwrap()
        .unwrap();
        assert!(lease::leases_of_at(&state, "s1").is_empty());
        let moved = lease::leases_of_at(&state, &to);
        assert_eq!(moved.len(), 1, "the lease is the successor's now");
        assert!(moved[0].granted_ms.is_some(), "still held — never released in between");
        let prompt = seen_prompt.borrow();
        assert!(
            prompt.contains(&moved[0].id) && prompt.contains("flash the board"),
            "the successor is told which lease it inherited: {prompt}"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// The far more common relay has no watch at all; the prompt must not grow
    /// a dangling "you inherited these watches" header for an empty list.
    #[test]
    fn relay_without_watches_adds_nothing_to_the_prompt() {
        let (root, pdir, cdir) = fresh_dirs("watch-none");
        let wdir = root.join("watches");
        fs::create_dir_all(&wdir).unwrap();
        register_simple(&pdir, &cdir, "s1", "note", 1000).unwrap();

        let seen_prompt = std::cell::RefCell::new(String::new());
        consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            Some(&wdir),
            "s1",
            1001,
            |_src, _w, prompt, _m, _e, _pm, _ep, sid| {
                *seen_prompt.borrow_mut() = prompt.to_string();
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 1,
                    session_id: sid.map(str::to_string),
                })
            },
        )
        .unwrap();

        assert!(
            !seen_prompt.borrow().contains("watch"),
            "no watch section when nothing was inherited"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Launch flags the injected spawner observed, so a test can assert on what
    /// the successor would actually have been started with.
    #[derive(Default)]
    struct SpawnSpy {
        agent_source: Option<String>,
        model: Option<String>,
        effort: Option<String>,
    }

    /// The relay exists to rescue a session whose context ran out. Dropping the
    /// predecessor's model on the floor silently demotes (or promotes) the
    /// successor to whatever `~/.claude/settings.json` happens to default to —
    /// a fable-5 relay would wake up as opus. The launch flags must follow the
    /// registration.
    #[test]
    fn successor_is_spawned_with_the_predecessors_model_and_effort() {
        let (root, pdir, cdir) = fresh_dirs("inherit");
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "note",
            None,
            None,
            Some("claude-fable-5"),
            Some("high"),
            None,
            None,
            "claude-code",
            1000,
        )
        .unwrap();

        let spy = std::cell::RefCell::new(SpawnSpy::default());
        let to = consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "s1",
            1001,
            |agent_source, _ws, _prompt, model, effort, _perm, entrypoint, _sid| {
                assert_eq!(entrypoint, HANDOFF_ENTRYPOINT);
                let mut s = spy.borrow_mut();
                s.agent_source = Some(agent_source.to_string());
                s.model = model.map(str::to_string);
                s.effort = effort.map(str::to_string);
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 42,
                    session_id: Some("s2".to_string()),
                })
            },
        )
        .unwrap();

        assert_eq!(to.as_deref(), Some("s2"));
        let spy = spy.into_inner();
        assert_eq!(
            spy.model.as_deref(),
            Some("claude-fable-5"),
            "successor must inherit the predecessor's model, not the CLI default"
        );
        assert_eq!(spy.effort.as_deref(), Some("high"));
        assert_eq!(
            spy.agent_source.as_deref(),
            Some("claude-code"),
            "successor must be relayed on the predecessor's agent source"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// A Codex handoff must relay to Codex, not fall back to the Claude spawner.
    /// The predecessor's `agent_source` recorded at registration decides which
    /// tool the successor is launched with.
    #[test]
    fn codex_handoff_relays_on_codex() {
        let (root, pdir, cdir) = fresh_dirs("codex-relay");
        register_in(
            &pdir, &cdir, "t1", "/ws", None, "note", None, None, None, None, None, None, "codex",
            1000,
        )
        .unwrap();

        let spy = std::cell::RefCell::new(SpawnSpy::default());
        consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "t1",
            1001,
            |agent_source, _ws, _prompt, _model, _effort, _perm, _entrypoint, _sid| {
                spy.borrow_mut().agent_source = Some(agent_source.to_string());
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 7,
                    session_id: Some("t2".to_string()),
                })
            },
        )
        .unwrap();

        assert_eq!(spy.into_inner().agent_source.as_deref(), Some("codex"));
        let _ = fs::remove_dir_all(&root);
    }

    /// The successor's very first act is its `SessionStart` hook, and Fleet's
    /// notes-hint hook answers "whose notes may this session read?" by looking
    /// the session up on a chain. If the link is written only *after* the
    /// detached spawn returns, the hook races the link write — it wins on
    /// timing today, but nothing guarantees it. For a Claude successor the id
    /// is ours to assign, so the link must be on disk before the spawn call.
    #[test]
    fn claude_successor_link_is_on_disk_before_spawn() {
        let (root, pdir, cdir) = fresh_dirs("link-first");
        register_simple(&pdir, &cdir, "s1", "note", 1000).unwrap();

        let seen = std::cell::RefCell::new(None::<String>);
        let to = consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "s1",
            1001,
            |_src, _w, _p, _m, _e, _pm, _ep, sid| {
                let sid = sid.expect("a Claude successor gets a pre-assigned id");
                assert!(
                    uuid::Uuid::parse_str(sid).is_ok(),
                    "pre-assigned id is a uuid: {sid}"
                );
                let chain = chain_containing_in(&cdir, "s1")
                    .expect("chain must already exist when the spawner runs");
                assert_eq!(
                    successor_of(&chain, "s1").as_deref(),
                    Some(sid),
                    "link s1 -> successor must be on disk before spawn"
                );
                *seen.borrow_mut() = Some(sid.to_string());
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 1,
                    session_id: Some(sid.to_string()),
                })
            },
        )
        .unwrap();

        assert_eq!(to, seen.into_inner(), "consume returns the pre-assigned id");
        let chain = chain_containing_in(&cdir, "s1").unwrap();
        assert_eq!(
            chain.links.len(),
            1,
            "exactly one link, not a pre-link plus a post-link"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// If the spawn itself fails, the pre-written link must be rolled back —
    /// otherwise the chain claims a successor that never existed, and the
    /// consume-side backstop would refuse to relay s1 ever again.
    #[test]
    fn failed_spawn_rolls_the_pre_written_link_back() {
        let (root, pdir, cdir) = fresh_dirs("link-rollback");
        register_simple(&pdir, &cdir, "s1", "note", 1000).unwrap();

        let err = consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "s1",
            1001,
            |_, _, _, _, _, _, _, _| Err("claude binary missing".to_string()),
        )
        .unwrap_err();
        assert!(err.contains("claude binary missing"));
        assert!(
            chain_containing_in(&cdir, "s1")
                .and_then(|c| successor_of(&c, "s1"))
                .is_none(),
            "no successor link may survive a failed spawn"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// Codex mints its own thread id after launch, so no id can be pre-assigned:
    /// the spawner gets `None` and the link is recorded from the id it returns,
    /// exactly as before.
    #[test]
    fn codex_successor_is_linked_after_spawn_from_the_returned_id() {
        let (root, pdir, cdir) = fresh_dirs("codex-link-after");
        register_in(
            &pdir, &cdir, "t1", "/ws", None, "note", None, None, None, None, None, None, "codex",
            1000,
        )
        .unwrap();
        let to = consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "t1",
            1001,
            |_, _, _, _, _, _, _, sid| {
                assert!(sid.is_none(), "Codex cannot take a pre-assigned id");
                assert!(
                    chain_containing_in(&cdir, "t1").is_none(),
                    "nothing linked before spawn"
                );
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 7,
                    session_id: Some("t2".to_string()),
                })
            },
        )
        .unwrap();
        assert_eq!(to.as_deref(), Some("t2"));
        let chain = chain_containing_in(&cdir, "t1").unwrap();
        assert_eq!(successor_of(&chain, "t1").as_deref(), Some("t2"));
        let _ = fs::remove_dir_all(&root);
    }

    /// A codex successor's first prompt is rendered inside the spawn, before
    /// the thread has an id, from what `CodexSource::spawn` reads off the
    /// launch hint. The spawn must therefore run with the predecessor set as
    /// the continuation — and only for the duration of the spawn.
    #[test]
    fn successor_spawn_runs_with_the_predecessor_as_continuation() {
        let (root, pdir, cdir) = fresh_dirs("codex-continuation");
        register_in(
            &pdir, &cdir, "t1", "/ws", None, "note", None, None, None, None, None, None, "codex",
            1000,
        )
        .unwrap();
        assert_eq!(crate::codex_launch::continuation(), None);
        consume_and_spawn_in(&pdir, &cdir, None, None, "t1", 1001, |_, _, _, _, _, _, _, _| {
            assert_eq!(crate::codex_launch::continuation().as_deref(), Some("t1"));
            Ok(crate::session_launch::SpawnSessionResponse {
                pid: 7,
                session_id: Some("t2".to_string()),
            })
        })
        .unwrap();
        assert_eq!(
            crate::codex_launch::continuation(),
            None,
            "the continuation does not outlive the spawn"
        );
        let _ = fs::remove_dir_all(&root);
    }

    /// `successor_session_of` is what callers outside this module ask before
    /// *resuming* a session — most notably the turn-completion card, whose
    /// reminder used to wake a retired predecessor alongside the successor that
    /// owns the work (observed 2026-09-16: hop 8 resumed 2.5 min after hop 9
    /// spawned, and ran for an hour beside it). It must read the store, not a
    /// caller's snapshot, so it sees a link written after the card was raised.
    #[test]
    fn successor_session_of_reads_the_chain_store() {
        let (root, _pdir, cdir) = fresh_dirs("successor-of");

        // Nothing on disk yet: a session with no chain is not retired.
        assert_eq!(successor_session_of_in(&cdir, "hop8"), None);

        let chain = HandoffChain {
            chain_id: "c1".into(),
            workspace_path: "/ws".into(),
            plan_id: None,
            goal: None,
            goal_history: Vec::new(),
            links: vec![HandoffLink {
                from_session_id: "hop8".into(),
                to_session_id: "hop9".into(),
                note: "n".into(),
                plan_id: None,
                next_task: None,
                handed_at: 1000,
            }],
        };
        fs::write(cdir.join("c1.json"), serde_json::to_string(&chain).unwrap()).unwrap();

        // The predecessor has relayed — retired, must not be resumed.
        assert_eq!(
            successor_session_of_in(&cdir, "hop8").as_deref(),
            Some("hop9")
        );
        // The successor owns the work and has not relayed: still resumable.
        assert_eq!(successor_session_of_in(&cdir, "hop9"), None);

        let _ = fs::remove_dir_all(&root);
    }

    /// A pending record written before the `agent_source` field existed must
    /// deserialize to the Claude default, so old handoffs still relay correctly.
    #[test]
    fn legacy_pending_without_source_defaults_to_claude() {
        let legacy = r#"{
            "fromSessionId": "s1",
            "workspacePath": "/ws",
            "note": "n",
            "chainId": "c1",
            "hop": 1,
            "created": 1
        }"#;
        let rec: PendingHandoff = serde_json::from_str(legacy).unwrap();
        assert_eq!(rec.agent_source, "claude-code");
    }

    /// A relay registered without a model (old pending files, or a session whose
    /// model couldn't be resolved) must not invent one — the CLI default stands.
    #[test]
    fn successor_without_recorded_model_passes_no_override() {
        let (root, pdir, cdir) = fresh_dirs("inherit-none");
        register_simple(&pdir, &cdir, "s1", "note", 1000).unwrap();

        let spy = std::cell::RefCell::new(SpawnSpy::default());
        consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "s1",
            1001,
            |_src, _w, _p, model, effort, _pm, _e, _sid| {
                let mut s = spy.borrow_mut();
                s.model = model.map(str::to_string);
                s.effort = effort.map(str::to_string);
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 1,
                    session_id: Some("s2".to_string()),
                })
            },
        )
        .unwrap();

        let spy = spy.into_inner();
        assert_eq!(spy.model, None);
        assert_eq!(spy.effort, None);
        let _ = fs::remove_dir_all(&root);
    }

    /// Build a `PendingHandoff` whose workspace holds `tasks_md`.
    fn relay_pending(ws: &Path, plan_id: Option<&str>, next: Option<&str>) -> PendingHandoff {
        PendingHandoff {
            from_session_id: "s1".into(),
            workspace_path: ws.to_string_lossy().into_owned(),
            predecessor_cwd: None,
            note: "n".into(),
            plan_id: plan_id.map(str::to_string),
            next_task: next.map(str::to_string),
            model: None,
            effort: None,
            goal: None,
            goal_reason: None,
            chain_id: "c1".into(),
            hop: 1,
            created: 1,
            agent_source: "claude-code".into(),
        }
    }

    /// The successor is spawned by Fleet, so Fleet knows its session id and the
    /// plan being relayed — it must stamp the attribution side-channel itself
    /// rather than trusting the agent to run `fleet plan resume`.
    #[test]
    fn attribute_successor_stamps_the_relayed_plan() {
        let ws = tempfile::tempdir().unwrap();
        let recs = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"relay\" v=\"2\" -->\n\
**Plan:** Relay\n- [x] **P1** — a\n- [ ] **P2** — b\n- [ ] **P3** — c\n\
<!-- fleet:prd:end id=\"relay\" -->\n",
        )
        .unwrap();
        let pending = relay_pending(ws.path(), Some("relay"), Some("P3"));
        attribute_successor_in(recs.path(), &pending, "to-sid");
        let rec = crate::task_progress::read_in(recs.path(), "to-sid")
            .expect("successor must be attributed");
        assert_eq!(rec.plan_id, "relay");
        assert_eq!(rec.workspace_path, pending.workspace_path);
        // next_task "P3" resolves to that item's full text, not the bare token.
        assert_eq!(rec.current_task.as_deref(), Some("**P3** — c"));
    }

    /// A free-form relay carries no plan pointer — there is nothing to attribute,
    /// and the successor's card must stay blank rather than inherit a guess.
    #[test]
    fn attribute_successor_noop_for_free_form_relay() {
        let recs = tempfile::tempdir().unwrap();
        let pending = relay_pending(Path::new("/nonexistent-ws"), None, None);
        attribute_successor_in(recs.path(), &pending, "to-sid");
        assert!(crate::task_progress::read_in(recs.path(), "to-sid").is_none());
    }

    /// Relay says P9 but the plan omits a P9 item: fall back to the bare token
    /// rather than dropping attribution entirely.
    #[test]
    fn attribute_successor_falls_back_to_bare_token() {
        let ws = tempfile::tempdir().unwrap();
        let recs = tempfile::tempdir().unwrap();
        std::fs::write(
            ws.path().join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"relay\" v=\"2\" -->\n\
**Plan:** Relay\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"relay\" -->\n",
        )
        .unwrap();
        let pending = relay_pending(ws.path(), Some("relay"), Some("P9"));
        attribute_successor_in(recs.path(), &pending, "to-sid");
        let rec = crate::task_progress::read_in(recs.path(), "to-sid").expect("attributed");
        assert_eq!(rec.current_task.as_deref(), Some("**P9**"));
    }

    /// `fleet handoff` stores the raw cwd, which is often a worktree. The record
    /// must name the main checkout, because that is what the card's workspace
    /// check compares against — stamping the worktree path would make the
    /// successor's card go blank.
    #[test]
    fn attribute_successor_records_the_main_checkout_not_the_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let recs = tempfile::tempdir().unwrap();
        let main = tmp.path().canonicalize().unwrap();
        let main_gitdir = main.join(".git");
        std::fs::create_dir_all(&main_gitdir).unwrap();
        std::fs::write(
            main.join("TASKS.md"),
            "<!-- fleet:prd:begin id=\"relay\" v=\"2\" -->\n\
**Plan:** Relay\n- [ ] **P1** — a\n<!-- fleet:prd:end id=\"relay\" -->\n",
        )
        .unwrap();
        let wt = main.join(".worktrees").join("feat");
        std::fs::create_dir_all(&wt).unwrap();
        let wt_gitdir = main_gitdir.join("worktrees").join("feat");
        std::fs::create_dir_all(&wt_gitdir).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}", wt_gitdir.display())).unwrap();
        std::fs::write(wt_gitdir.join("commondir"), "../..").unwrap();

        // The relay was registered from inside the worktree.
        let pending = relay_pending(&wt, Some("relay"), None);
        attribute_successor_in(recs.path(), &pending, "to-sid");
        let rec = crate::task_progress::read_in(recs.path(), "to-sid").expect("attributed");
        assert_eq!(
            Path::new(&rec.workspace_path).canonicalize().unwrap(),
            main,
            "record must name the main checkout, not the worktree"
        );
    }

    /// A relay whose plan isn't in the workspace's TASKS.md still attributes the
    /// plan id (the successor may create it), but carries no task text.
    #[test]
    fn attribute_successor_without_resolvable_plan_still_records_id() {
        let ws = tempfile::tempdir().unwrap();
        let recs = tempfile::tempdir().unwrap();
        let pending = relay_pending(ws.path(), Some("ghost"), Some("P2"));
        attribute_successor_in(recs.path(), &pending, "to-sid");
        let rec = crate::task_progress::read_in(recs.path(), "to-sid").expect("attributed");
        assert_eq!(rec.plan_id, "ghost");
        assert_eq!(rec.current_task, None);
    }

    /// Pending files written before `model`/`effort` existed must still load —
    /// an in-flight relay registered by the previous build must not be dropped
    /// on upgrade.
    #[test]
    fn legacy_pending_file_without_model_still_deserializes() {
        let (root, pdir, _cdir) = fresh_dirs("legacy");
        fs::write(
            pdir.join("s1.json"),
            r#"{"fromSessionId":"s1","workspacePath":"/ws","note":"n",
                "chainId":"c1","hop":1,"created":1000}"#,
        )
        .unwrap();
        let rec = read_pending_in(&pdir, "s1").expect("legacy record must load");
        assert_eq!(rec.model, None);
        assert_eq!(rec.effort, None);
        assert_eq!(rec.note, "n");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn register_requires_note() {
        let (root, pdir, cdir) = fresh_dirs("note");
        let err = register_simple(&pdir, &cdir, "s1", "   ", 1).unwrap_err();
        assert!(err.contains("note is required"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn register_take_roundtrip() {
        let (root, pdir, cdir) = fresh_dirs("roundtrip");
        let rec = register_simple(&pdir, &cdir, "s1", "did A, next B", 1000).unwrap();
        assert_eq!(rec.hop, 1);
        assert_eq!(rec.plan_id.as_deref(), Some("my-plan"));

        // camelCase on the wire
        let raw = fs::read_to_string(pdir.join("s1.json")).unwrap();
        assert!(raw.contains("\"fromSessionId\""));
        assert!(raw.contains("\"planId\""));

        let taken = take_pending_in(&pdir, "s1", 2000).unwrap();
        assert_eq!(taken, rec);
        // consumed — gone
        assert!(take_pending_in(&pdir, "s1", 2000).is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn reregister_overwrites() {
        let (root, pdir, cdir) = fresh_dirs("overwrite");
        register_simple(&pdir, &cdir, "s1", "first", 1000).unwrap();
        register_simple(&pdir, &cdir, "s1", "second", 2000).unwrap();
        let taken = take_pending_in(&pdir, "s1", 3000).unwrap();
        assert_eq!(taken.note, "second");
        let _ = fs::remove_dir_all(&root);
    }

    /// A session that already handed its baton over is retired: the successor
    /// owns the work. Late wake-ups happen all the time — a parked decision card
    /// answered hours later, a watch that fires again, the user prompting the
    /// session by hand — and the woken agent's context still ends at "I just
    /// registered a handoff", so it dutifully registers the *same* handoff a
    /// second time. Without this refusal the Stop hook relays it again and the
    /// chain forks into two successors sharing one hop number.
    #[test]
    fn register_refuses_after_the_session_already_handed_off() {
        let (root, pdir, cdir) = fresh_dirs("already-relayed");
        register_simple(&pdir, &cdir, "s1", "first", 1000).unwrap();
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();

        let err = register_simple(&pdir, &cdir, "s1", "same baton again", 2000).unwrap_err();
        assert!(err.contains("already handed off"), "{err}");
        assert!(
            read_pending_in(&pdir, "s1").is_none(),
            "a refused registration must not leave a pending record behind"
        );
        // The successor itself is of course still free to register its own.
        assert!(register_simple(&pdir, &cdir, "s2", "next hop", 2100).is_ok());
        let _ = fs::remove_dir_all(&root);
    }

    /// Consume-side backstop for the same fork: a pending record that predates
    /// the refusal above (older build, or one written between the take and the
    /// link) must be discarded rather than spawning a second successor.
    #[test]
    fn consume_discards_a_pending_record_from_an_already_relayed_session() {
        let (root, pdir, cdir) = fresh_dirs("relayed-consume");
        let rec = register_simple(&pdir, &cdir, "s1", "note", 1000).unwrap();
        // Link recorded while the pending file is still on disk.
        record_link_in(&cdir, &rec, "s2", 1001).unwrap();

        let spawned = std::cell::Cell::new(false);
        let out = consume_and_spawn_in(
            &pdir,
            &cdir,
            None,
            None,
            "s1",
            1002,
            |_, _, _, _, _, _, _, _| {
                spawned.set(true);
                Ok(crate::session_launch::SpawnSessionResponse {
                    pid: 1,
                    session_id: Some("s3".to_string()),
                })
            },
        )
        .unwrap();

        assert!(out.is_none(), "must not spawn a second successor for s1");
        assert!(!spawned.get(), "the spawner must not be called at all");
        assert!(
            read_pending_in(&pdir, "s1").is_none(),
            "the stale record must be consumed, not left to refire"
        );
        let chain = chain_containing_in(&cdir, "s1").unwrap();
        assert_eq!(chain.links.len(), 1, "chain must not gain a duplicate link");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn expired_pending_is_discarded_and_not_refired() {
        let (root, pdir, cdir) = fresh_dirs("expiry");
        register_simple(&pdir, &cdir, "s1", "stale", 1000).unwrap();
        assert!(take_pending_in(&pdir, "s1", 1000 + EXPIRY_MS + 1).is_none());
        // record must be gone, not lingering for a later take
        assert!(read_pending_in(&pdir, "s1").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn chain_continues_across_hops_and_caps_at_max() {
        let (root, pdir, cdir) = fresh_dirs("chain");
        // s1 -> s2
        let p1 = register_simple(&pdir, &cdir, "s1", "hop1", 1000).unwrap();
        assert_eq!(p1.hop, 1);
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();

        // s2 continues the SAME chain at hop 2
        let p2 = register_simple(&pdir, &cdir, "s2", "hop2", 2000).unwrap();
        assert_eq!(p2.chain_id, p1.chain_id);
        assert_eq!(p2.hop, 2);
        let taken = take_pending_in(&pdir, "s2", 2001).unwrap();
        record_link_in(&cdir, &taken, "s3", 2002).unwrap();

        let chain = chain_containing_in(&cdir, "s2").unwrap();
        assert_eq!(chain.session_ids(), vec!["s1", "s2", "s3"]);
        assert_eq!(chain.hop_of("s1"), Some(1));
        assert_eq!(chain.hop_of("s3"), Some(3));

        // an unrelated session starts a NEW chain
        let px = register_simple(&pdir, &cdir, "other", "solo", 3000).unwrap();
        assert_ne!(px.chain_id, p1.chain_id);
        assert_eq!(px.hop, 1);

        // walk s3..s(MAX) — registration at hop MAX_CHAIN_HOPS must refuse
        let mut sid = "s3".to_string();
        for i in 3..MAX_CHAIN_HOPS {
            let p = register_simple(&pdir, &cdir, &sid, "hopN", 10_000 + i as u64).unwrap();
            assert_eq!(p.hop, i);
            let taken = take_pending_in(&pdir, &sid, 10_001 + i as u64).unwrap();
            let next = format!("s{}", i + 1);
            record_link_in(&cdir, &taken, &next, 10_002 + i as u64).unwrap();
            sid = next;
        }
        let err = register_simple(&pdir, &cdir, &sid, "one too many", 99_999).unwrap_err();
        assert!(err.contains("refusing to extend"), "{err}");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn handoff_index_maps_every_session_on_chain() {
        let (root, pdir, cdir) = fresh_dirs("index");
        let p1 = register_simple(&pdir, &cdir, "a", "n", 1000).unwrap();
        let taken = take_pending_in(&pdir, "a", 1001).unwrap();
        record_link_in(&cdir, &taken, "b", 1002).unwrap();

        let idx = session_handoff_index_in(&cdir);
        assert_eq!(idx.len(), 2);
        assert_eq!(idx["a"].hop, 1);
        assert_eq!(idx["b"].hop, 2);
        assert_eq!(idx["b"].chain_len, 2);
        assert_eq!(idx["a"].chain_id, p1.chain_id);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn successor_prompt_carries_note_plan_and_next_task() {
        let p = PendingHandoff {
            from_session_id: "src-sid".into(),
            workspace_path: "/ws".into(),
            predecessor_cwd: None,
            note: "P1-P3 已完成；P4 卡在 X".into(),
            plan_id: Some("auth-refactor".into()),
            next_task: Some("P4".into()),
            model: None,
            effort: None,
            goal: None,
            goal_reason: None,
            chain_id: "c1".into(),
            hop: 2,
            created: 1,
            agent_source: "claude-code".into(),
        };
        let prompt = compose_successor_prompt(&p, None);
        assert!(prompt.contains("第 3 棒"));
        assert!(prompt.contains("src-sid"));
        assert!(prompt.contains("P1-P3 已完成；P4 卡在 X"));
        assert!(prompt.contains("auth-refactor"));
        assert!(prompt.contains("P4"));
        // The note is the chain's living brief: hop 2 wrote version 2, and the
        // successor is told to revise it into version 3 rather than start over.
        assert!(prompt.contains("第 2 版"), "{prompt}");
        assert!(prompt.contains("第 3 版") && prompt.contains("从零写"), "{prompt}");
        // The relay must not trust the predecessor's *claimed* verification: a
        // "tests pass / build green" line in the note could be fabricated (or
        // simply stale after the handoff), and blindly continuing would
        // propagate that unverified claim down the whole chain. The successor
        // is told to re-run before trusting.
        assert!(
            prompt.contains("重跑"),
            "successor prompt must instruct re-running the predecessor's claimed verification:\n{prompt}"
        );
        // `attribute_successor` already stamped the side-channel, so the prompt
        // must NOT ask the agent to declare focus — that ceremony is obsolete.
        assert!(
            !prompt.contains("fleet plan resume") && !prompt.contains("fleet plan start"),
            "successor is attributed by Fleet; prompt must not demand a resume:\n{prompt}"
        );

        // free-form handoff: no plan pointer, still carries the note
        let free = PendingHandoff {
            plan_id: None,
            next_task: None,
            ..p
        };
        let prompt = compose_successor_prompt(&free, None);
        assert!(prompt.contains("按交接信息继续完成这项工作"));
    }

    /// The index must stay an index: notes are what makes a chain dump huge, so
    /// listing must never carry them, and the freshest chain must come first.
    #[test]
    fn chain_list_is_an_index_without_notes_newest_first() {
        let (root, pdir, cdir) = fresh_dirs("list");
        register_simple(&pdir, &cdir, "old1", "秘密便条一", 1000).unwrap();
        let taken = take_pending_in(&pdir, "old1", 1001).unwrap();
        record_link_in(&cdir, &taken, "old2", 1002).unwrap();
        register_simple(&pdir, &cdir, "new1", "秘密便条二", 5000).unwrap();
        let taken = take_pending_in(&pdir, "new1", 5001).unwrap();
        record_link_in(&cdir, &taken, "new2", 5002).unwrap();

        let out = render_chain_list(&list_chain_summaries_in(&cdir));
        assert!(
            !out.contains("秘密便条"),
            "notes must not be listed:\n{out}"
        );
        assert!(out.contains("1. new1") && out.contains("2. new2"), "{out}");
        assert!(out.contains("[2 棒]"), "{out}");
        assert!(
            out.find("new1").unwrap() < out.find("old1").unwrap(),
            "newest chain must sort first:\n{out}"
        );
        assert_eq!(render_chain_list(&[]), "no handoff chains recorded\n");
        let _ = fs::remove_dir_all(&root);
    }

    /// A summary is the chain on disk minus its notes and goal history — the
    /// drift check selects on summaries and must see the same chains, links,
    /// timestamps and goals the full read would give it.
    #[test]
    fn summaries_match_full_chains_without_notes() {
        let (root, pdir, cdir) = fresh_dirs("summary");
        register_simple(&pdir, &cdir, "s1", "long note one", 1000).unwrap();
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();
        register_simple(&pdir, &cdir, "s2", "long note two", 2000).unwrap();
        let taken = take_pending_in(&pdir, "s2", 2001).unwrap();
        record_link_in(&cdir, &taken, "s3", 2002).unwrap();

        let summaries = list_chain_summaries_in(&cdir);
        assert_eq!(summaries.len(), 1);
        let summary = &summaries[0];
        let mut full = read_chain_in(&cdir, &summary.chain_id).expect("full chain");
        assert!(full.links.iter().any(|l| !l.note.is_empty()));
        assert!(summary.links.iter().all(|l| l.note.is_empty()));
        for l in &mut full.links {
            l.note.clear();
        }
        full.goal_history.clear();
        assert_eq!(*summary, full);

        assert!(read_chain_in(&cdir, "../chain").is_none());
        assert!(read_chain_in(&cdir, "").is_none());
        assert!(read_chain_in(&cdir, "no-such-chain").is_none());
        let _ = fs::remove_dir_all(&root);
    }

    /// A late hop must open its turn already knowing where the chain started.
    /// Regression guard for the failure this exists to stop: hop 3 was asked
    /// "back to my original question at the start of the chain" and answered from the plan it was handed
    /// (a mid-chain spinoff), because the opening prompt gave it only its
    /// predecessor's note.
    #[test]
    fn successor_prompt_carries_the_chain_before_it() {
        let (root, pdir, cdir) = fresh_dirs("prompt-chain");
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "老板原话：我要独立的文档库，能搜索，能支持 RAG",
            Some("doc-lib"),
            Some("P1"),
            None,
            None,
            None,
            None,
            "claude-code",
            1000,
        )
        .unwrap();
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        // Hop 1 starts the chain: nothing ran before it, so no roster is added.
        // (Anchor on the roster's own header — the standing prompt text already
        // contains the term "handoff chain" in an unrelated sentence.)
        let first = compose_successor_prompt(&taken, chain_containing_in(&cdir, "s1").as_ref());
        assert!(!first.contains("第 1 棒  "), "{first}");
        // The relay vocabulary and the session id are flagged as internal.
        assert!(first.contains("不说「上一棒」「第 3 棒」，也不报 session id"), "{first}");
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();

        register_simple(&pdir, &cdir, "s2", "维度改 1024", 2000).unwrap();
        let taken = take_pending_in(&pdir, "s2", 2001).unwrap();
        record_link_in(&cdir, &taken, "s3", 2002).unwrap();

        register_simple(&pdir, &cdir, "s3", "收尾合并", 3000).unwrap();
        let taken = take_pending_in(&pdir, "s3", 3001).unwrap();
        let prompt = compose_successor_prompt(&taken, chain_containing_in(&cdir, "s3").as_ref());
        assert!(prompt.contains("你是一次接力开发的第 4 棒"), "{prompt}");
        assert!(prompt.contains("第 1 棒  s1"), "{prompt}");
        assert!(prompt.contains("链的起点"), "{prompt}");
        assert!(prompt.contains("老板原话：我要独立的文档库"), "{prompt}");
        // Versions between the origin and the latest are superseded by the
        // latest (carried in full above) and stay out of the opening prompt.
        assert!(!prompt.contains("维度改 1024"), "{prompt}");
        assert!(prompt.contains("action=\"show\""), "{prompt}");
        assert!(prompt.contains("~/.claude/projects"), "{prompt}");
        // The immediate briefing must still be the note, ahead of the roster.
        assert!(
            prompt.find("收尾合并").unwrap() < prompt.find("第 1 棒  s1").unwrap(),
            "{prompt}"
        );
        // Codex relays get no ~/.claude transcript hint — wrong store for them.
        let codex = PendingHandoff {
            agent_source: "codex".into(),
            ..taken
        };
        let cprompt = compose_successor_prompt(&codex, chain_containing_in(&cdir, "s3").as_ref());
        assert!(cprompt.contains("第 1 棒  s1"), "{cprompt}");
        assert!(!cprompt.contains("~/.claude/projects"), "{cprompt}");
        let _ = fs::remove_dir_all(&root);
    }

    /// The rendered chain must let a late hop find where the work *started* —
    /// hop 1's session id and the note it wrote — because the plan a relayed
    /// session executes is often a mid-chain spinoff, not the original ask.
    #[test]
    fn render_chain_shows_origin_and_attributes_notes_to_the_hop_that_wrote_them() {
        let (root, pdir, cdir) = fresh_dirs("render");
        register_in(
            &pdir,
            &cdir,
            "s1",
            "/ws",
            None,
            "老板原话：我要独立的文档库",
            Some("doc-lib"),
            Some("P1"),
            None,
            None,
            None,
            None,
            "claude-code",
            1000,
        )
        .unwrap();
        let taken = take_pending_in(&pdir, "s1", 1001).unwrap();
        record_link_in(&cdir, &taken, "s2", 1002).unwrap();
        register_simple(&pdir, &cdir, "s2", "接着做 embedding 维度", 2000).unwrap();
        let taken = take_pending_in(&pdir, "s2", 2001).unwrap();
        record_link_in(&cdir, &taken, "s3", 2002).unwrap();

        let chain = chain_containing_in(&cdir, "s3").unwrap();
        let full = render_chain(&chain, Some("s3"), NoteView::Full);
        assert!(full.contains("第 1 棒  s1"), "{full}");
        assert!(full.contains("链的起点"), "{full}");
        assert!(full.contains("你自己"), "{full}");
        assert!(full.contains("老板原话：我要独立的文档库"), "{full}");
        assert!(full.contains("doc-lib"), "{full}");
        // s2's note belongs to hop 2, not hop 1.
        // Anchor on the hop *headers* (line-initial) — "2nd hop" also occurs
        // inside hop 1's "note left for 2nd hop" lead-in.
        let h1 = full.find("\n第 1 棒").unwrap();
        let h2 = full.find("\n第 2 棒").unwrap();
        let origin = full.find("老板原话").unwrap();
        assert!(
            h1 < origin && origin < h2,
            "note attributed to wrong hop:\n{full}"
        );
        // The last hop wrote no note yet — nothing is invented for it.
        assert!(!full.contains("交给第 4 棒"), "{full}");

        // Clipping keeps the lead-in and marks the elision, on a char boundary
        // (the notes are CJK — a byte slice would panic).
        let clipped = render_chain(&chain, Some("s3"), NoteView::Clipped(4));
        assert!(clipped.contains("老板原话…"), "{clipped}");
        assert!(!clipped.contains("独立的文档库"), "{clipped}");
        let _ = fs::remove_dir_all(&root);
    }
}
