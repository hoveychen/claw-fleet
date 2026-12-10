//! Queued follow-up messages for a session that is still mid-turn.
//!
//! Fleet sessions are one-shot headless `claude -p` processes: each user turn is
//! a fresh `claude --resume <id> -p "<text>"` that runs to completion and exits
//! (see [`crate::session_launch`]). While that process is alive there is no live
//! stdin to type into, and firing a *second* `claude --resume` on the same
//! transcript is how you corrupt a session (see [`crate::parked::answer_with`]).
//!
//! That is no longer the end of the story: the running process listens on a unix
//! socket that accepts a message mid-turn, so [`enqueue`] tries
//! [`crate::live_inject`] first and only falls back to this queue when the fast
//! path is unavailable — a Codex session (no such socket), a turn that ended
//! between the lookup and the write, or a platform the injector does not speak.
//!
//! This module is the "queue it, deliver it when the turn ends" layer. A message
//! enqueued for a running session is written to
//! `~/.fleet/pending-messages/<session_id>.json`; the desktop's session-refresh
//! tick calls [`drain_if_idle`] for every session, and the moment a session's
//! turn is over (`proc_alive == false`, no live `claude` on the transcript, not
//! rate-limited) the whole queue is combined into a single resume prompt and
//! fired via `claude --resume`. The mechanism is deliberately the same shape as
//! [`crate::parked`], which already resumes a Fleet-owned session when a parked
//! decision card is answered — the only difference is the trigger ("process went
//! idle" instead of "user answered a card").
//!
//! **Combine, don't queue N turns** (user decision 2026-07-14): several messages
//! typed while the turn runs are joined into one resume prompt, so a burst of
//! quick follow-ups becomes one coherent turn rather than N sequential
//! `claude --resume` spawns.

use std::fs;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Request body for the `/enqueue_message` endpoint and the relay
/// `enqueue_message` method. Crosses the HTTP/relay boundary, so it needs both
/// `Serialize` and `Deserialize`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EnqueueMessageRequest {
    pub session_id: String,
    pub workspace_path: String,
    pub text: String,
}

/// Request body for the `/cancel_pending_message` endpoint and the relay
/// `cancel_pending_message` method: drop the queued follow-up at `index`
/// (0-based, matching the order the UI renders the chips). Crosses the
/// HTTP/relay boundary, so it needs both `Serialize` and `Deserialize`.
#[derive(Serialize, Deserialize, Clone, Debug)]
#[serde(rename_all = "camelCase")]
pub struct CancelMessageRequest {
    pub session_id: String,
    pub index: usize,
}

/// The queued follow-ups for one session, oldest first.
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(rename_all = "camelCase")]
pub struct PendingQueue {
    pub session_id: String,
    /// Where the session was launched — needed to `claude --resume` in the right
    /// cwd. Kept as the most recent value seen at enqueue time.
    pub workspace_path: String,
    pub messages: Vec<String>,
}

fn pending_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("pending-messages"))
}

/// Path of a session's queue file, or `None` for an id that could escape the
/// store directory. Mirrors `launch_spec::spec_path`'s sanitisation.
fn queue_path(session_id: &str) -> Option<PathBuf> {
    if session_id.is_empty()
        || session_id.contains('/')
        || session_id.contains('\\')
        || session_id.contains("..")
    {
        return None;
    }
    pending_dir().map(|d| d.join(format!("{session_id}.json")))
}

fn write_queue(path: &PathBuf, q: &PendingQueue) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("create pending dir: {e}"))?;
    }
    let json = serde_json::to_string_pretty(q).map_err(|e| format!("serialize queue: {e}"))?;
    fs::write(path, json).map_err(|e| format!("write pending queue: {e}"))
}

/// Path of the "this queue is being drained right now" claim file. Deliberately
/// a different extension from `.json` so [`all_pending`] never surfaces a queue
/// that has already been handed to a spawn.
fn claim_path(session_id: &str) -> Option<PathBuf> {
    queue_path(session_id).map(|p| p.with_extension("draining"))
}

/// Atomically take ownership of a session's queue, returning it only to the
/// caller that won.
///
/// `rename` is the whole point: it either moves the queue file or fails because
/// somebody else already moved it, in one syscall. A read-check-then-delete
/// sequence is *not* enough — the desktop calls the drain from three independent
/// threads (`local_backend.rs`: the fs-watch rescan flush, the polling fallback
/// and the 30s auto-resume ticker), and on 2026-09-08 two of them read the same
/// queue in the same second and each spawned a `claude --resume` on session
/// 471f07db (pids 5703/5704, then 6548/6549 for the next message) — two
/// processes on one transcript, the exact corruption this module exists to
/// prevent, and the user's turn ran twice. Because the guard is a filesystem
/// rename rather than an in-process lock, it holds across processes too (desktop
/// app + a hand-started `fleet serve`).
fn claim_queue(session_id: &str) -> Option<PendingQueue> {
    let src = queue_path(session_id)?;
    let dst = claim_path(session_id)?;
    fs::rename(&src, &dst).ok()?;
    serde_json::from_str(&fs::read_to_string(&dst).ok()?).ok()
}

/// Drop a claim file once its spawn has been fired (or has failed). Idempotent.
fn release_claim(session_id: &str) {
    if let Some(p) = claim_path(session_id) {
        let _ = fs::remove_file(p);
    }
}

/// The queue for `session_id`, or `None` when nothing is queued.
pub fn get(session_id: &str) -> Option<PendingQueue> {
    let path = queue_path(session_id)?;
    serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()
}

/// Drop a session's queue file. Idempotent — a missing file is success.
pub fn clear(session_id: &str) -> Result<(), String> {
    let Some(path) = queue_path(session_id) else {
        return Err("bad session id".into());
    };
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove pending queue: {e}")),
    }
}

/// Cancel a single queued follow-up by position, `index` 0-based in the same
/// order the UI renders the chips. Out-of-range is a no-op success (the queue
/// may have shrunk between the user seeing the chip and the click arriving —
/// e.g. a concurrent drain — so a stale index must not error). Removing the
/// last message deletes the queue file, keeping [`has_pending`] honest.
pub fn remove_at(session_id: &str, index: usize) -> Result<(), String> {
    let session_id = session_id.trim();
    let path = queue_path(session_id).ok_or("bad session id")?;
    let Some(mut q) = get(session_id) else {
        return Ok(()); // nothing queued — already "cancelled"
    };
    if index >= q.messages.len() {
        return Ok(()); // stale index (queue shrank) — no-op
    }
    q.messages.remove(index);
    if q.messages.is_empty() {
        return clear(session_id);
    }
    write_queue(&path, &q)
}

/// Append a follow-up message to a session's queue.
///
/// Only Fleet-owned sessions can be resumed headlessly, so this rejects sessions
/// Fleet didn't launch — the same gate [`crate::parked::parkable_workspace`]
/// uses, so a message never gets queued for a session that can never drain it.
/// Follow the succession from `session_id` — handoff links and plan-revive
/// takeovers alike ([`crate::session_driver::live_end`]) — to the session that
/// still owns the work, or `None` when this session was never replaced.
///
/// A retired hop must never be resumed: its successor is already running the
/// plan, and waking the predecessor puts a second agent on the same work with a
/// context that ends at "I just registered a handoff" (see
/// [`crate::handoff::successor_session_of`]). For a queued follow-up the right
/// answer is not to drop it but to re-address it — the message was meant for
/// whoever is doing the work, and that is the live baton.
fn live_baton_of(session_id: &str) -> Option<String> {
    crate::session_driver::live_end(session_id)
}

/// The session a follow-up addressed to `session_id` will actually land on —
/// itself, or the live end of its handoff chain. Front ends call this to report
/// the redirect rather than silently queueing somewhere else.
pub fn live_target(session_id: &str) -> String {
    live_baton_of(session_id).unwrap_or_else(|| session_id.to_string())
}

/// How a follow-up actually reached its session.
///
/// Crosses the HTTP/relay boundary (front ends render a different composer
/// state for each), so it needs both `Serialize` and `Deserialize`.
#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub enum Delivery {
    /// Written straight into the running turn over the session's unix socket;
    /// the agent absorbs it at its next tool round. Nothing was queued.
    Injected,
    /// Parked in `~/.fleet/pending-messages/` to be delivered by a
    /// `claude --resume` once the turn ends.
    Queued,
}

/// Who typed the follow-up.
///
/// It decides nothing about delivery and everything about how the receiver is
/// told to read the message. The socket stamps *every* injected message as a
/// peer — that is hardcoded in the CLI and cannot be overridden (see
/// `live_inject`'s module docs) — so a message the user typed in a Fleet
/// surface arrives framed as "another Claude session sent this, not your
/// user". Measured on 2026-09-20: a session took a question its user typed in
/// the desktop composer, reasoned about "the peer's question", and answered it
/// by guessing a recipient and `SendMessage`-ing the answer to an unrelated
/// session. The user never saw a reply.
///
/// Fleet cannot change the framing, but it writes the body, so a `User`
/// message carries a line saying who it is really from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Sender {
    /// A person typing in a Fleet surface — desktop composer, browser, phone.
    User,
    /// Another agent steering this session (`fleet send`, `fleet__control`).
    /// The peer framing the CLI applies is already correct; say nothing. A
    /// message that has to wait in the queue is stored in Fleet's own agent
    /// frame instead, since the resume prompt it becomes carries no framing.
    Agent,
}

pub fn enqueue(
    session_id: &str,
    workspace_path: &str,
    text: &str,
    sender: Sender,
) -> Result<Delivery, String> {
    // Re-address ahead of every other check: a retired hop is not a valid
    // destination, and the Fleet-owned gate below has to run against the hop
    // that will actually be resumed.
    let redirected = live_baton_of(session_id.trim());
    let session_id = redirected.as_deref().unwrap_or(session_id);
    let session_id = session_id.trim();
    let text = text.trim();
    if text.is_empty() {
        return Err("empty message".into());
    }
    // dsh keeps its own inbox and takes a prompt mid-turn, so there is nothing
    // to park here — and its sessions have no claude transcript or codex
    // rollout, so the Fleet-owned gate below would refuse every one of them.
    // The launch note's `source` is what identifies them: dsh has no other
    // Fleet-readable ownership record.
    if is_dsh_session(session_id) {
        let framed;
        let body = match sender {
            Sender::User => text,
            Sender::Agent => {
                framed = crate::live_inject::frame_as_agent(text);
                framed.as_str()
            }
        };
        crate::dsh_source::DshSource::new().send_follow_up(session_id, body)?;
        crate::ask_preempt::touch_inbox(session_id, sender);
        return Ok(Delivery::Injected);
    }
    if crate::parked::parkable_workspace(session_id).is_none() {
        return Err("session is not Fleet-owned; cannot queue a follow-up".into());
    }
    // Fast path: hand it to the live turn instead of making the user wait for it
    // to end. Only ever an optimisation — the target can exit between the lookup
    // and the write, and a Codex session has no such socket at all, so every
    // failure falls through to the queue below rather than surfacing an error.
    //
    // Ordering note: nothing is queued when this succeeds, so a burst of
    // messages arrives as N separate prompts in the receiver's queue rather than
    // the combined single turn the queue path produces. That is the point —
    // combining only ever existed because the messages could not be delivered.
    //
    // Only the injected copy is signed. The queue path is drained through
    // `claude --resume`, where the text *is* the user's prompt and no framing
    // has to be undone.
    // Best path for the user's own words: the turn's stdin holder writes them to
    // the CLI as a real user message (no peer framing, no signature needed) and
    // backgrounds whatever foreground task is blocking the tool boundary, so the
    // message is read within seconds instead of when that task ends.
    if sender == Sender::User && crate::claude_host::send_user_message(session_id, text).is_ok() {
        crate::ask_preempt::touch_inbox(session_id, sender);
        return Ok(Delivery::Injected);
    }
    // Another agent's message (a subtask's report, a watch firing, a card
    // answered) goes the same way, in Fleet's peer frame: through the socket it
    // would sit behind a foreground command until that command ends. The
    // socket below stays the fallback — it still reaches a turn after its first
    // `result` has closed the host's stdin.
    if sender == Sender::Agent && crate::claude_host::send_agent_message(session_id, text).is_ok() {
        crate::ask_preempt::touch_inbox(session_id, sender);
        return Ok(Delivery::Injected);
    }
    let signed;
    let injected_text = match sender {
        Sender::User => {
            signed = crate::live_inject::sign_as_user(text);
            signed.as_str()
        }
        Sender::Agent => text,
    };
    if crate::live_inject::inject(session_id, injected_text).is_ok() {
        // A turn blocked on a decision card polls this to step aside.
        crate::ask_preempt::touch_inbox(session_id, sender);
        return Ok(Delivery::Injected);
    }
    // The queue is drained as a plain resume prompt, which would hand an agent's
    // words to the receiver — and to every transcript view — as the user's own.
    // Store it in Fleet's agent frame, as the stdin path delivers it: the agent
    // is told who is speaking, and `fleet_event::unframe_agent_row` turns the
    // row into an event instead of a user bubble.
    let framed;
    let queued_text = match sender {
        Sender::User => text,
        Sender::Agent => {
            framed = crate::live_inject::frame_as_agent(text);
            framed.as_str()
        }
    };
    append_to_queue(session_id, workspace_path, queued_text).map(|()| Delivery::Queued)
}

fn is_dsh_session(session_id: &str) -> bool {
    crate::launch_spec::get(session_id).and_then(|s| s.source).as_deref() == Some("dsh")
}

/// [`enqueue`] without the Fleet-owned gate, for text that has already passed
/// it once and is only being re-addressed (the retired-hop move in
/// [`drain_if_idle`]). A successor is Fleet-spawned by construction, but its
/// transcript may not be on disk yet the moment the predecessor's queue is
/// moved — failing the gate there would drop the message rather than delay it.
fn append_to_queue(session_id: &str, workspace_path: &str, text: &str) -> Result<(), String> {
    let path = queue_path(session_id).ok_or("bad session id")?;
    let mut q = get(session_id).unwrap_or_else(|| PendingQueue {
        session_id: session_id.to_string(),
        workspace_path: workspace_path.to_string(),
        messages: Vec::new(),
    });
    // Keep the freshest workspace in case the session moved (rare, but cheap).
    if !workspace_path.trim().is_empty() {
        q.workspace_path = workspace_path.to_string();
    }
    q.messages.push(text.to_string());
    write_queue(&path, &q)
}

/// True when `session_id` has at least one queued follow-up. Cheap re-entry
/// guard for the UI ("show the pending chips").
pub fn has_pending(session_id: &str) -> bool {
    get(session_id)
        .map(|q| !q.messages.is_empty())
        .unwrap_or(false)
}

/// Every session's queued follow-ups, `session_id → messages`. One directory
/// read; the store is normally empty, so this is cheap on the scan path.
/// The ids that have a queue file, from the directory listing alone — no file
/// is opened. Lets a sweep skip the sessions with nothing queued, which is
/// nearly all of them, without a failed `open` per session.
pub fn queued_session_ids() -> std::collections::HashSet<String> {
    let Some(dir) = pending_dir() else {
        return Default::default();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Default::default();
    };
    entries
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            name.strip_suffix(".json").map(str::to_string)
        })
        .collect()
}

pub fn all_pending() -> std::collections::HashMap<String, Vec<String>> {
    let mut map = std::collections::HashMap::new();
    let Some(dir) = pending_dir() else {
        return map;
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return map;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        if let Some(q) = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| serde_json::from_str::<PendingQueue>(&raw).ok())
        {
            if !q.messages.is_empty() {
                map.insert(q.session_id, q.messages);
            }
        }
    }
    map
}

/// Attach each session's queued follow-ups to its [`SessionInfo`], so the
/// desktop/mobile UIs can render "queued" chips without a separate fetch. Rides
/// the existing sessions snapshot, so it works over both the local and remote
/// backends.
///
/// The store is the whole truth: a session missing from it has *no* queue, so
/// its `pending_messages` is cleared rather than left alone, and an empty store
/// clears every session rather than being a no-op — same reasoning as
/// [`crate::session_mark::enrich_sessions_in`]. That is what makes the "×" on a
/// chip feel instant: the desktop's `restamp_marks_and_emit` re-enriches the
/// *cached* list in place, so a write-on-hit-only enricher would leave the last
/// cancelled chip on screen until the next full rescan.
pub fn enrich_sessions(sessions: &mut [crate::session::SessionInfo]) {
    let map = all_pending();
    for s in sessions.iter_mut() {
        match map.get(&s.id) {
            // A chip shows the message, not the frame an agent's one is kept in.
            Some(msgs) => {
                s.pending_messages = msgs
                    .iter()
                    .map(|m| crate::live_inject::strip_agent_frame(m).unwrap_or(m).to_string())
                    .collect()
            }
            None if !s.pending_messages.is_empty() => s.pending_messages.clear(),
            None => {}
        }
    }
}

/// Whether a session's turn is over and its queue is safe to fire.
///
/// The definitive signal is `proc_alive`: for a Fleet-spawned session it is true
/// exactly while a `claude` process carries this session id in its argv (see
/// [`crate::session::SessionInfo::proc_alive`]). `false` means "turn ended,
/// process gone" — resumable. A rate-limited or server-errored session is
/// skipped while its limit window is open or a retry has claimed it. A parked
/// decision card is handled by the caller, [`drain_if_idle`].
fn is_drainable(session: &crate::session::SessionInfo) -> bool {
    if session.proc_alive {
        return false;
    }
    use crate::session::SessionStatus;
    if !matches!(session.status, SessionStatus::RateLimited | SessionStatus::ServerErrored) {
        return true;
    }
    // A resume while the rate-limit window is still open would only bounce off
    // the limit again.
    if session.status == SessionStatus::RateLimited
        && session
            .rate_limit
            .as_ref()
            .is_some_and(|rl| chrono::Utc::now() < rl.resets_at)
    {
        return false;
    }
    // Stand aside only while something has actually claimed the session — the
    // auto-resume / server-error retry registers a drive intent while it means
    // to act, and folds the queue into its resume when it does. Once it will
    // not (switched off, backed off after repeated failures, retry budget
    // spent), nothing else ever moves the session out of this status, so
    // waiting for it meant the queue was never delivered.
    crate::session_driver::reservation(&session.id).is_none()
}

/// If `session` has queued follow-ups and its turn is over, combine them into one
/// resume prompt and hand it to `spawn`. No-op otherwise.
///
/// `spawn` matches [`crate::auto_resume::spawn_resume_prompt`]'s signature
/// `(session_id, workspace, prompt, model, effort, permission_mode)`; injected so
/// the drain gate is unit-testable without spawning a real `claude`.
///
/// The queue is claimed (atomically renamed away — see [`claim_queue`]) **before**
/// `spawn` runs, not after: the desktop tick can fire again within a second,
/// before the freshly-spawned `claude` shows up as `proc_alive`, so a
/// clear-after would risk a *second* resume on the same transcript — the one
/// corruption this whole module exists to avoid.
///
/// A resume the drive lease (or the retired-session gate) turns away started
/// nothing, so its messages go back to the head of the queue and the next tick
/// tries again — that refusal is exactly "someone else is driving, wait your
/// turn". Any other `spawn` failure still loses the queued text (logged):
/// retrying a spawn that cannot start would loop forever, and a message the
/// user can retype is the cheaper loss.
pub fn drain_if_idle<S>(session: &crate::session::SessionInfo, spawn: S)
where
    S: FnOnce(&str, &str, &str, Option<&str>, Option<&str>, Option<&str>) -> Result<(), String>,
{
    let Some(q) = get(&session.id) else {
        return;
    };
    if q.messages.is_empty() {
        let _ = clear(&session.id);
        return;
    }
    // A session can retire *after* its queue was written — that is the whole
    // window this covers: `enqueue` redirects at write time, so anything still
    // sitting on a retired hop got there before the handoff registered. Resuming
    // it would run the predecessor alongside the successor that owns the work,
    // so hand the messages to the live baton instead of firing or dropping them.
    if let Some(live) = live_baton_of(&session.id) {
        let Some(q) = claim_queue(&session.id) else {
            return;
        };
        for m in &q.messages {
            if let Err(e) = append_to_queue(&live, &q.workspace_path, m) {
                crate::log_debug(&format!(
                    "pending_message: could not move a queued msg from retired {} to {live}: {e}",
                    session.id
                ));
            }
        }
        crate::log_debug(&format!(
            "pending_message: moved {} queued msg(s) from retired {} to its live baton {live}",
            q.messages.len(),
            session.id
        ));
        release_claim(&session.id);
        return;
    }
    if !is_drainable(session) {
        return;
    }
    // Belt-and-braces against the proc_alive scan lagging a still-live turn:
    // never put a second process on the transcript. Re-check liveness against the
    // *current* process table by source — a Codex session's identity is a live
    // `codex` process, not a `claude` one, so the Claude-only `session_pid` check
    // would miss a still-running Codex turn and fire a corrupting second resume.
    let still_live = if session.agent_source == crate::codex_launch::FLEET_AGENT_SOURCE_CODEX {
        crate::codex_source::codex_session_alive(&session.id)
    } else {
        crate::parked::session_pid(&session.id).is_some()
    };
    if still_live {
        return;
    }
    // A parked card would otherwise hold the queue until the boss answers it —
    // hours, for a card that timed out unattended (kaiju-bay d688686b,
    // 2026-11-02: four messages sat behind one). A `fleet__ask` or
    // `fleet__render_a2ui` card steps aside instead, as it does for a message
    // injected into a live wait; any other parked kind still blocks, since
    // resuming would race its answer.
    if crate::parked::has_parked_for_session(&session.id)
        && crate::ask_preempt::unpark_for_messages(&session.id).is_none()
    {
        return;
    }

    // Claim first (see doc): the rename is the double-fire guard, and only the
    // thread/process that wins it may spawn. Everyone else finds no queue file
    // and returns — the queue read above was just a cheap pre-filter.
    let Some(q) = claim_queue(&session.id) else {
        return;
    };
    if q.messages.is_empty() {
        release_claim(&session.id);
        return;
    }

    let mut prompt = q.messages.join("\n\n");
    // The woken turn has to know its card is still open, or it would never
    // `wait` on it and could not raise another.
    if let Some(open) = crate::ask_preempt::detached_for_session(&session.id) {
        prompt.insert_str(
            0,
            &crate::ask_preempt::woken_with_open_card_notice(open.kind, &open.request_id),
        );
    }
    let workspace = if q.workspace_path.trim().is_empty() {
        session.workspace_path.clone()
    } else {
        q.workspace_path.clone()
    };
    // Same model/effort the session was launched with, so a follow-up never
    // silently downgrades an `opus[1m]` turn to plain `opus` (parked's lesson).
    // `permission_mode` is deliberately not carried — a follow-up must not
    // re-grant an elevated mode.
    let model = crate::session::resolve_session_model_spec(&session.id)
        .or_else(|| crate::launch_spec::model_of(&session.id));
    let effort = crate::launch_spec::effort_of(&session.id);

    crate::log_debug(&format!(
        "pending_message: draining {} queued msg(s) for {} ({} chars)",
        q.messages.len(),
        session.id,
        prompt.len()
    ));
    if let Err(e) = spawn(
        &session.id,
        &workspace,
        &prompt,
        model.as_deref(),
        effort.as_deref(),
        None,
    ) {
        if is_refusal(&e) {
            match requeue_at_head(&session.id, &q) {
                Ok(()) => crate::log_debug(&format!(
                    "pending_message: resume {} refused ({e}); {} msg(s) back in the queue",
                    session.id,
                    q.messages.len()
                )),
                Err(w) => crate::log_debug(&format!(
                    "pending_message: resume {} refused ({e}) and requeue failed: {w} (queued text lost)",
                    session.id
                )),
            }
        } else {
            crate::log_debug(&format!(
                "pending_message: resume {} failed: {e} (queued text lost)",
                session.id
            ));
        }
    }
    // The claim has done its job either way — a successful spawn owns the turn
    // now, a refused one is back in the queue file, and a failed one already
    // lost the text (see doc). Leaving the file behind would only be dead
    // weight the next enqueue has to step around.
    release_claim(&session.id);
}

/// Queued follow-ups taken by a resume that is about to start for some other
/// reason — the boss's own "continue", a rate-limit auto-resume, a server-error
/// retry, a watch firing, a card answer. See [`fold_into_resume`].
pub struct Folded {
    session_id: String,
    claimed: PendingQueue,
}

impl Folded {
    /// The spawn started: the messages are part of its prompt now.
    pub fn commit(self) {
        crate::log_debug(&format!(
            "pending_message: folded {} queued msg(s) into a resume of {}",
            self.claimed.messages.len(),
            self.session_id
        ));
        release_claim(&self.session_id);
    }

    /// The spawn never started: put the messages back at the head of the queue
    /// so the next resume (or the idle drain) carries them.
    pub fn restore(self) {
        if let Err(e) = requeue_at_head(&self.session_id, &self.claimed) {
            crate::log_debug(&format!(
                "pending_message: could not restore {} folded msg(s) for {}: {e} (queued text lost)",
                self.claimed.messages.len(),
                self.session_id
            ));
        }
        release_claim(&self.session_id);
    }
}

/// Take `session_id`'s queued follow-ups into a resume that is about to start,
/// returning the combined prompt and the claim to settle once the spawn result
/// is known.
///
/// Without this, every resume other than the idle drain left the queue behind:
/// the drain stands aside while a session is rate-limited or server-errored, the
/// auto-resume that owns that state sends a bare `continue`, and a boss typing
/// "继续" on the rate-limit card sent just that word — so a message another
/// session had sent sat queued until some later turn happened to end idle, and
/// forever when none did (ink-wuxia-demo 31250059, 2026-12-10).
///
/// The caller's own prompt comes first (it is what the resume is for); the
/// queued messages follow in the order they were sent. An empty base prompt —
/// "source default", i.e. `continue` — is replaced by the messages outright.
pub fn fold_into_resume(session_id: &str, base_prompt: &str) -> Option<(String, Folded)> {
    let q = claim_queue(session_id)?;
    if q.messages.is_empty() {
        release_claim(session_id);
        return None;
    }
    let queued = q.messages.join("\n\n");
    let prompt = if base_prompt.trim().is_empty() {
        queued
    } else {
        format!("{base_prompt}\n\n{queued}")
    };
    Some((
        prompt,
        Folded {
            session_id: session_id.to_string(),
            claimed: q,
        },
    ))
}

/// Whether a resume error means "not now" rather than "cannot": the drive lease
/// or the retired gate refused before any process was started.
fn is_refusal(err: &str) -> bool {
    err.starts_with("drive lease:") || err.starts_with(crate::agent_source::RETIRED_ERR_PREFIX)
}

/// Put a claimed queue back, ahead of anything enqueued while it was claimed,
/// so delivery order stays the order the messages were sent in.
fn requeue_at_head(session_id: &str, claimed: &PendingQueue) -> Result<(), String> {
    let path = queue_path(session_id).ok_or("bad session id")?;
    let mut q = claimed.clone();
    if let Some(newer) = get(session_id) {
        if !newer.workspace_path.trim().is_empty() {
            q.workspace_path = newer.workspace_path;
        }
        q.messages.extend(newer.messages);
    }
    write_queue(&path, &q)
}

/// [`drain_if_idle`] with the real resume spawn wired in. This is what the
/// desktop session-refresh tick calls per session.
pub fn maybe_drain(session: &crate::session::SessionInfo) {
    // Dispatch the drain resume by the session's source, so a queued follow-up
    // on a Codex session is delivered via `codex exec resume`, not
    // `claude --resume`. Untracked → no-op on_exit box.
    let source = session.agent_source.clone();
    drain_if_idle(session, |sid, ws, prompt, model, effort, perm| {
        crate::agent_source::resume_session(
            &source,
            &crate::agent_source::ResumeSpec {
                session_id: sid.to_string(),
                workspace_path: ws.to_string(),
                prompt: prompt.to_string(),
                model: model.map(str::to_string),
                effort: effort.map(str::to_string),
                permission_mode: perm.map(str::to_string),
                images: Vec::new(),
                rewind_from_refusal: None,
            },
            crate::session_driver::Driver::answer("pending_message"),
            Box::new(|_| {}),
        )
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{fleet_home_lock, SessionInfo, SessionStatus};

    fn base_session(id: &str, status: SessionStatus, proc_alive: bool) -> SessionInfo {
        let mut s = SessionInfo::default();
        s.id = id.to_string();
        s.workspace_path = "/ws".to_string();
        s.status = status;
        s.proc_alive = proc_alive;
        s
    }

    /// Run `f` against a private `~/.fleet`.
    ///
    /// **`FLEET_HOME`, not `HOME`.** `pending_dir` resolves through
    /// [`crate::session::real_home_dir`], which on macOS falls through to
    /// `getpwuid` and ignores `$HOME` outright — so setting `HOME` isolated
    /// nothing here. Every test in this module was reading and writing the
    /// developer's real `~/.fleet/pending-messages` (confirmed 2026-09-17: a
    /// suite run left `sess-live.json`, `sess-rl.json`, `sess-rm.json` and
    /// `sess-rm2.json` sitting in it). That is both litter and a race: a Fleet
    /// desktop running on the same machine drains that directory on every tick,
    /// and a drain that claimed the queue between this test's `write_queue` and
    /// its `drain_if_idle` is what made `combines_messages_and_clears_when_idle`
    /// fail once in a full-suite run and never in isolation.
    ///
    /// The directory name carries a per-call counter as well as the pid: two
    /// `SystemTime::now()` stamps taken inside one microsecond are equal on
    /// macOS, so a timestamp alone is not a unique name.
    fn with_temp_home<F: FnOnce()>(f: F) {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);

        let _guard = fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!(
            "fleet-pending-test-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::SeqCst)
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by fleet_home_lock.
        std::env::set_var("FLEET_HOME", &tmp);
        f();
        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
        let _ = fs::remove_dir_all(&tmp);
    }

    /// Records every spawn the drain fired, so the gate can be asserted without a
    /// real `claude`.
    fn recording_spawn(
        log: &std::cell::RefCell<Vec<(String, String)>>,
    ) -> impl FnOnce(&str, &str, &str, Option<&str>, Option<&str>, Option<&str>) -> Result<(), String> + '_
    {
        move |sid, _ws, prompt, _m, _e, _p| {
            log.borrow_mut().push((sid.to_string(), prompt.to_string()));
            Ok(())
        }
    }

    /// The isolation itself, asserted — because when it broke, nothing failed:
    /// the tests kept passing against the developer's real `~/.fleet` and only
    /// showed up as litter in it and as an occasional race with a live desktop.
    #[test]
    fn temp_home_actually_redirects_the_queue_directory() {
        with_temp_home(|| {
            let dir = pending_dir().expect("pending dir resolves");
            assert!(
                dir.starts_with(std::env::temp_dir()),
                "the queue directory must live under the temp home, got {dir:?} — \
                 setting HOME alone does not isolate this (macOS resolves the real \
                 home via getpwuid), it has to be FLEET_HOME"
            );
        });
    }

    #[test]
    fn queue_path_rejects_traversal() {
        assert!(queue_path("../etc/passwd").is_none());
        assert!(queue_path("a/b").is_none());
        assert!(queue_path("").is_none());
        assert!(queue_path("normal-id").is_some());
    }

    #[test]
    fn empty_queue_never_fires() {
        with_temp_home(|| {
            let log = std::cell::RefCell::new(Vec::new());
            let s = base_session("sess-empty", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, recording_spawn(&log));
            assert!(log.borrow().is_empty(), "no queue file => no spawn");
        });
    }

    #[test]
    fn does_not_fire_while_process_alive() {
        with_temp_home(|| {
            // Enqueue by writing the file directly (enqueue() gates on Fleet
            // ownership, which needs a real transcript; the drain gate is what
            // this test isolates).
            let path = queue_path("sess-live").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-live".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["hi".into()],
                },
            )
            .unwrap();
            let log = std::cell::RefCell::new(Vec::new());
            // proc_alive = true => turn still running => must not resume.
            let s = base_session("sess-live", SessionStatus::Processing, true);
            drain_if_idle(&s, recording_spawn(&log));
            assert!(log.borrow().is_empty(), "must not resume a live turn");
            assert!(get("sess-live").is_some(), "queue must survive for later");
        });
    }

    #[test]
    fn does_not_fire_when_rate_limited() {
        with_temp_home(|| {
            let path = queue_path("sess-rl").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-rl".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["hi".into()],
                },
            )
            .unwrap();
            let log = std::cell::RefCell::new(Vec::new());
            let mut s = base_session("sess-rl", SessionStatus::RateLimited, false);
            s.rate_limit = Some(rate_limit_resetting_in(chrono::Duration::hours(3)));
            drain_if_idle(&s, recording_spawn(&log));
            assert!(
                log.borrow().is_empty(),
                "rate-limit window still open => a resume would bounce"
            );
            assert!(get("sess-rl").is_some(), "queue must survive rate-limit");
        });
    }

    fn rate_limit_resetting_in(d: chrono::Duration) -> crate::session::RateLimitState {
        let now = chrono::Utc::now();
        crate::session::RateLimitState {
            resets_at: now + d,
            limit_type: crate::rate_limit_parser::RateLimitType::SessionLimit,
            parsed: true,
            error_timestamp: now,
        }
    }

    fn queue_one(id: &str, msg: &str) {
        write_queue(
            &queue_path(id).unwrap(),
            &PendingQueue {
                session_id: id.into(),
                workspace_path: "/ws".into(),
                messages: vec![msg.into()],
            },
        )
        .unwrap();
    }

    fn hold_retry_intent(id: &str) -> String {
        crate::session_driver::register_pending(
            id,
            crate::session_driver::Driver::continue_("server_error_retry"),
            crate::session_driver::PendingSpec {
                reason: "test".into(),
                not_before_ms: None,
                ttl_ms: 3_600_000,
                yield_to_turn: false,
            },
        )
        .expect("intent registered")
    }

    /// The stuck case from the field: the limit has reset but nothing is going
    /// to auto-resume the session (switched off / backed off), so the status
    /// stays RateLimited for good. The queue must not wait on it forever.
    #[test]
    fn drains_after_reset_when_no_auto_resume_claims_the_session() {
        with_temp_home(|| {
            queue_one("sess-rl-done", "hi");
            let log = std::cell::RefCell::new(Vec::new());
            let mut s = base_session("sess-rl-done", SessionStatus::RateLimited, false);
            s.rate_limit = Some(rate_limit_resetting_in(chrono::Duration::minutes(-5)));
            drain_if_idle(&s, recording_spawn(&log));
            assert_eq!(log.borrow().len(), 1, "unclaimed, reset limit => deliver");
            assert!(get("sess-rl-done").is_none());
        });
    }

    #[test]
    fn server_errored_waits_only_while_a_retry_holds_the_session() {
        with_temp_home(|| {
            queue_one("sess-se", "hi");
            let token = hold_retry_intent("sess-se");
            let log = std::cell::RefCell::new(Vec::new());
            let s = base_session("sess-se", SessionStatus::ServerErrored, false);
            drain_if_idle(&s, recording_spawn(&log));
            assert!(log.borrow().is_empty(), "a retry intent owns the session");
            assert!(get("sess-se").is_some());

            // Retry budget spent: the scheduler withdraws its intent.
            crate::session_driver::withdraw_pending("sess-se", &token);
            drain_if_idle(&s, recording_spawn(&log));
            assert_eq!(log.borrow().len(), 1, "no retry coming => deliver");
            assert!(get("sess-se").is_none());
        });
    }

    #[test]
    fn fold_appends_queue_after_base_prompt_and_commit_clears_it() {
        with_temp_home(|| {
            queue_one("sess-fold", "agent says hi");
            append_to_queue("sess-fold", "/ws", "and more").unwrap();
            let (prompt, f) = fold_into_resume("sess-fold", "继续").expect("queue folded");
            assert_eq!(prompt, "继续\n\nagent says hi\n\nand more");
            f.commit();
            assert!(get("sess-fold").is_none());
            assert!(!claim_path("sess-fold").unwrap().exists());
            assert!(fold_into_resume("sess-fold", "x").is_none(), "nothing left");
        });
    }

    #[test]
    fn fold_with_empty_base_uses_queue_alone_and_restore_keeps_order() {
        with_temp_home(|| {
            queue_one("sess-fold2", "first");
            let (prompt, f) = fold_into_resume("sess-fold2", "  ").unwrap();
            assert_eq!(prompt, "first");
            // A message arriving while the claim is out lands behind it.
            append_to_queue("sess-fold2", "/ws", "second").unwrap();
            f.restore();
            assert_eq!(get("sess-fold2").unwrap().messages, vec!["first", "second"]);
            assert!(!claim_path("sess-fold2").unwrap().exists());
        });
    }

    /// A Codex session whose turn is over must still drain: the belt-and-braces
    /// liveness recheck is source-routed, so a Codex session takes the
    /// `codex_session_alive` path (no live `codex` process for this fake id) and
    /// is NOT blocked by the Claude-only `session_pid` check (M5 P15).
    #[test]
    fn codex_session_drains_when_idle() {
        with_temp_home(|| {
            let path = queue_path("sess-codex-idle").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-codex-idle".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["follow up".into()],
                },
            )
            .unwrap();
            let log = std::cell::RefCell::new(Vec::new());
            let mut s = base_session("sess-codex-idle", SessionStatus::WaitingInput, false);
            s.agent_source = "codex".into();
            drain_if_idle(&s, recording_spawn(&log));
            let fired = log.borrow();
            assert_eq!(fired.len(), 1, "idle codex session must drain its queue");
            assert_eq!(fired[0].0, "sess-codex-idle");
            assert!(
                get("sess-codex-idle").is_none(),
                "queue cleared after firing"
            );
        });
    }

    /// The claim is the double-fire guard: whoever renames the queue file away
    /// first owns the drain, everybody else gets `None`. A read-then-delete guard
    /// passes both callers instead — that is what put two `claude --resume`
    /// processes on one transcript on 2026-09-08.
    #[test]
    fn claim_queue_admits_exactly_one_caller() {
        with_temp_home(|| {
            let path = queue_path("sess-claim").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-claim".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["hi".into()],
                },
            )
            .unwrap();
            assert!(claim_queue("sess-claim").is_some(), "first caller wins");
            assert!(
                claim_queue("sess-claim").is_none(),
                "second caller must find nothing left to claim"
            );
            release_claim("sess-claim");
            assert!(!claim_path("sess-claim").unwrap().exists());
        });
    }

    /// The real shape of the field bug: the desktop drives the drain from three
    /// independent threads, so several can hit one idle session in the same tick.
    /// Exactly one resume may be fired.
    #[test]
    fn concurrent_drains_fire_only_one_resume() {
        with_temp_home(|| {
            let path = queue_path("sess-race").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-race".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["follow up".into()],
                },
            )
            .unwrap();
            let fired = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
            let s = base_session("sess-race", SessionStatus::WaitingInput, false);
            let start = std::sync::Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let fired = fired.clone();
                    let s = s.clone();
                    let start = start.clone();
                    std::thread::spawn(move || {
                        start.wait();
                        drain_if_idle(&s, |sid, _ws, prompt, _m, _e, _p| {
                            // Hold the "spawn" open so a racing thread would have
                            // every chance to fire a second one.
                            std::thread::sleep(std::time::Duration::from_millis(20));
                            fired.lock().unwrap().push(format!("{sid}:{prompt}"));
                            Ok(())
                        });
                    })
                })
                .collect();
            for h in handles {
                h.join().unwrap();
            }
            let fired = fired.lock().unwrap();
            assert_eq!(fired.len(), 1, "exactly one resume, got {fired:?}");
            assert!(get("sess-race").is_none(), "queue consumed");
        });
    }

    #[test]
    fn remove_at_drops_one_and_keeps_order() {
        with_temp_home(|| {
            let path = queue_path("sess-rm").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-rm".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["a".into(), "b".into(), "c".into()],
                },
            )
            .unwrap();
            remove_at("sess-rm", 1).unwrap();
            let q = get("sess-rm").expect("queue still present");
            assert_eq!(q.messages, vec!["a".to_string(), "c".to_string()]);
        });
    }

    #[test]
    fn remove_at_last_message_deletes_file() {
        with_temp_home(|| {
            let path = queue_path("sess-rm1").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-rm1".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["only".into()],
                },
            )
            .unwrap();
            remove_at("sess-rm1", 0).unwrap();
            assert!(get("sess-rm1").is_none(), "empty queue file removed");
            assert!(!has_pending("sess-rm1"));
        });
    }

    #[test]
    fn remove_at_out_of_range_is_noop_success() {
        with_temp_home(|| {
            let path = queue_path("sess-rm2").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-rm2".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["x".into()],
                },
            )
            .unwrap();
            // Stale index past the end must not error and must not touch the queue.
            remove_at("sess-rm2", 5).unwrap();
            let q = get("sess-rm2").expect("queue untouched");
            assert_eq!(q.messages, vec!["x".to_string()]);
            // Missing queue file is likewise a no-op success.
            remove_at("sess-never", 0).unwrap();
        });
    }

    #[test]
    fn parked_ask_steps_aside_and_the_drain_names_the_open_card() {
        with_temp_home(|| {
            let req = crate::mcp_ipc::FleetAskRequest {
                id: "card-1".into(),
                session_id: "sess-parked".into(),
                workspace_name: String::new(),
                ai_title: None,
                task: None,
                timestamp: chrono::Utc::now().to_rfc3339(),
                parked: false,
                task_complete: false,
                questions: Vec::new(),
                review_docs: Vec::new(),
            };
            crate::parked::park("card-1", crate::parked::ParkedKind::FleetAsk, "sess-parked", "/ws", &req)
                .unwrap();
            write_queue(
                &queue_path("sess-parked").unwrap(),
                &PendingQueue {
                    session_id: "sess-parked".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["hello".into()],
                },
            )
            .unwrap();
            let log = std::cell::RefCell::new(Vec::new());
            let s = base_session("sess-parked", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, recording_spawn(&log));
            let fired = log.borrow();
            assert_eq!(fired.len(), 1, "a parked fleet__ask card no longer holds the queue");
            assert!(fired[0].1.contains("card-1"), "{}", fired[0].1);
            assert!(fired[0].1.ends_with("hello"), "{}", fired[0].1);
            assert!(!crate::parked::is_parked("card-1"));
            assert!(crate::ask_preempt::is_detached("card-1"));
        });
    }

    #[test]
    fn parked_a2ui_steps_aside_and_the_drain_names_its_tool() {
        with_temp_home(|| {
            let req = crate::mcp_a2ui_ipc::A2uiRenderRequest {
                id: "a2ui-1".into(),
                session_id: "sess-a2ui".into(),
                workspace_name: String::new(),
                ai_title: None,
                task: None,
                timestamp: chrono::Utc::now().to_rfc3339(),
                parked: false,
                message_tree: serde_json::json!({}),
            };
            crate::parked::park("a2ui-1", crate::parked::ParkedKind::A2uiRender, "sess-a2ui", "/ws", &req)
                .unwrap();
            write_queue(
                &queue_path("sess-a2ui").unwrap(),
                &PendingQueue {
                    session_id: "sess-a2ui".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["hello".into()],
                },
            )
            .unwrap();
            let log = std::cell::RefCell::new(Vec::new());
            let s = base_session("sess-a2ui", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, recording_spawn(&log));
            let fired = log.borrow();
            assert_eq!(fired.len(), 1, "a parked A2UI card no longer holds the queue");
            assert!(fired[0].1.contains("`fleet__render_a2ui`"), "{}", fired[0].1);
            assert!(!fired[0].1.contains("fleet__ask"), "{}", fired[0].1);
            assert!(fired[0].1.ends_with("hello"), "{}", fired[0].1);
            assert!(crate::mcp_a2ui_ipc::read_request("a2ui-1").is_some());
            assert!(crate::ask_preempt::is_detached("a2ui-1"));
        });
    }

    #[test]
    fn parked_elicitation_still_holds_the_queue() {
        with_temp_home(|| {
            crate::parked::park(
                "elic-1",
                crate::parked::ParkedKind::Elicitation,
                "sess-elic",
                "/ws",
                &serde_json::json!({}),
            )
            .unwrap();
            write_queue(
                &queue_path("sess-elic").unwrap(),
                &PendingQueue {
                    session_id: "sess-elic".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["hello".into()],
                },
            )
            .unwrap();
            let log = std::cell::RefCell::new(Vec::new());
            let s = base_session("sess-elic", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, recording_spawn(&log));
            assert!(log.borrow().is_empty());
            assert!(get("sess-elic").is_some(), "queue kept for after the answer");
        });
    }

    #[test]
    fn combines_messages_and_clears_when_idle() {
        with_temp_home(|| {
            let path = queue_path("sess-idle").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-idle".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["first".into(), "second".into()],
                },
            )
            .unwrap();
            let log = std::cell::RefCell::new(Vec::new());
            let s = base_session("sess-idle", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, recording_spawn(&log));
            let fired = log.borrow();
            assert_eq!(
                fired.len(),
                1,
                "burst combines into ONE resume (queue dir was {:?})",
                pending_dir(),
            );
            assert_eq!(fired[0].0, "sess-idle");
            assert_eq!(fired[0].1, "first\n\nsecond", "messages joined in order");
            assert!(get("sess-idle").is_none(), "queue cleared after firing");
        });
    }

    /// 2026-10-26, session 5c9b9a59: a watch event queued behind a stale drive
    /// lease was claimed by the drain, refused by the same lease, and dropped.
    /// A refusal starts nothing, so the text must survive for the next tick —
    /// ahead of whatever arrived meanwhile — and be delivered exactly once.
    #[test]
    fn lease_refusal_requeues_and_next_drain_delivers_once() {
        with_temp_home(|| {
            let path = queue_path("sess-lease").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-lease".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["first".into(), "second".into()],
                },
            )
            .unwrap();
            let s = base_session("sess-lease", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, |sid, ws, _, _, _, _| {
                // Another sender enqueues while the drain holds the claim.
                append_to_queue(sid, ws, "newer").unwrap();
                Err("drive lease: session is already being driven by watch".into())
            });
            let q = get("sess-lease").expect("refused drain must keep the queue");
            assert_eq!(q.messages, vec!["first", "second", "newer"], "claimed messages go back first");
            assert!(!claim_path("sess-lease").unwrap().exists(), "claim released");

            let log = std::cell::RefCell::new(Vec::new());
            drain_if_idle(&s, recording_spawn(&log));
            drain_if_idle(&s, recording_spawn(&log));
            let fired = log.borrow();
            assert_eq!(fired.len(), 1, "delivered once, not once per tick");
            assert_eq!(fired[0].1, "first\n\nsecond\n\nnewer");
            assert!(get("sess-lease").is_none(), "queue cleared after delivery");
        });
    }

    #[test]
    fn non_refusal_spawn_failure_still_drops_the_queue() {
        with_temp_home(|| {
            let path = queue_path("sess-fail").unwrap();
            write_queue(
                &path,
                &PendingQueue {
                    session_id: "sess-fail".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["x".into()],
                },
            )
            .unwrap();
            let s = base_session("sess-fail", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, |_, _, _, _, _, _| Err("spawn claude: No such file".into()));
            assert!(get("sess-fail").is_none(), "an unstartable spawn must not retry forever");
        });
    }

    /// Write a handoff chain into the (already isolated) FLEET_HOME so the
    /// retirement lookups have something to read.
    fn write_chain(hops: &[(&str, &str)]) {
        let dir = crate::session::real_home_dir()
            .unwrap()
            .join(".fleet")
            .join("handoffs")
            .join("chain");
        fs::create_dir_all(&dir).unwrap();
        let links: Vec<serde_json::Value> = hops
            .iter()
            .map(|(from, to)| {
                serde_json::json!({
                    "fromSessionId": from,
                    "toSessionId": to,
                    "note": "n",
                    "handedAt": 1u64,
                })
            })
            .collect();
        let chain = serde_json::json!({
            "chainId": "c1",
            "workspacePath": "/ws",
            "links": links,
        });
        fs::write(dir.join("c1.json"), chain.to_string()).unwrap();
    }

    /// A queue written before its session handed the baton over must not fire:
    /// resuming a retired hop runs a second agent beside the successor that owns
    /// the work. The messages are not dropped either — they are for whoever is
    /// doing the work, so they move to the live end of the chain.
    #[test]
    fn a_retired_hop_moves_its_queue_to_the_live_baton_instead_of_firing() {
        with_temp_home(|| {
            write_chain(&[("hop-a", "hop-b"), ("hop-b", "hop-c")]);
            write_queue(
                &queue_path("hop-a").unwrap(),
                &PendingQueue {
                    session_id: "hop-a".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["steer left".into(), "and then right".into()],
                },
            )
            .unwrap();

            let log = std::cell::RefCell::new(Vec::new());
            let s = base_session("hop-a", SessionStatus::WaitingInput, false);
            drain_if_idle(&s, recording_spawn(&log));

            assert!(
                log.borrow().is_empty(),
                "the retired hop must not be resumed"
            );
            assert!(get("hop-a").is_none(), "its queue is gone");
            let moved = get("hop-c").expect("messages landed on the live baton");
            assert_eq!(moved.messages, vec!["steer left", "and then right"]);

            // And the live baton itself still drains normally.
            let live = base_session("hop-c", SessionStatus::WaitingInput, false);
            drain_if_idle(&live, recording_spawn(&log));
            assert_eq!(log.borrow().len(), 1);
            assert_eq!(log.borrow()[0].0, "hop-c");
        });
    }

    /// `live_target` is what the front ends report, so it has to name the hop the
    /// message actually lands on — itself when the session never relayed.
    #[test]
    fn live_target_follows_the_chain_to_its_end() {
        with_temp_home(|| {
            write_chain(&[("hop-a", "hop-b"), ("hop-b", "hop-c")]);
            assert_eq!(live_target("hop-a"), "hop-c");
            assert_eq!(live_target("hop-b"), "hop-c");
            assert_eq!(live_target("hop-c"), "hop-c");
            assert_eq!(live_target("unrelated"), "unrelated");
        });
    }

    /// The desktop's `restamp_marks_and_emit` re-enriches the *cached* session
    /// list in place, so an enricher that only ever writes on a hit leaves the
    /// last cancelled chip stuck on screen until the next full rescan (tens of
    /// seconds). The store is the whole truth — a session with no queue file
    /// must come out with an empty `pending_messages`, whether or not any
    /// *other* session still has one.
    #[test]
    fn enrich_clears_stale_pending_on_cached_list() {
        with_temp_home(|| {
            let mut list = vec![
                base_session("sess-a", SessionStatus::Executing, true),
                base_session("sess-b", SessionStatus::Executing, true),
            ];
            // Simulate an already-enriched cached list.
            list[0].pending_messages = vec!["stale-a".into()];
            list[1].pending_messages = vec!["stale-b".into()];

            // Only sess-b still has a queue on disk; sess-a's was just cancelled.
            write_queue(
                &queue_path("sess-b").unwrap(),
                &PendingQueue {
                    session_id: "sess-b".into(),
                    workspace_path: "/ws".into(),
                    messages: vec!["live-b".into()],
                },
            )
            .unwrap();

            // A queued agent message is stored framed; its chip shows the body.
            append_to_queue("sess-c", "/ws", &crate::live_inject::frame_as_agent("from-agent")).unwrap();
            let mut c = vec![base_session("sess-c", SessionStatus::Executing, true)];
            enrich_sessions(&mut c);
            assert_eq!(c[0].pending_messages, vec!["from-agent".to_string()]);
            clear("sess-c").unwrap();

            enrich_sessions(&mut list);
            assert!(
                list[0].pending_messages.is_empty(),
                "cancelled queue must clear the cached chip, got {:?}",
                list[0].pending_messages
            );
            assert_eq!(list[1].pending_messages, vec!["live-b".to_string()]);

            // Cancelling the *last* queue in the whole store must clear too —
            // an empty store is not "nothing to do".
            clear("sess-b").unwrap();
            enrich_sessions(&mut list);
            assert!(
                list[1].pending_messages.is_empty(),
                "empty store must clear every cached chip, got {:?}",
                list[1].pending_messages
            );
        });
    }
}
