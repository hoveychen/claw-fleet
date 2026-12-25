//! Live observation of a `dsh web` instance over its mux WebSocket.
//!
//! `session/list` (polled by [`crate::dsh_source`]) carries one liveness bit per
//! session — `running` — which collapses every phase of a turn into "Active".
//! The fine phases Fleet shows for the other two sources (Thinking / Streaming /
//! Executing / Processing) exist in dsh only as events, and events are only
//! published on the socket.
//!
//! ## One socket, many logical streams
//!
//! 0.1.2 replaced 0.1.1's two downlink sockets (`/api/events.mux` and
//! `/api/events.host`, both gone) with a single multiplexed one at
//! [`REMOTE_MUX_PATH`], behind the same cookie gate as `/api`. The client opens
//! logical streams on it and the host answers per stream:
//!
//! ```text
//! → {"type":"open","streamId":"<uuid>","endpoint":"$events","payload":{"args":{}}}
//! ← {"type":"item","streamId":"<uuid>","value":{"type":"ready","clientId":…}}
//! ← {"type":"end"|"error","streamId":"<uuid>",…}
//! ```
//!
//! Fleet opens two kinds ([`StreamKind`]):
//!
//! * **`$events`** — host-wide. Its opening `ready` frame carries the
//!   `clientId` every decision answer is scoped to, and its `emit` frames carry
//!   `api-session/status` (the `running` bit, pushed instead of polled).
//!   Answerable requests — `approval/request`, `user-questions/request` —
//!   arrive here as `waterfall` frames and go to [`crate::dsh_decisions`].
//! * **`session/follow`** — one per session, opened on demand. This is the only
//!   place a turn's lifecycle appears (`turn/start`, `step/start`,
//!   `assistant/chunk`, `tool/call`, `step/end`, `turn/end`); 0.1.1's global
//!   feed of every session's events no longer exists. Its opening snapshot also
//!   carries the `cursor` that [`crate::dsh_source`] needs before it can read
//!   history through `session/page`.
//!
//! Because the fine phases are per-session now, they have to be *asked* for: the
//! launch path follows a session it is about to prompt, and the pump follows any
//! session the host reports running.
//!
//! ## The socket is scoped to its own server process
//!
//! Measured on 0.1.1 against two concurrent `dsh web` instances sharing one
//! `~/.dsh` home: while instance A ran a full turn, instance B published
//! **nothing** about it and its `session/list` reported `running: false`
//! throughout — A's reported `true`. Sessions are shared through the on-disk
//! log; the *live* view is not.
//!
//! So this watcher observes turns Fleet drives through Fleet's own server, which
//! is what the spawn/resume path does. A session someone runs in their own `dsh`
//! TUI still appears in the list with its history and token totals, but it has
//! no live phase for Fleet to show — and no `running` bit either, so that limit
//! predates this module rather than being introduced by it.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use futures::StreamExt;
use serde_json::Value;
use tokio::sync::mpsc;

use crate::dsh_client::DshClient;
use crate::session::SessionStatus;

/// How long a pushed phase stays authoritative after the last frame that set it.
///
/// A finished turn leaves `WaitingInput` behind; that is genuine information for
/// a while, but a session nobody has touched in half a minute is Idle by Fleet's
/// convention (`Active // file written < 30s ago`), so the overlay expires and
/// the polled status stands again.
const LIVE_STATUS_TTL_MS: u64 = 30_000;

/// How long a session may go without any event and still count as mid-turn for
/// [`LiveView::sessions_in_turn`]. Long, on purpose: a turn blocked on
/// `ask_user_question` or a long tool emits nothing while it waits, and that is
/// exactly the turn a restart must not kill.
const IN_TURN_QUIET_MS: u64 = 30 * 60 * 1000;

/// Give up on a handshake that never completes, so a half-open socket cannot
/// park the reconnect loop forever (the failure mode `mobile_relay` hit live).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

/// Wait between reconnect attempts. `dsh web` is on loopback, so a failure here
/// means the server is down or restarting, not that the network is congested.
const RECONNECT_BACKOFF: Duration = Duration::from_secs(2);

/// How long a read may block before the loop re-checks the stop flag. Bounds how
/// long `Drop` waits for the thread to notice it is finished.
const READ_TICK: Duration = Duration::from_secs(1);

/// The one WebSocket route dsh 0.1.2 publishes on. Every logical stream — the
/// host-wide `$events` and one `session/follow` per followed session — is
/// multiplexed over it (`REMOTE_STREAM_MUX_PATH` in
/// `@deepseek-ai/dsh-api-gateway`). 0.1.1's `/api/events.mux` and
/// `/api/events.host` are both gone.
const REMOTE_MUX_PATH: &str = "/api/remote.mux";

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

// ── Frame decoding ──────────────────────────────────────────────────────────

/// One logical stream Fleet opens on the mux.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamKind {
    /// `$events` — the host-wide forwarded-event stream. Exactly one per socket.
    Events,
    /// `session/follow` — one session's durable log, opened on demand.
    Follow(String),
}

/// One decoded mux envelope, before its `value` is interpreted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MuxEnvelope {
    /// `{"type":"item","streamId":…,"value":…}` — `value` may be absent.
    Item { stream_id: String, value: Value },
    /// `{"type":"end","streamId":…}` — the stream completed normally.
    End { stream_id: String },
    /// `{"type":"error","streamId":…,"error":{code,message,details}}`.
    Error {
        stream_id: String,
        code: String,
        message: String,
    },
    /// Anything this build does not recognise. dsh is a developer preview whose
    /// frame set grows between releases, so an unknown frame is not a failure.
    Ignored,
}

/// Decode one text message off `/api/remote.mux`.
pub fn parse_envelope(text: &str) -> MuxEnvelope {
    let Ok(parsed) = serde_json::from_str::<Value>(text) else {
        return MuxEnvelope::Ignored;
    };
    let stream_id = parsed
        .get("streamId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if stream_id.is_empty() {
        return MuxEnvelope::Ignored;
    }
    match parsed.get("type").and_then(Value::as_str) {
        Some("item") => MuxEnvelope::Item {
            stream_id,
            value: parsed.get("value").cloned().unwrap_or(Value::Null),
        },
        Some("end") => MuxEnvelope::End { stream_id },
        Some("error") => {
            let error = parsed.get("error");
            MuxEnvelope::Error {
                stream_id,
                code: error
                    .and_then(|e| e.get("code"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown")
                    .to_string(),
                message: error
                    .and_then(|e| e.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string(),
            }
        }
        _ => MuxEnvelope::Ignored,
    }
}

/// One decoded stream item, reduced to what Fleet acts on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DshFrame {
    /// The `$events` opening item. `client_id` is required by every later
    /// waterfall answer, so it is published rather than folded into state.
    Ready { client_id: String },
    /// One entry of a session's durable event log, off its `session/follow`.
    ///
    /// `block_type` is only populated for `assistant/chunk`, whose phase depends
    /// on what kind of block is streaming (text vs reasoning vs tool call).
    Event {
        session_id: String,
        kind: String,
        /// The event's position in the session log. The cursor a history read
        /// needs is the newest one seen, so every event advances it.
        seq: u64,
        block_type: Option<String>,
        /// `turn/end`'s `data.reason.kind` — observed as `completed` when the
        /// agent finished on its own and `aborted` when `session/cancel` cut it
        /// short. Absent on every other event.
        reason_kind: Option<String>,
    },
    /// `api-session/status` — the coarse running bit, pushed on `$events`.
    Status { session_id: String, running: bool },
    /// `api-session/added`, `api-session/removed` or `api-session/activity`:
    /// the host's session list changed (a session was created, an agent came
    /// or went, a session was disposed, or a user prompt landed). Carries
    /// nothing Fleet folds in; it only tells the roster cache to refetch.
    RosterChanged,
    /// A follow stream's opening `snapshot`, reduced to its `cursor`.
    ///
    /// That cursor is the only legitimate source of `session/page`'s required
    /// `throughSeq` ("Inclusive log cut obtained from the corresponding follow
    /// opening frame"). `session/list`'s `projections.asOfSeq` looks like it but
    /// is not: measured live, a settled session reported `asOfSeq` 2 against a
    /// real cursor of 135, so paging through it would have truncated the
    /// history to its first two events.
    Cursor { session_id: String, seq: u64 },
    /// `approval/request` — a tool call the session's policy will not run
    /// unattended, delivered as a waterfall. Answerable: [`crate::dsh_decisions`]
    /// raises a card and answers on `event_id` through `$events/result`.
    ///
    /// Not to be confused with the `approval/asked` *session event*, which the
    /// follow stream carries at the same moment: that one is the durable audit
    /// record, it has no event id of its own, and answering it is impossible.
    ApprovalRequested {
        event_id: String,
        session_id: String,
        tool_name: String,
        call_id: Option<String>,
        reason: Option<String>,
    },
    /// `user-questions/request` — the agent called `ask_user_question`.
    QuestionRequested {
        event_id: String,
        session_id: String,
        questions: Vec<crate::dsh_decisions::DshQuestion>,
    },
    /// The host withdrew a pending waterfall: `{"type":"cancel","eventId":…}`.
    /// One shape for both kinds — a cancellation names only the event id, and
    /// the bridge knows which card that id belongs to.
    Withdrawn { event_id: String },
    /// Everything Fleet does not act on: `api-session/error`, settings and
    /// adapter notices, follow snapshots (their projections already reach Fleet
    /// through `session/list`).
    Ignored,
}

impl DshFrame {
    /// Whether this frame belongs to the decision bridge rather than to the
    /// phase state machine.
    pub fn is_decision(&self) -> bool {
        matches!(
            self,
            Self::ApprovalRequested { .. }
                | Self::QuestionRequested { .. }
                | Self::Withdrawn { .. }
        )
    }
}

/// Which block an `assistant/chunk` belongs to, across the chunk shapes dsh
/// emits. `block-start` names it outright; the deltas only imply it.
fn chunk_block_type(chunk: &Value) -> Option<String> {
    if let Some(bt) = chunk.get("blockType").and_then(Value::as_str) {
        return Some(bt.to_string());
    }
    if let Some(bt) = chunk
        .get("block")
        .and_then(|b| b.get("type"))
        .and_then(Value::as_str)
    {
        return Some(bt.to_string());
    }
    match chunk.get("type").and_then(Value::as_str) {
        Some("text-delta") => Some("text".into()),
        Some("tool-call-delta") => Some("tool-call".into()),
        Some("reasoning-delta") | Some("thinking-delta") => Some("reasoning".into()),
        // `usage` and `finish` are bookkeeping chunks with no block of their own.
        _ => None,
    }
}

/// Interpret one `item` value against the stream it arrived on.
///
/// The two streams carry different vocabularies — `$events` carries
/// ready/emit/waterfall/cancel, a follow carries snapshot/event — and nothing in
/// the value itself says which, so the stream identity has to be passed in.
pub fn decode_item(kind: &StreamKind, value: &Value) -> DshFrame {
    match kind {
        StreamKind::Events => decode_event_stream_item(value),
        StreamKind::Follow(session_id) => decode_follow_item(session_id, value),
    }
}

/// One item off `$events`.
fn decode_event_stream_item(value: &Value) -> DshFrame {
    match value.get("type").and_then(Value::as_str) {
        Some("ready") => match value.get("clientId").and_then(Value::as_str) {
            Some(client_id) if !client_id.is_empty() => DshFrame::Ready {
                client_id: client_id.to_string(),
            },
            // A generation with no client id can never answer a waterfall, so it
            // is worth naming rather than silently dropping.
            _ => DshFrame::Ignored,
        },
        Some("emit") => decode_emit(value),
        Some("waterfall") => decode_waterfall(value),
        Some("cancel") => match value.get("eventId").and_then(Value::as_str) {
            Some(event_id) if !event_id.is_empty() => DshFrame::Withdrawn {
                event_id: event_id.to_string(),
            },
            _ => DshFrame::Ignored,
        },
        _ => DshFrame::Ignored,
    }
}

/// `{"type":"emit","event":…,"args":[…]}` — positional args, per the Cordis
/// listener signature the host forwards without renaming.
fn decode_emit(value: &Value) -> DshFrame {
    let event = value.get("event").and_then(Value::as_str).unwrap_or("");
    let args = value.get("args").and_then(Value::as_array);
    let arg = |i: usize| args.and_then(|a| a.get(i));
    match event {
        // `api-session/status(sessionId, running)`.
        "api-session/status" => {
            let Some(session_id) = arg(0).and_then(Value::as_str).filter(|s| !s.is_empty()) else {
                return DshFrame::Ignored;
            };
            DshFrame::Status {
                session_id: session_id.to_string(),
                running: arg(1).and_then(Value::as_bool).unwrap_or(false),
            }
        }
        "api-session/added" | "api-session/removed" | "api-session/activity" => {
            DshFrame::RosterChanged
        }
        _ => DshFrame::Ignored,
    }
}

/// `{"type":"waterfall","event":…,"eventId":…,"agentId":…,"request":{…}}`.
///
/// `agentId` is the session id for the session-scoped agents Fleet drives —
/// verified live against `approval/request` raised by a Fleet-created session.
fn decode_waterfall(value: &Value) -> DshFrame {
    let event = value.get("event").and_then(Value::as_str).unwrap_or("");
    let event_id = value
        .get("eventId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    // Without the event id there is no way to answer, and a card nobody can
    // answer is worse than no card: it would block the turn behind a button
    // whose answer the host would refuse.
    if event_id.is_empty() {
        return DshFrame::Ignored;
    }
    let session_id = value
        .get("agentId")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let request = value.get("request");
    let field = |key: &str| {
        request
            .and_then(|r| r.get(key))
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };

    match event {
        "approval/request" => match field("toolName") {
            Some(tool_name) => DshFrame::ApprovalRequested {
                event_id,
                session_id,
                tool_name,
                call_id: field("callId"),
                reason: field("reason"),
            },
            None => DshFrame::Ignored,
        },
        "user-questions/request" => {
            let questions: Vec<crate::dsh_decisions::DshQuestion> = request
                .and_then(|r| r.get("questions"))
                .and_then(Value::as_array)
                .map(|qs| {
                    qs.iter()
                        .filter_map(crate::dsh_decisions::DshQuestion::from_value)
                        .collect()
                })
                .unwrap_or_default();
            if questions.is_empty() {
                return DshFrame::Ignored;
            }
            DshFrame::QuestionRequested {
                event_id,
                session_id,
                questions,
            }
        }
        _ => DshFrame::Ignored,
    }
}

/// One item off a `session/follow`.
///
/// The opening `snapshot`'s *records* are deliberately not folded: they are
/// history Fleet reads through `session/page`, and replaying them as live events
/// would drive the phase machine from a log that finished minutes ago. Its
/// `cursor` is kept, because that page read cannot be made without it.
fn decode_follow_item(session_id: &str, value: &Value) -> DshFrame {
    if value.get("type").and_then(Value::as_str) == Some("snapshot") {
        return match value.get("cursor").and_then(Value::as_u64) {
            Some(seq) => DshFrame::Cursor {
                session_id: session_id.to_string(),
                seq,
            },
            None => DshFrame::Ignored,
        };
    }
    if value.get("type").and_then(Value::as_str) != Some("event") {
        return DshFrame::Ignored;
    }
    let event = value.get("event");
    let kind = event
        .and_then(|e| e.get("type"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if kind.is_empty() {
        return DshFrame::Ignored;
    }
    let data = event.and_then(|e| e.get("data"));
    DshFrame::Event {
        session_id: session_id.to_string(),
        kind,
        seq: event
            .and_then(|e| e.get("seq"))
            .and_then(Value::as_u64)
            .unwrap_or(0),
        block_type: data.and_then(|d| d.get("chunk")).and_then(chunk_block_type),
        reason_kind: data
            .and_then(|d| d.get("reason"))
            .and_then(|r| r.get("kind"))
            .and_then(Value::as_str)
            .map(str::to_string),
    }
}

// ── Phase derivation ────────────────────────────────────────────────────────

/// Map one event onto Fleet's phase vocabulary, or `None` to keep the current
/// phase (bookkeeping events that say nothing about what the agent is doing).
///
/// The mapping follows [`SessionStatus`]'s own definitions rather than the event
/// names: `Executing` means a tool is the thing in flight, `Processing` means
/// Fleet is waiting on the model with nothing streaming yet, `Streaming` means
/// visible text is arriving.
fn phase_of(kind: &str, block_type: Option<&str>) -> Option<SessionStatus> {
    match kind {
        // A turn or step has been admitted but nothing is streaming yet, and a
        // finished tool hands control back to the model the same way.
        "turn/start" | "step/start" | "step/end" | "tool/result" => Some(SessionStatus::Processing),
        // The tool itself is now running.
        "tool/call" => Some(SessionStatus::Executing),
        "turn/end" => Some(SessionStatus::WaitingInput),
        "assistant/chunk" => match block_type {
            Some("reasoning") | Some("thinking") => Some(SessionStatus::Thinking),
            Some("text") => Some(SessionStatus::Streaming),
            Some("tool-call") => Some(SessionStatus::Executing),
            _ => None,
        },
        _ => None,
    }
}

/// What the sockets currently know about one session.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LiveSession {
    /// Last pushed `api-session/status`.
    pub running: bool,
    /// Phase derived from the most recent event that carried one.
    pub phase: SessionStatus,
    /// When that phase was set — drives [`LIVE_STATUS_TTL_MS`].
    pub phase_at_ms: u64,
    /// When the newest event of *any* kind arrived, by Fleet's clock.
    ///
    /// Distinct from [`Self::phase_at_ms`] on purpose: that one only moves for
    /// events the phase machine understands, while this is the session's
    /// last-activity clock and has to move for bookkeeping events too. `None`
    /// until the sockets report on this session at all.
    pub last_event_at_ms: Option<u64>,
    /// Newest log position this follow stream has reported — the opening
    /// snapshot's `cursor`, then every event's `seq`. `session/page` refuses a
    /// `throughSeq` past the real cursor, so this only ever tracks positions the
    /// server has already published.
    pub cursor: Option<u64>,
}

impl LiveSession {
    /// The phase to overlay on the polled session, or `None` to leave the polled
    /// status alone (nothing pushed yet, or the last push has gone stale).
    pub fn effective_phase(&self, now_ms: u64) -> Option<SessionStatus> {
        if self.phase_at_ms == 0 {
            return None;
        }
        if self.running || now_ms.saturating_sub(self.phase_at_ms) <= LIVE_STATUS_TTL_MS {
            return Some(self.phase.clone());
        }
        None
    }
}

/// Called once when a session's turn ends; `true` when it ran to completion.
pub type TurnEndCallback = Box<dyn FnOnce(bool) + Send>;

/// Called for every session whose turn completes live — see
/// [`LiveView::set_turn_completed_hook`].
pub type TurnCompletedHook = Arc<dyn Fn(&str) + Send + Sync>;

/// Receives every raw `session/follow` item of one session, before Fleet's
/// phase decoding throws the payload away — see [`LiveView::tap`].
pub type RawItemTap = Arc<dyn Fn(&Value) + Send + Sync>;

/// A registered [`RawItemTap`]; dropping it unregisters the tap.
pub struct TapHandle {
    live: SharedLive,
    session_id: String,
    id: u64,
}

impl Drop for TapHandle {
    fn drop(&mut self) {
        self.live.untap(&self.session_id, self.id);
    }
}

/// The per-session live view both sockets write into.
///
/// Two maps, two locks: `sessions` is read on every scan tick, while `waiters`
/// is touched only when a Fleet-driven turn starts and when it ends. Sharing one
/// lock would make every scan contend with callbacks that may run arbitrary
/// caller code.
#[derive(Default)]
pub struct LiveView {
    sessions: Mutex<HashMap<String, LiveSession>>,
    waiters: Mutex<HashMap<String, Vec<TurnEndCallback>>>,
    /// Whether the last attempt to reach the mux socket failed outright.
    ///
    /// Cleared whenever a generation connects, set when the handshake itself
    /// fails (connection refused, timeout, 401). Read by
    /// [`Self::cursor_for_history`]: a cut can only arrive on that socket, so
    /// once the server has proven unreachable there is nothing left to wait for.
    /// Deliberately *not* "is a generation live right now" — during a cold start
    /// the socket is legitimately mid-handshake, and a read that gave up on that
    /// would fail every first transcript open.
    unreachable: AtomicBool,
    /// Sessions whose follow stream **this generation of the socket refused**.
    ///
    /// A refusal is not a slow answer: dsh answers `session/agent-busy:
    /// subagent Sessions require their durable parent address` for a session
    /// that can never be followed under its own id, and nothing further will
    /// arrive on that stream. Without this, [`Self::cursor_for_history`] waits
    /// out the full budget for such a session on every single read — measured
    /// 2026-09-14, four refused sessions cost 20s of the 48s a full dsh usage
    /// fold took, every pass, forever.
    ///
    /// Scoped to one socket generation and cleared on reconnect: whether a
    /// session is addressable is the server's call, and a later generation
    /// (or a later dsh) may answer differently.
    follow_refused: Mutex<HashSet<String>>,
    /// Raw-item taps by session — see [`Self::tap`]. Its own lock for the same
    /// reason `waiters` has one: taps run caller code on every follow item.
    taps: Mutex<HashMap<String, Vec<(u64, RawItemTap)>>>,
    /// Mints tap ids so a handle unregisters exactly its own tap.
    next_tap_id: std::sync::atomic::AtomicU64,
    /// See [`Self::set_turn_completed_hook`].
    turn_completed: Mutex<Option<TurnCompletedHook>>,
}

/// Handle shared between the socket follower and its owner.
pub type SharedLive = Arc<LiveView>;

impl LiveView {
    /// Fold one frame in. Split out from the socket loop so the state machine is
    /// testable without a server.
    pub fn apply(&self, frame: DshFrame, now_ms: u64) {
        match frame {
            DshFrame::Event {
                session_id,
                kind,
                seq,
                block_type,
                reason_kind,
            } => {
                // A reconnect replays frames the view has already folded; only
                // an event past the newest position seen so far is news.
                let fresh = {
                    let mut guard = self
                        .sessions
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    let entry = guard.entry(session_id.clone()).or_default();
                    let fresh = entry.cursor.is_none_or(|c| seq > c);
                    if let Some(phase) = phase_of(&kind, block_type.as_deref()) {
                        entry.phase = phase;
                        entry.phase_at_ms = now_ms;
                    }
                    // Every event advances the cut a history read may ask for,
                    // whether or not it means anything to the phase machine.
                    entry.cursor = Some(entry.cursor.map_or(seq, |c| c.max(seq)));
                    // …and the activity clock, for the same reason: a reconnect
                    // replays frames, so neither may regress.
                    entry.last_event_at_ms =
                        Some(entry.last_event_at_ms.map_or(now_ms, |t| t.max(now_ms)));
                    fresh
                };
                if kind == "turn/end" {
                    // `aborted` (session/cancel) is the one other kind observed
                    // live; treat anything that is not an outright completion as
                    // a failed turn so the caller does not record it as success.
                    let completed = reason_kind.as_deref() == Some("completed");
                    self.settle(&session_id, completed);
                    if completed && fresh {
                        let hook = self
                            .turn_completed
                            .lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .clone();
                        if let Some(hook) = hook {
                            hook(&session_id);
                        }
                    }
                }
            }
            DshFrame::Status {
                session_id,
                running,
            } => {
                let mut guard = self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                guard.entry(session_id).or_default().running = running;
                drop(guard);
                // A turn starting or ending changes the row's tokens, title
                // and clock, which only `session/list` carries.
                crate::dsh_source::invalidate_roster();
            }
            DshFrame::RosterChanged => crate::dsh_source::invalidate_roster(),
            DshFrame::Cursor { session_id, seq } => {
                let mut guard = self
                    .sessions
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                let entry = guard.entry(session_id).or_default();
                entry.cursor = Some(entry.cursor.map_or(seq, |c| c.max(seq)));
            }
            // The answerable frames and their resolutions carry no phase; the
            // pump routes them to `dsh_decisions` instead of here.
            _ => {}
        }
    }

    /// Run (and forget) every callback waiting on this session's turn.
    ///
    /// Callbacks run outside the lock: they are caller-supplied and may take
    /// their own locks, which would otherwise be a deadlock waiting to happen.
    fn settle(&self, session_id: &str, success: bool) {
        let waiting = {
            let mut guard = self
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.remove(session_id).unwrap_or_default()
        };
        for cb in waiting {
            cb(success);
        }
    }

    /// Call `hook` whenever any session's turn completes, as opposed to
    /// [`Self::on_turn_end`], which waits on one turn Fleet itself drove.
    ///
    /// This is dsh's counterpart of Claude's `Stop` hook and codex's `notify`:
    /// the moment a registered handoff relay has to fire. An aborted turn does
    /// not count (neither of the other two fires on an interrupt), and neither
    /// does a `turn/end` replayed by a reconnect — that turn ended long ago, and
    /// firing on it could relay a session mid-way through its next turn.
    pub fn set_turn_completed_hook(&self, hook: TurnCompletedHook) {
        *self
            .turn_completed
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(hook);
    }

    /// Call `cb` when this session's next `turn/end` arrives.
    ///
    /// Fleet's spawn/resume contract wants a completion signal, and dsh has no
    /// per-session process whose exit could provide one — the turn runs inside
    /// the shared server. `turn/end` is that signal.
    pub fn on_turn_end(&self, session_id: &str, cb: TurnEndCallback) {
        self.waiters
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_id.to_string())
            .or_default()
            .push(cb);
    }

    /// Hand every raw `session/follow` item of `session_id` to `tap`, for as
    /// long as the returned handle lives.
    ///
    /// The phase machine keeps only what a phase needs from a follow item and
    /// drops the payload — the streamed text, the per-call usage, the tool
    /// call's name. [`crate::dsh_explain`] needs exactly that payload for the
    /// one session it forked, so the pump offers each item here first
    /// ([`Self::offer_raw`]) and the fold happens on the tap's side. `live`
    /// is the shared view the handle unregisters through.
    pub fn tap(self: &Arc<Self>, session_id: &str, tap: RawItemTap) -> TapHandle {
        let id = self
            .next_tap_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.taps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry(session_id.to_string())
            .or_default()
            .push((id, tap));
        TapHandle {
            live: Arc::clone(self),
            session_id: session_id.to_string(),
            id,
        }
    }

    fn untap(&self, session_id: &str, id: u64) {
        let mut guard = self
            .taps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(list) = guard.get_mut(session_id) {
            list.retain(|(tap_id, _)| *tap_id != id);
            if list.is_empty() {
                guard.remove(session_id);
            }
        }
    }

    /// Offer one raw follow item to `session_id`'s taps, if it has any.
    ///
    /// The taps are cloned out before they run: they are caller code and may
    /// drop their own handle from inside, which would otherwise deadlock on
    /// the registry lock.
    pub fn offer_raw(&self, session_id: &str, value: &Value) {
        let taps: Vec<RawItemTap> = {
            let guard = self
                .taps
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match guard.get(session_id) {
                Some(list) if !list.is_empty() => list.iter().map(|(_, t)| Arc::clone(t)).collect(),
                _ => return,
            }
        };
        for tap in taps {
            tap(value);
        }
    }

    /// The phase to overlay for `session_id`, if a fresh one exists.
    pub fn phase_of(&self, session_id: &str, now_ms: u64) -> Option<SessionStatus> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|s| s.effective_phase(now_ms))
    }

    /// Record the outcome of one attempt to reach the mux socket.
    ///
    /// Connecting also clears [`Self::follow_refused`]: those refusals belong to
    /// the generation that collected them.
    pub fn set_unreachable(&self, unreachable: bool) {
        self.unreachable.store(unreachable, Ordering::SeqCst);
        if !unreachable {
            self.follow_refused
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .clear();
        }
    }

    /// Sessions the sockets say are mid-turn: dsh pushed `running`, or the last
    /// phase-bearing event left a turn open. Either only counts while the session
    /// produced an event within [`IN_TURN_QUIET_MS`], so a turn whose `turn/end`
    /// never arrived cannot hold the answer at "busy" forever.
    pub fn sessions_in_turn(&self, now_ms: u64) -> Vec<String> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(_, s)| {
                let open = s.running
                    || (s.phase_at_ms != 0 && s.phase != SessionStatus::WaitingInput);
                let recent = s
                    .last_event_at_ms
                    .is_some_and(|t| now_ms.saturating_sub(t) <= IN_TURN_QUIET_MS);
                open && recent
            })
            .map(|(id, _)| id.clone())
            .collect()
    }

    /// Remember that the server refused this session's follow stream — see
    /// [`Self::follow_refused`].
    pub fn mark_follow_refused(&self, session_id: &str) {
        self.follow_refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(session_id.to_string());
    }

    /// Whether this session's follow stream was refused by the live generation.
    pub fn is_follow_refused(&self, session_id: &str) -> bool {
        self.follow_refused
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains(session_id)
    }

    /// Whether the socket that publishes cursors and phases has proven
    /// unreachable.
    pub fn is_unreachable(&self) -> bool {
        self.unreachable.load(Ordering::SeqCst)
    }

    /// The log cut a history read may ask `session/page` for, opening the
    /// follow stream that publishes it if nobody has yet.
    ///
    /// Blocking, up to `budget`: the cursor arrives in the follow stream's
    /// opening frame, so a session nobody has followed cannot answer without one
    /// round trip. Returns `None` when the server does not answer in time — the
    /// caller then has no safe cut to ask for, and guessing one would either
    /// truncate the history (too low) or be refused outright (too high).
    ///
    /// Returns `None` *immediately* once the socket has proven unreachable: the
    /// budget only buys time for an answer that can actually come.
    pub fn cursor_for_history(
        &self,
        session_id: &str,
        budget: Duration,
        follow: impl Fn(&str),
    ) -> Option<u64> {
        if let Some(seq) = self.cursor_of(session_id) {
            return Some(seq);
        }
        // A cursor can only arrive on the socket. Once a handshake has actually
        // failed there is nothing left to wait for, and waiting anyway would
        // stall every read for the full budget for as long as the server is
        // unreachable. A socket that is merely still connecting is not this
        // case — that one is worth the wait, and is what a cold first read hits.
        if self.is_unreachable() {
            return None;
        }
        // Same reasoning, one session narrower: the server has already told this
        // generation it will not follow *this* session, so the stream that would
        // carry the cursor is never going to open. Waiting out the budget here
        // is the difference between a usage fold that costs milliseconds and one
        // that costs five seconds per refused session.
        if self.is_follow_refused(session_id) {
            return None;
        }
        follow(session_id);
        let deadline = std::time::Instant::now() + budget;
        while std::time::Instant::now() < deadline {
            if let Some(seq) = self.cursor_of(session_id) {
                return Some(seq);
            }
            // The refusal usually lands here, a few ms into the wait: the stream
            // we just opened is the one the server declines. Checking it inside
            // the loop is what makes even the *first* read of a refused session
            // cheap, instead of only the ones after it.
            if self.is_follow_refused(session_id) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        None
    }

    /// When this session's newest event arrived, by Fleet's clock.
    ///
    /// The overlay `scan_sessions` folds into the polled `last_activity_ms`:
    /// dsh's own `updatedAt` is a persistence timestamp, so mid-turn it names
    /// the moment the prompt went in rather than the moment anything last
    /// happened.
    pub fn last_event_at_ms(&self, session_id: &str) -> Option<u64> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|s| s.last_event_at_ms)
    }

    /// The newest log position this session's follow stream has reported.
    pub fn cursor_of(&self, session_id: &str) -> Option<u64> {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(session_id)
            .and_then(|s| s.cursor)
    }

    /// How many sessions the sockets have reported on.
    pub fn tracked(&self) -> usize {
        self.sessions
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// Fail every outstanding waiter. Used when the follower is torn down: a
    /// turn whose completion Fleet can no longer observe must not leave the
    /// caller (the auto-resume scheduler) holding its slot forever.
    fn abandon_all(&self) {
        let waiting: Vec<TurnEndCallback> = {
            let mut guard = self
                .waiters
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.drain().flat_map(|(_, cbs)| cbs).collect()
        };
        for cb in waiting {
            cb(false);
        }
    }
}

// ── The watcher ─────────────────────────────────────────────────────────────

/// A background follower of one `dsh web` instance's mux socket.
///
/// Bound to a single server instance — a port *and* its launch token. A
/// restarted server usually asks for its remembered port again but always mints
/// a fresh token, so the owner compares both ([`Self::follows`]) and drops this
/// watcher for a new one rather than reusing it with a dead cookie.
pub struct DshEventWatcher {
    port: u16,
    launch_token: String,
    live: SharedLive,
    stop: Arc<AtomicBool>,
    /// Asks the socket thread to open a `session/follow` for one session.
    ///
    /// Unbounded and lossy on purpose: a send that fails means the thread is
    /// gone, which the caller cannot fix and must not block on.
    follow_tx: mpsc::UnboundedSender<String>,
    /// Kept alive for as long as the watcher is: dropping it is what tells the
    /// bridge's worker to withdraw whatever it is still holding.
    _decisions: Arc<crate::dsh_decisions::DecisionBridge>,
}

/// Fire `session_id`'s registered handoff relay, if it has one — the dsh end of
/// what `fleet session idle` does for Claude and
/// [`crate::codex_launch::on_codex_turn_exit`] does for codex. Without it a dsh
/// agent could register a relay that nothing ever consumed (2026-10-29).
///
/// Every watcher on the machine sees the same `turn/end` (the desktop and a
/// `fleet serve` can both run one); the pending record is claimed atomically,
/// so only one of them spawns a successor.
fn relay_on_turn_end(session_id: &str) {
    match crate::handoff::consume_and_spawn(session_id) {
        Ok(Some(to)) => crate::log_debug(&format!(
            "dsh turn end: handoff relayed {session_id} -> {to}"
        )),
        Ok(None) => {}
        Err(e) => crate::log_debug(&format!(
            "dsh turn end: handoff relay failed for {session_id}: {e}"
        )),
    }
}

impl DshEventWatcher {
    /// Open the mux in a background thread and start folding frames.
    ///
    /// Returns immediately; the socket connects (and reconnects) on its own, so
    /// a server that is not answering yet costs nothing but a retry.
    pub fn start(port: u16, launch_token: &str) -> Self {
        let live: SharedLive = Arc::new(LiveView::default());
        live.set_turn_completed_hook(Arc::new(|session_id: &str| {
            // Off the socket thread: a relay spawns a session over the network.
            let sid = session_id.to_string();
            let _ = std::thread::Builder::new()
                .name("dsh-turn-relay".into())
                .spawn(move || relay_on_turn_end(&sid));
        }));
        let stop = Arc::new(AtomicBool::new(false));
        let decisions = Arc::new(crate::dsh_decisions::DecisionBridge::start(
            port,
            launch_token,
        ));
        let (follow_tx, follow_rx) = mpsc::unbounded_channel();

        let thread_states = live.clone();
        let thread_stop = stop.clone();
        let thread_decisions = decisions.clone();
        let token = launch_token.to_string();
        let spawned = std::thread::Builder::new()
            .name("dsh-events".into())
            .spawn(move || {
                // Built, and dropped, outside the runtime: a blocking client
                // panics when dropped inside one.
                let client = match DshClient::new(port, &token) {
                    Ok(client) => client,
                    Err(e) => {
                        crate::log_debug(&format!("dsh events: no session cookie: {e}"));
                        // This watcher will never open a socket, so it will
                        // never publish a cursor either. Said out loud in the
                        // live view, otherwise every history read would spend
                        // its whole budget waiting on a thread that has already
                        // given up.
                        thread_states.set_unreachable(true);
                        thread_stop.store(true, Ordering::SeqCst);
                        return;
                    }
                };
                let rt = match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(rt) => rt,
                    Err(e) => {
                        crate::log_debug(&format!("dsh events: no runtime: {e}"));
                        return;
                    }
                };
                rt.block_on(run_mux(
                    port,
                    &client,
                    thread_states,
                    thread_decisions,
                    thread_stop,
                    follow_rx,
                ));
            });
        if let Err(e) = spawned {
            crate::log_debug(&format!("dsh events: cannot spawn follower: {e}"));
            stop.store(true, Ordering::SeqCst);
        }

        Self {
            port,
            launch_token: launch_token.to_string(),
            live,
            stop,
            follow_tx,
            _decisions: decisions,
        }
    }

    /// The port this watcher follows.
    pub fn port(&self) -> u16 {
        self.port
    }

    /// Is this the watcher for the server at `port` with `launch_token`?
    pub fn follows(&self, port: u16, launch_token: &str) -> bool {
        self.port == port && self.launch_token == launch_token
    }

    /// Start following one session's log, if it is not already followed.
    ///
    /// 0.1.1 published every session's turn lifecycle on one global socket;
    /// 0.1.2 publishes it only per session, on a `session/follow` stream the
    /// client opens by address. So a phase Fleet wants to show has to be asked
    /// for — by the scan, for sessions the host reports running, and by the
    /// launch path, which needs `turn/end` for a session that may not have
    /// started running yet.
    pub fn follow(&self, session_id: &str) {
        let _ = self.follow_tx.send(session_id.to_string());
    }

    /// The phase to show for `session_id`, or `None` when the socket has
    /// nothing fresher than the poll.
    pub fn phase_of(&self, session_id: &str) -> Option<SessionStatus> {
        self.live.phase_of(session_id, now_ms())
    }

    /// When `session_id`'s newest event arrived. See
    /// [`LiveView::last_event_at_ms`].
    pub fn last_event_at_ms(&self, session_id: &str) -> Option<u64> {
        self.live.last_event_at_ms(session_id)
    }

    /// The log cut a history read may ask `session/page` for, opening the
    /// follow stream that publishes it if nobody has yet.
    ///
    /// Blocking, up to `budget`: the cursor arrives in the follow stream's
    /// opening frame, so a session Fleet has never followed cannot answer
    /// without one round trip. Returns `None` when the socket is down or the
    /// server does not answer in time — the caller then has no safe cut to ask
    /// for, and asking with a guess would either truncate the history (too low)
    /// or be refused outright (too high).
    pub fn cursor_for_history(&self, session_id: &str, budget: Duration) -> Option<u64> {
        self.live
            .cursor_for_history(session_id, budget, |sid| self.follow(sid))
    }

    /// Call `cb` when this session's next turn ends. See [`LiveView::on_turn_end`].
    ///
    /// Also opens the follow stream that will carry that `turn/end`: registering
    /// a waiter for a session nobody is following would wait forever.
    pub fn on_turn_end(&self, session_id: &str, cb: TurnEndCallback) {
        self.follow(session_id);
        self.live.on_turn_end(session_id, cb);
    }

    /// Receive every raw follow item of `session_id` until the handle drops.
    /// See [`LiveView::tap`]; opens the follow stream like [`Self::on_turn_end`].
    pub fn tap(&self, session_id: &str, tap: RawItemTap) -> TapHandle {
        self.follow(session_id);
        self.live.tap(session_id, tap)
    }

    /// How many sessions the socket has reported on. Diagnostics and tests.
    pub fn tracked(&self) -> usize {
        self.live.tracked()
    }

    /// See [`LiveView::sessions_in_turn`].
    pub fn sessions_in_turn(&self) -> Vec<String> {
        self.live.sessions_in_turn(now_ms())
    }
}

impl Drop for DshEventWatcher {
    fn drop(&mut self) {
        // The follower notices within one `READ_TICK` and closes the socket.
        // Not joined: the owner drops this on a rescan path that must not block
        // on a socket read, and a detached thread with a stop flag set exits on
        // its own within the tick.
        self.stop.store(true, Ordering::SeqCst);
        // Nothing will observe those turns any more, so no caller may be left
        // waiting on a completion that can never arrive.
        self.live.abandon_all();
    }
}

type DshWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Subagent children the roster has reported: child id → (parent id, mode).
fn subagent_parents() -> &'static Mutex<HashMap<String, (String, String)>> {
    static SLOT: std::sync::OnceLock<Mutex<HashMap<String, (String, String)>>> =
        std::sync::OnceLock::new();
    SLOT.get_or_init(|| Mutex::new(HashMap::new()))
}

/// Record that `child` is a subagent of `parent`, so its log reads go out
/// under the address dsh accepts for it — see [`session_address`].
///
/// `mode` is the roster descriptor's delegation mode; anything dsh's address
/// schema does not name (including a descriptor not written yet) becomes
/// `unknown`, which the host accepts for any child.
pub fn note_subagent(child: &str, parent: &str, mode: Option<&str>) {
    let mode = match mode {
        Some(m @ ("one-shot" | "continuable")) => m,
        _ => "unknown",
    };
    subagent_parents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .insert(child.to_string(), (parent.to_string(), mode.to_string()));
}

/// The `SessionAddress` a `session/follow` or `session/page` must name.
///
/// dsh 0.2 refuses a subagent child addressed as a plain session
/// (`session/agent-busy: subagent Sessions require their durable parent
/// address`); it wants `{kind:"subagent", parentSessionId, childSessionId,
/// mode}`. Every other session keeps the plain form.
pub fn session_address(session_id: &str) -> Value {
    let parents = subagent_parents()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match parents.get(session_id) {
        Some((parent, mode)) => serde_json::json!({
            "kind": "subagent",
            "parentSessionId": parent,
            "childSessionId": session_id,
            "mode": mode,
        }),
        None => serde_json::json!({ "kind": "session", "sessionId": session_id }),
    }
}

/// Build one `{"type":"open",…}` request for a logical stream.
///
/// The host validates these keys exactly — an extra or missing one is refused
/// before the endpoint is looked at — and `payload` carries the same
/// `{"args": …}` wrapper every unary call does.
fn open_frame(stream_id: &str, kind: &StreamKind) -> String {
    let (endpoint, args) = match kind {
        StreamKind::Events => ("$events", serde_json::json!({})),
        StreamKind::Follow(session_id) => (
            "session/follow",
            serde_json::json!({
                "request": {
                    "address": session_address(session_id),
                    // Only the snapshot's `cursor` is kept — its records are
                    // history `session/page` reads on demand — so ask for the
                    // smallest window dsh will build rather than one nobody
                    // reads. The cursor is the log's cut, not the window's, so
                    // shrinking this does not shorten the history a page read
                    // can then reach.
                    "maxMessages": 1
                }
            }),
        ),
    };
    serde_json::json!({
        "type": "open",
        "streamId": stream_id,
        "endpoint": endpoint,
        "payload": { "args": args },
    })
    .to_string()
}

/// Register one logical stream and render its `open` request.
fn open_stream(streams: &mut HashMap<String, StreamKind>, kind: StreamKind) -> String {
    let stream_id = uuid::Uuid::new_v4().to_string();
    let frame = open_frame(&stream_id, &kind);
    streams.insert(stream_id, kind);
    frame
}

/// Keep one mux socket connected for as long as the watcher lives.
///
/// Sessions asked for while the socket is down are remembered and re-opened on
/// the next generation: a logical stream does not survive its carrier, and the
/// launch path's `turn/end` waiter must not be lost to a server restart.
async fn run_mux(
    port: u16,
    client: &DshClient,
    states: SharedLive,
    decisions: Arc<crate::dsh_decisions::DecisionBridge>,
    stop: Arc<AtomicBool>,
    mut follow_rx: mpsc::UnboundedReceiver<String>,
) {
    let mut wanted: HashSet<String> = HashSet::new();
    while !stop.load(Ordering::SeqCst) {
        // Anything asked for while disconnected is picked up here rather than
        // dropped on the floor.
        while let Ok(session_id) = follow_rx.try_recv() {
            wanted.insert(session_id);
        }
        let cookie = client.cookie();
        match connect(port, &cookie).await {
            Ok(ws) => {
                states.set_unreachable(false);
                pump(ws, &states, &decisions, &stop, &mut follow_rx, &mut wanted).await;
            }
            Err(e) => {
                // Reads that need a cut from this socket can stop waiting for
                // one until a later attempt connects.
                states.set_unreachable(true);
                crate::log_debug(&format!("dsh events: {}", e.message));
                // Blocks this thread's runtime, which has nothing else to run
                // while the socket is down.
                if e.unauthorized {
                    if let Err(e) = client.renew_cookie(&cookie) {
                        crate::log_debug(&format!("dsh events: renew cookie: {e}"));
                    }
                }
            }
        }
        sleep_interruptible(RECONNECT_BACKOFF, &stop).await;
    }
}

struct ConnectError {
    /// The handshake was answered 401: the cookie, not the server, is at fault.
    unauthorized: bool,
    message: String,
}

impl From<String> for ConnectError {
    fn from(message: String) -> Self {
        Self {
            unauthorized: false,
            message,
        }
    }
}

async fn connect(port: u16, cookie: &str) -> Result<DshWs, ConnectError> {
    use tokio_tungstenite::tungstenite::{client::IntoClientRequest, Error as WsError};

    let url = format!("ws://127.0.0.1:{port}{REMOTE_MUX_PATH}");
    let mut request = url
        .as_str()
        .into_client_request()
        .map_err(|e| format!("mux request {url}: {e}"))?;
    // The mux sits behind the same browser-authentication gate as `/api`: an
    // unauthenticated handshake is answered 401 and never becomes a socket.
    let header = cookie
        .parse()
        .map_err(|e| format!("mux cookie header: {e}"))?;
    request
        .headers_mut()
        .insert(tokio_tungstenite::tungstenite::http::header::COOKIE, header);

    match tokio::time::timeout(CONNECT_TIMEOUT, tokio_tungstenite::connect_async(request)).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(ConnectError {
            unauthorized: matches!(&e, WsError::Http(r) if r.status().as_u16() == 401),
            message: format!("connect {url}: {e}"),
        }),
        Err(_) => Err(format!(
            "connect {url}: timed out after {}s",
            CONNECT_TIMEOUT.as_secs()
        )
        .into()),
    }
}

/// Read frames until the socket closes or the watcher is dropped.
async fn pump(
    ws: DshWs,
    states: &SharedLive,
    decisions: &Arc<crate::dsh_decisions::DecisionBridge>,
    stop: &Arc<AtomicBool>,
    follow_rx: &mut mpsc::UnboundedReceiver<String>,
    wanted: &mut HashSet<String>,
) {
    use futures::SinkExt;
    use tokio_tungstenite::tungstenite::Message;

    let (mut write, mut read) = ws.split();
    // Logical streams live and die with this physical socket, so the registry
    // is rebuilt per generation rather than carried across reconnects.
    let mut streams: HashMap<String, StreamKind> = HashMap::new();
    let hello = open_stream(&mut streams, StreamKind::Events);
    if let Err(e) = write.send(Message::Text(hello.into())).await {
        crate::log_debug(&format!("dsh events: open $events: {e}"));
        return;
    }
    for session_id in wanted.iter() {
        let frame = open_stream(&mut streams, StreamKind::Follow(session_id.clone()));
        if let Err(e) = write.send(Message::Text(frame.into())).await {
            crate::log_debug(&format!("dsh events: reopen follow: {e}"));
            return;
        }
    }

    while !stop.load(Ordering::SeqCst) {
        tokio::select! {
            biased;

            asked = follow_rx.recv() => {
                let Some(session_id) = asked else { return };
                if !wanted.insert(session_id.clone()) {
                    continue;
                }
                let frame = open_stream(&mut streams, StreamKind::Follow(session_id));
                if let Err(e) = write.send(Message::Text(frame.into())).await {
                    crate::log_debug(&format!("dsh events: open follow: {e}"));
                    return;
                }
            }

            // The timeout is the only reason this loop re-checks `stop` on an
            // idle socket: dsh publishes nothing between turns, so a bare
            // `next()` would park here until the next session ran.
            read = tokio::time::timeout(READ_TICK, read.next()) => {
                let message = match read {
                    Err(_) => continue,
                    Ok(None) => return,
                    Ok(Some(Err(e))) => {
                        crate::log_debug(&format!("dsh events: read: {e}"));
                        return;
                    }
                    Ok(Some(Ok(m))) => m,
                };
                match message {
                    Message::Text(text) => {
                        match parse_envelope(&text) {
                            MuxEnvelope::Item { stream_id, value } => {
                                let Some(kind) = streams.get(&stream_id) else { continue };
                                // Taps see the payload the decode below discards.
                                if let StreamKind::Follow(session_id) = kind {
                                    states.offer_raw(session_id, &value);
                                }
                                let frame = decode_item(kind, &value);
                                // Answerable frames go to the bridge's own
                                // thread: raising a card and answering it are
                                // blocking file + HTTP work, and this is a
                                // tokio worker.
                                if frame.is_decision() {
                                    decisions.offer(frame);
                                } else if let DshFrame::Ready { client_id } = frame {
                                    // Every waterfall answer is scoped to the
                                    // generation that delivered it, so the
                                    // bridge cannot answer before this arrives.
                                    decisions.set_client_id(client_id);
                                } else {
                                    // A session the host reports running gets
                                    // followed here, so its phases show up
                                    // without anyone having asked in advance —
                                    // the poll learns of a session at most one
                                    // tick later, and by then its first chunks
                                    // are gone.
                                    if let DshFrame::Status { session_id, running: true } = &frame {
                                        if wanted.insert(session_id.clone()) {
                                            let open = open_stream(
                                                &mut streams,
                                                StreamKind::Follow(session_id.clone()),
                                            );
                                            if let Err(e) =
                                                write.send(Message::Text(open.into())).await
                                            {
                                                crate::log_debug(&format!(
                                                    "dsh events: follow a running session: {e}"
                                                ));
                                                return;
                                            }
                                        }
                                    }
                                    states.apply(frame, now_ms());
                                }
                            }
                            MuxEnvelope::End { stream_id } => {
                                streams.remove(&stream_id);
                            }
                            MuxEnvelope::Error { stream_id, code, message } => {
                                if let Some(kind) = streams.remove(&stream_id) {
                                    crate::log_debug(&format!(
                                        "dsh events: stream {kind:?} failed: {code}: {message}"
                                    ));
                                    // A follow that failed is no longer wanted
                                    // under this generation's id; the next
                                    // reconnect reopens it from `wanted`.
                                    //
                                    // Until then, record it: a history read that
                                    // needs this session's cursor would otherwise
                                    // block for its whole budget waiting on a
                                    // stream the server has already declined to
                                    // open.
                                    if let StreamKind::Follow(session_id) = &kind {
                                        states.mark_follow_refused(session_id);
                                    }
                                }
                            }
                            MuxEnvelope::Ignored => {}
                        }
                    }
                    Message::Close(_) => return,
                    // Ping/Pong are answered by the stream itself; binary frames
                    // are not part of this protocol.
                    _ => {}
                }
            }
        }
    }
}

/// Sleep in `READ_TICK` slices so a dropped watcher does not wait out a full
/// backoff before its thread exits.
async fn sleep_interruptible(total: Duration, stop: &Arc<AtomicBool>) {
    let mut left = total;
    while left > Duration::ZERO && !stop.load(Ordering::SeqCst) {
        let slice = left.min(READ_TICK);
        tokio::time::sleep(slice).await;
        left -= slice;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// Verbatim `tool/call` frame captured off `events.mux`.
    /// Every frame in this block is verbatim from a live capture: a node `ws`
    /// client on `/api/remote.mux` against dsh 0.1.2-rc.1, driving one real turn
    /// and one real approval.
    fn item(stream_id: &str, value: Value) -> String {
        json!({ "type": "item", "streamId": stream_id, "value": value }).to_string()
    }

    fn follow(session_id: &str) -> StreamKind {
        StreamKind::Follow(session_id.to_string())
    }

    /// Decode one captured `item` the way the pump does: envelope first, then
    /// the value against the stream it arrived on.
    fn decode(kind: &StreamKind, value: Value) -> DshFrame {
        match parse_envelope(&item("s-1", value)) {
            MuxEnvelope::Item { value, .. } => decode_item(kind, &value),
            other => panic!("expected an item envelope, got {other:?}"),
        }
    }

    #[test]
    fn decodes_a_live_tool_call_frame() {
        let value = json!({
            "type": "event",
            "event": {
                "type": "tool/call",
                "seq": 389,
                "time": 1788723346552u64,
                "data": {
                    "turn": 1, "step": 1,
                    "callId": "call_00_Mxllh1ma05OXI5WLpwSy1032",
                    "name": "bash"
                }
            }
        });
        assert_eq!(
            decode(&follow("session-ef76dbb8"), value),
            DshFrame::Event {
                session_id: "session-ef76dbb8".into(),
                kind: "tool/call".into(),
                seq: 389,
                block_type: None,
                reason_kind: None,
            }
        );
    }

    /// A tap sees the raw item for its own session only, and stops seeing
    /// anything once its handle drops.
    #[test]
    fn taps_receive_raw_items_until_dropped() {
        let live: SharedLive = Arc::new(LiveView::default());
        let seen = Arc::new(Mutex::new(Vec::<Value>::new()));
        let sink = seen.clone();
        let handle = live.tap(
            "session-a",
            Arc::new(move |v: &Value| sink.lock().unwrap().push(v.clone())),
        );
        let item =
            json!({ "type": "event", "event": { "type": "turn/start", "seq": 1, "data": {} } });
        live.offer_raw("session-a", &item);
        live.offer_raw("session-b", &json!({ "type": "event" }));
        assert_eq!(seen.lock().unwrap().as_slice(), &[item.clone()]);
        drop(handle);
        live.offer_raw("session-a", &item);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert!(live.taps.lock().unwrap().is_empty());
    }

    /// Verbatim `turn/end` values: one that finished, one cut short by
    /// `session/cancel`. The nested `reason.kind` is the only thing telling the
    /// two apart, and it decides what `on_turn_end` reports.
    #[test]
    fn decodes_the_outcome_of_a_finished_turn() {
        let end = |reason: Value| {
            json!({
                "type": "event",
                "event": { "type": "turn/end", "seq": 48, "data": { "turn": 1, "reason": reason } }
            })
        };
        let completed = decode(&follow("session-a"), end(json!({ "kind": "completed" })));
        let aborted = decode(
            &follow("session-a"),
            end(json!({ "kind": "aborted", "reason": { "kind": "user" } })),
        );
        assert!(matches!(
            completed,
            DshFrame::Event { ref reason_kind, .. } if reason_kind.as_deref() == Some("completed")
        ));
        assert!(matches!(
            aborted,
            DshFrame::Event { ref reason_kind, .. } if reason_kind.as_deref() == Some("aborted")
        ));
    }

    /// The two streams speak different vocabularies and nothing in a value says
    /// which one it came from, so the same bytes must decode differently per
    /// stream. A follow item read as an `$events` item would be a silent
    /// mis-decode rather than an error.
    #[test]
    fn the_stream_identity_decides_how_a_value_reads() {
        let value = json!({ "type": "event", "event": { "type": "turn/start", "data": {} } });
        assert!(matches!(
            decode(&follow("session-a"), value.clone()),
            DshFrame::Event { .. }
        ));
        assert_eq!(decode(&StreamKind::Events, value), DshFrame::Ignored);
    }

    /// The opening item of `$events`. Its `clientId` is the only way to answer a
    /// waterfall, so losing it would take every decision card with it.
    #[test]
    fn decodes_the_opening_ready_frame() {
        let value = json!({
            "type": "ready",
            "clientId": "dd879fb9-23c1-4eb0-8b5e-1745d2ce4b51",
            "host": { "home": "/Users/hoveychen" }
        });
        assert_eq!(
            decode(&StreamKind::Events, value),
            DshFrame::Ready {
                client_id: "dd879fb9-23c1-4eb0-8b5e-1745d2ce4b51".into()
            }
        );
    }

    /// `api-session/status` is an `emit` with *positional* args, mirroring the
    /// Cordis listener signature the host forwards unchanged.
    #[test]
    fn decodes_the_host_running_bit() {
        for running in [true, false] {
            let value = json!({
                "type": "emit",
                "event": "api-session/status",
                "args": ["session-63035897-e9ff-45be-a076-89e50847b7a8", running]
            });
            assert_eq!(
                decode(&StreamKind::Events, value),
                DshFrame::Status {
                    session_id: "session-63035897-e9ff-45be-a076-89e50847b7a8".into(),
                    running,
                }
            );
        }
    }

    #[test]
    fn ignores_emits_fleet_does_not_act_on() {
        let value = json!({
            "type": "emit",
            "event": "api-session/error",
            "args": ["session-a", "boom"]
        });
        assert_eq!(decode(&StreamKind::Events, value), DshFrame::Ignored);
    }

    /// The emits dsh 0.2.1's session controller sends when its list changes
    /// (`dsh-api-session-controller`, `ctx.emit("api-session/added" | "removed"
    /// | "activity", …)`) are what lets the roster cache live long.
    #[test]
    fn decodes_roster_change_emits() {
        for (event, args) in [
            ("api-session/added", json!([{ "sessionId": "session-a" }])),
            ("api-session/removed", json!(["session-a"])),
            ("api-session/activity", json!(["session-a", 1788723263490u64])),
        ] {
            let value = json!({ "type": "emit", "event": event, "args": args });
            assert_eq!(
                decode(&StreamKind::Events, value),
                DshFrame::RosterChanged,
                "{event}"
            );
        }
    }

    /// Verbatim `approval/request` waterfall, captured while a
    /// `workspace-write` session tried to touch a file outside its workspace.
    #[test]
    fn decodes_a_live_approval_request() {
        let value = json!({
            "type": "waterfall",
            "event": "approval/request",
            "eventId": "04eccea2-3c00-416e-955c-2f0a802a5a62",
            "agentId": "session-0304f53d-19db-4e4f-b240-ff4961c16e2d",
            "request": {
                "toolName": "bash",
                "callId": "call_00_7ENJ63IKfC3CFTIrrETU9309",
                "reason": "escalate sandbox to danger-full-access: writes outside the workspace"
            }
        });
        match decode(&StreamKind::Events, value) {
            DshFrame::ApprovalRequested {
                event_id,
                session_id,
                tool_name,
                call_id,
                reason,
            } => {
                assert_eq!(event_id, "04eccea2-3c00-416e-955c-2f0a802a5a62");
                assert_eq!(session_id, "session-0304f53d-19db-4e4f-b240-ff4961c16e2d");
                assert_eq!(tool_name, "bash");
                assert_eq!(call_id.as_deref(), Some("call_00_7ENJ63IKfC3CFTIrrETU9309"));
                assert!(reason.unwrap().contains("danger-full-access"));
            }
            other => panic!("expected ApprovalRequested, got {other:?}"),
        }
    }

    /// The session's follow stream carries a durable `approval/asked` event at
    /// the same moment as the waterfall. It has no event id of its own, so
    /// answering it is impossible — it must not be mistaken for the request.
    #[test]
    fn the_durable_approval_audit_event_is_not_the_answerable_frame() {
        let value = json!({
            "type": "event",
            "event": {
                "type": "approval/asked",
                "seq": 40,
                "data": { "id": "ap-1", "toolName": "bash", "reason": "why" }
            }
        });
        assert!(matches!(
            decode(&follow("session-a"), value),
            DshFrame::Event { ref kind, .. } if kind == "approval/asked"
        ));
    }

    /// A waterfall with no event id cannot be answered, and a card nobody can
    /// answer would park the turn behind a permanently refused button.
    #[test]
    fn an_unanswerable_approval_is_dropped() {
        let value = json!({
            "type": "waterfall",
            "event": "approval/request",
            "agentId": "session-a",
            "request": { "toolName": "bash" }
        });
        assert_eq!(decode(&StreamKind::Events, value), DshFrame::Ignored);
    }

    #[test]
    fn decodes_a_withdrawn_waterfall() {
        let value = json!({ "type": "cancel", "eventId": "04eccea2-3c00-416e-955c-2f0a802a5a62" });
        assert_eq!(
            decode(&StreamKind::Events, value),
            DshFrame::Withdrawn {
                event_id: "04eccea2-3c00-416e-955c-2f0a802a5a62".into()
            }
        );
    }

    #[test]
    fn decodes_a_question_request() {
        let value = json!({
            "type": "waterfall",
            "event": "user-questions/request",
            "eventId": "q-event-1",
            "agentId": "session-a",
            "request": {
                "questions": [{
                    "id": "pick",
                    "question": "Which database?",
                    "header": "Database",
                    "options": [{ "label": "Postgres" }, { "label": "SQLite" }]
                }]
            }
        });
        match decode(&StreamKind::Events, value) {
            DshFrame::QuestionRequested {
                event_id,
                session_id,
                questions,
            } => {
                assert_eq!(event_id, "q-event-1");
                assert_eq!(session_id, "session-a");
                assert_eq!(questions.len(), 1);
                assert_eq!(questions[0].id, "pick");
                assert_eq!(questions[0].options.len(), 2);
            }
            other => panic!("expected QuestionRequested, got {other:?}"),
        }
    }

    /// The opening snapshot's records are history `session/page` reads; folding
    /// them would replay a finished turn through the phase machine and light up
    /// a session idle for minutes. Its `cursor` is the one thing kept — it is
    /// the only legitimate `throughSeq` for that page read.
    #[test]
    fn the_follow_snapshot_yields_its_cursor_and_nothing_else() {
        let value = json!({
            "type": "snapshot",
            "header": { "version": 0, "id": "session-a", "cwd": "/tmp" },
            "cursor": 2,
            "records": [{ "type": "event", "event": { "type": "turn/end", "seq": 1, "data": {} } }],
            "hasMore": false,
            "projections": { "asOfSeq": 2, "values": {} }
        });
        assert_eq!(
            decode(&follow("session-a"), value),
            DshFrame::Cursor {
                session_id: "session-a".into(),
                seq: 2,
            }
        );
    }

    /// The envelope layer: three terminal shapes, each naming its stream.
    #[test]
    fn decodes_every_envelope_shape() {
        assert_eq!(
            parse_envelope(r#"{"type":"end","streamId":"s-1"}"#),
            MuxEnvelope::End {
                stream_id: "s-1".into()
            }
        );
        assert_eq!(
            parse_envelope(
                r#"{"type":"error","streamId":"s-1","error":{"code":"gateway/cancelled","message":"gone","details":{}}}"#
            ),
            MuxEnvelope::Error {
                stream_id: "s-1".into(),
                code: "gateway/cancelled".into(),
                message: "gone".into(),
            }
        );
        // An item may arrive without a value at all.
        assert_eq!(
            parse_envelope(r#"{"type":"item","streamId":"s-1"}"#),
            MuxEnvelope::Item {
                stream_id: "s-1".into(),
                value: Value::Null,
            }
        );
    }

    #[test]
    fn ignores_malformed_and_stream_less_envelopes() {
        for text in [
            "",
            "not json",
            r#"{"type":"item"}"#,
            r#"{"streamId":"s-1"}"#,
            r#"{"type":"open","streamId":"s-1","endpoint":"$events","payload":{}}"#,
        ] {
            assert_eq!(parse_envelope(text), MuxEnvelope::Ignored, "text {text:?}");
        }
    }

    /// The `open` request the pump sends. The host validates these keys exactly
    /// — one extra or missing key is refused before the endpoint is looked at.
    #[test]
    fn opens_each_stream_with_the_shape_the_gateway_validates() {
        let events: Value = serde_json::from_str(&open_frame("s-1", &StreamKind::Events)).unwrap();
        assert_eq!(events["type"], "open");
        assert_eq!(events["streamId"], "s-1");
        assert_eq!(events["endpoint"], "$events");
        assert_eq!(events["payload"], json!({ "args": {} }));
        assert_eq!(events.as_object().unwrap().len(), 4);

        let follow: Value = serde_json::from_str(&open_frame("s-2", &follow("session-a"))).unwrap();
        assert_eq!(follow["endpoint"], "session/follow");
        assert_eq!(
            follow["payload"]["args"]["request"]["address"],
            json!({ "kind": "session", "sessionId": "session-a" })
        );
    }

    #[test]
    fn a_noted_subagent_is_followed_under_its_parent_address() {
        note_subagent("child-addr-test", "parent-addr-test", Some("continuable"));
        let frame: Value =
            serde_json::from_str(&open_frame("s-3", &follow("child-addr-test"))).unwrap();
        assert_eq!(
            frame["payload"]["args"]["request"]["address"],
            json!({
                "kind": "subagent",
                "parentSessionId": "parent-addr-test",
                "childSessionId": "child-addr-test",
                "mode": "continuable",
            })
        );
    }

    #[test]
    fn an_unrecognised_subagent_mode_is_sent_as_unknown() {
        note_subagent("child-mode-test", "parent-mode-test", Some("forked"));
        assert_eq!(session_address("child-mode-test")["mode"], "unknown");
        note_subagent("child-mode-test-2", "parent-mode-test", None);
        assert_eq!(session_address("child-mode-test-2")["mode"], "unknown");
    }

    #[test]
    fn only_the_answerable_frames_route_to_the_bridge() {
        assert!(DshFrame::Withdrawn {
            event_id: "e".into()
        }
        .is_decision());
        assert!(!event("session-a", "tool/call").is_decision());
        assert!(!DshFrame::Ready {
            client_id: "c".into()
        }
        .is_decision());
        assert!(!DshFrame::Status {
            session_id: "session-a".into(),
            running: true
        }
        .is_decision());
        assert!(!DshFrame::Ignored.is_decision());
    }

    #[test]
    fn resolves_the_block_type_of_every_observed_chunk_shape() {
        let cases = [
            (
                json!({"type":"block-start","index":0,"blockType":"tool-call"}),
                Some("tool-call"),
            ),
            (
                json!({"type":"block-start","index":0,"blockType":"text"}),
                Some("text"),
            ),
            (
                json!({"type":"text-delta","index":0,"text":"hi"}),
                Some("text"),
            ),
            (
                json!({"type":"tool-call-delta","index":0,"name":"bash"}),
                Some("tool-call"),
            ),
            (
                json!({"type":"block-end","index":0,"block":{"type":"tool-call"}}),
                Some("tool-call"),
            ),
            (json!({"type":"usage","usage":{"outputTokens":84}}), None),
            (
                json!({"type":"finish","reason":{"kind":"tool-calls"}}),
                None,
            ),
        ];
        for (chunk, want) in cases {
            assert_eq!(chunk_block_type(&chunk).as_deref(), want, "chunk {chunk}");
        }
    }

    #[test]
    fn maps_the_turn_lifecycle_onto_fleet_phases() {
        assert_eq!(
            phase_of("turn/start", None),
            Some(SessionStatus::Processing)
        );
        assert_eq!(
            phase_of("step/start", None),
            Some(SessionStatus::Processing)
        );
        assert_eq!(phase_of("tool/call", None), Some(SessionStatus::Executing));
        assert_eq!(
            phase_of("tool/result", None),
            Some(SessionStatus::Processing)
        );
        assert_eq!(
            phase_of("turn/end", None),
            Some(SessionStatus::WaitingInput)
        );
        assert_eq!(
            phase_of("assistant/chunk", Some("text")),
            Some(SessionStatus::Streaming)
        );
        assert_eq!(
            phase_of("assistant/chunk", Some("reasoning")),
            Some(SessionStatus::Thinking)
        );
        assert_eq!(
            phase_of("assistant/chunk", Some("tool-call")),
            Some(SessionStatus::Executing)
        );
    }

    /// A `usage` chunk arrives between a tool call and its result; letting it
    /// reset the phase would flicker the row back to "no idea".
    #[test]
    fn bookkeeping_events_leave_the_phase_alone() {
        assert_eq!(phase_of("assistant/chunk", None), None);
        assert_eq!(phase_of("session/title", None), None);
        assert_eq!(phase_of("agent/inbox/spliced", None), None);
    }

    /// The card's "last activity" is a wall clock, and most of a turn's events
    /// say nothing about the phase (`assistant/chunk` with no block type,
    /// `session/title`, usage bookkeeping — see
    /// `bookkeeping_events_leave_the_phase_alone`). So the activity clock has to
    /// be bumped by *every* event, not just the phase-carrying ones, or a long
    /// stretch of bookkeeping would read as an idle session.
    #[test]
    fn every_event_bumps_the_activity_clock() {
        let live = LiveView::default();
        live.apply(event("session-a", "session/title"), 5_000);
        assert_eq!(live.last_event_at_ms("session-a"), Some(5_000));

        // A later event moves it forward…
        live.apply(event("session-a", "tool/call"), 9_000);
        assert_eq!(live.last_event_at_ms("session-a"), Some(9_000));

        // …and a frame replayed out of order after a reconnect must not pull it
        // back, the same way `cursor` never regresses.
        live.apply(event("session-a", "step/start"), 7_000);
        assert_eq!(live.last_event_at_ms("session-a"), Some(9_000));
    }

    /// A session the sockets have never reported an event for has no activity
    /// clock of its own, so the poll's `updatedAt` must stand alone.
    #[test]
    fn an_unseen_session_has_no_activity_clock() {
        let live = LiveView::default();
        assert_eq!(live.last_event_at_ms("session-a"), None);
    }

    fn event(sid: &str, kind: &str) -> DshFrame {
        DshFrame::Event {
            session_id: sid.into(),
            kind: kind.into(),
            seq: 0,
            block_type: None,
            reason_kind: None,
        }
    }

    fn turn_end(sid: &str, reason: &str) -> DshFrame {
        DshFrame::Event {
            session_id: sid.into(),
            kind: "turn/end".into(),
            seq: 0,
            block_type: None,
            reason_kind: Some(reason.into()),
        }
    }

    #[test]
    fn folds_a_whole_turn_into_the_live_view() {
        let live = LiveView::default();
        let sid = "session-a";
        live.apply(
            DshFrame::Status {
                session_id: sid.into(),
                running: true,
            },
            1_000,
        );
        for (kind, at) in [
            ("turn/start", 1_001u64),
            ("step/start", 1_002),
            ("tool/call", 1_003),
        ] {
            live.apply(event(sid, kind), at);
        }
        assert_eq!(live.phase_of(sid, 1_004), Some(SessionStatus::Executing));
        assert_eq!(live.tracked(), 1);
    }

    /// A turn parked on `ask_user_question` emits nothing while it waits, and
    /// it is exactly the turn a wedge restart must not kill.
    #[test]
    fn sessions_in_turn_covers_a_quiet_open_turn_and_drops_finished_or_stale_ones() {
        let live = LiveView::default();
        live.apply(event("asking", "turn/start"), 1_000);
        live.apply(event("asking", "tool/call"), 1_001);
        live.apply(event("done", "turn/start"), 1_000);
        live.apply(turn_end("done", "completed"), 1_002);
        live.apply(event("lost-end", "tool/call"), 1_000);

        // Ten quiet minutes later the open turns still count.
        let later = 1_001 + 10 * 60 * 1000;
        let mut busy = live.sessions_in_turn(later);
        busy.sort();
        assert_eq!(busy, vec!["asking".to_string(), "lost-end".to_string()]);

        // Past the quiet window an open phase no longer blocks anything.
        assert!(live.sessions_in_turn(1_001 + IN_TURN_QUIET_MS + 1).is_empty());
    }

    /// dsh runs turns inside the shared server, so `turn/end` is the only
    /// completion signal Fleet's spawn/resume contract can hang `on_exit` on.
    #[test]
    fn a_finished_turn_settles_its_waiters_with_success() {
        let live = LiveView::default();
        let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
        for _ in 0..2 {
            let sink = seen.clone();
            live.on_turn_end(
                "session-a",
                Box::new(move |ok| sink.lock().unwrap().push(ok)),
            );
        }
        // Another session's turn ending must not settle ours.
        live.apply(turn_end("session-b", "completed"), 1_000);
        assert!(seen.lock().unwrap().is_empty());

        live.apply(turn_end("session-a", "completed"), 1_001);
        assert_eq!(*seen.lock().unwrap(), vec![true, true]);

        // Waiters fire exactly once: a second turn on the same session must not
        // re-settle callers who already got their answer.
        live.apply(turn_end("session-a", "completed"), 1_002);
        assert_eq!(seen.lock().unwrap().len(), 2);
    }

    /// The completed-turn hook is what fires a dsh session's handoff relay, so
    /// it must see live completions only: not aborts, and not a `turn/end` a
    /// reconnect replays, which could relay a session in the middle of its
    /// next turn.
    #[test]
    fn the_turn_completed_hook_sees_only_fresh_completions() {
        let live = LiveView::default();
        let seen = Arc::new(Mutex::new(Vec::<String>::new()));
        let sink = seen.clone();
        live.set_turn_completed_hook(Arc::new(move |sid: &str| {
            sink.lock().unwrap().push(sid.to_string())
        }));
        let at = |sid: &str, reason: &str, seq: u64| DshFrame::Event {
            session_id: sid.into(),
            kind: "turn/end".into(),
            seq,
            block_type: None,
            reason_kind: Some(reason.into()),
        };

        live.apply(at("session-a", "completed", 10), 1_000);
        live.apply(at("session-b", "aborted", 10), 1_001);
        // Replay of the turn already folded, then of an older one.
        live.apply(at("session-a", "completed", 10), 1_002);
        live.apply(at("session-a", "completed", 4), 1_003);
        // The session's next turn.
        live.apply(at("session-a", "completed", 25), 1_004);

        assert_eq!(*seen.lock().unwrap(), vec!["session-a", "session-a"]);
    }

    /// A cancelled turn is not a successful one — reporting it as success would
    /// let the auto-resume scheduler record a win it never had.
    #[test]
    fn an_aborted_turn_settles_its_waiters_with_failure() {
        let live = LiveView::default();
        let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
        let sink = seen.clone();
        live.on_turn_end(
            "session-a",
            Box::new(move |ok| sink.lock().unwrap().push(ok)),
        );
        live.apply(turn_end("session-a", "aborted"), 1_000);
        assert_eq!(*seen.lock().unwrap(), vec![false]);
    }

    /// Tearing the follower down abandons what it can no longer observe, so a
    /// caller waiting on a turn is never left holding its slot forever.
    #[test]
    fn dropping_the_view_fails_outstanding_waiters() {
        let live = LiveView::default();
        let seen = Arc::new(Mutex::new(Vec::<bool>::new()));
        let sink = seen.clone();
        live.on_turn_end(
            "session-a",
            Box::new(move |ok| sink.lock().unwrap().push(ok)),
        );
        live.abandon_all();
        assert_eq!(*seen.lock().unwrap(), vec![false]);
    }

    /// A running session's phase never expires — the turn is still in flight
    /// however long the tool takes.
    #[test]
    fn a_running_session_keeps_its_phase_past_the_ttl() {
        let live = LiveSession {
            running: true,
            phase: SessionStatus::Executing,
            phase_at_ms: 1_000,
            last_event_at_ms: Some(1_000),
            cursor: None,
        };
        assert_eq!(
            live.effective_phase(1_000 + LIVE_STATUS_TTL_MS * 10),
            Some(SessionStatus::Executing)
        );
    }

    /// A stopped session's last phase survives the TTL and then yields to the
    /// polled status, so an hour-old session does not read as "WaitingInput".
    #[test]
    fn a_stopped_session_expires_after_the_ttl() {
        let live = LiveSession {
            running: false,
            phase: SessionStatus::WaitingInput,
            phase_at_ms: 1_000,
            last_event_at_ms: Some(1_000),
            cursor: None,
        };
        assert_eq!(
            live.effective_phase(1_000 + LIVE_STATUS_TTL_MS),
            Some(SessionStatus::WaitingInput)
        );
        assert_eq!(live.effective_phase(1_000 + LIVE_STATUS_TTL_MS + 1), None);
    }

    /// A session the host has merely announced carries no phase, so the polled
    /// status must stand rather than being overwritten with the default.
    #[test]
    fn a_status_only_session_overlays_nothing() {
        let live = LiveView::default();
        live.apply(
            DshFrame::Status {
                session_id: "session-a".into(),
                running: false,
            },
            1_000,
        );
        assert_eq!(live.phase_of("session-a", 1_000), None);
        assert_eq!(live.tracked(), 1, "it is tracked, it just has no phase");
    }

    /// A history read must not pay the full cursor budget once the socket that
    /// would publish the cursor has proven unreachable. The follow stream is the
    /// only source of a `session/page` cut, so the read cannot succeed — waiting
    /// 5s to discover that turns every transcript open into a five-second stall,
    /// once per read, for as long as the server is away.
    #[test]
    fn an_unreachable_socket_fails_a_history_read_immediately() {
        use std::sync::atomic::AtomicUsize;

        let live = LiveView::default();
        live.set_unreachable(true);
        let asked = AtomicUsize::new(0);
        let started = std::time::Instant::now();
        let got = live.cursor_for_history("session-a", Duration::from_secs(5), |_| {
            asked.fetch_add(1, Ordering::SeqCst);
        });

        assert_eq!(got, None, "an unreachable socket has no cursor to give");
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "must not ask a dead socket to open a stream"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "must not burn the budget waiting on a socket that is down: {:?}",
            started.elapsed()
        );
    }

    /// Narrower than the case above and far more common in practice: the socket
    /// is healthy, but the server refused *this session's* follow stream (dsh
    /// answers `session/agent-busy` for a subagent session addressed under its
    /// own id). Nothing will ever arrive on that stream, so a read must fail at
    /// once — four such sessions were costing 20s of every dsh usage fold.
    #[test]
    fn a_refused_follow_fails_a_history_read_immediately() {
        use std::sync::atomic::AtomicUsize;

        let live = LiveView::default();
        live.mark_follow_refused("session-a");
        let asked = AtomicUsize::new(0);
        let started = std::time::Instant::now();
        let got = live.cursor_for_history("session-a", Duration::from_secs(5), |_| {
            asked.fetch_add(1, Ordering::SeqCst);
        });

        assert_eq!(got, None, "a refused follow has no cursor to give");
        assert_eq!(
            asked.load(Ordering::SeqCst),
            0,
            "must not re-ask for a stream the server already declined"
        );
        assert!(
            started.elapsed() < Duration::from_millis(500),
            "must not burn the budget on a refused follow: {:?}",
            started.elapsed()
        );

        // A refusal belongs to one socket generation: reconnecting clears it, so
        // a session that becomes addressable is retried rather than written off.
        live.set_unreachable(false);
        assert!(!live.is_follow_refused("session-a"));
    }

    /// The same read on a socket that is merely still connecting *does* wait and
    /// does open the stream — that is what makes the first read of a
    /// never-followed session work at all, including at cold start.
    #[test]
    fn a_socket_that_is_still_coming_up_asks_for_the_stream_and_waits() {
        use std::sync::atomic::AtomicUsize;

        let live = LiveView::default();
        let asked = AtomicUsize::new(0);
        let got = live.cursor_for_history("session-a", Duration::from_millis(120), |_| {
            asked.fetch_add(1, Ordering::SeqCst);
        });

        assert_eq!(got, None, "nothing published a cursor within the budget");
        assert_eq!(asked.load(Ordering::SeqCst), 1, "the stream must be opened");
    }

    /// The cursor a history read asks for must never run ahead of what the
    /// server has published — `session/page` refuses a `throughSeq` past the
    /// real cut — and must never run backwards either, or a later read would
    /// silently truncate the history it just walked.
    #[test]
    fn the_cursor_advances_with_the_log_and_never_retreats() {
        let live = LiveView::default();
        assert_eq!(live.cursor_of("session-a"), None);

        live.apply(
            DshFrame::Cursor {
                session_id: "session-a".into(),
                seq: 48,
            },
            1_000,
        );
        assert_eq!(live.cursor_of("session-a"), Some(48));

        live.apply(
            DshFrame::Event {
                session_id: "session-a".into(),
                kind: "turn/start".into(),
                seq: 49,
                block_type: None,
                reason_kind: None,
            },
            1_000,
        );
        assert_eq!(live.cursor_of("session-a"), Some(49));

        // A late frame from an older cut (a reconnect replays the snapshot)
        // must not pull the cursor back.
        live.apply(
            DshFrame::Cursor {
                session_id: "session-a".into(),
                seq: 12,
            },
            1_000,
        );
        assert_eq!(live.cursor_of("session-a"), Some(49));
    }

    #[test]
    fn ignored_frames_do_not_create_entries() {
        let live = LiveView::default();
        live.apply(DshFrame::Ignored, 1_000);
        assert_eq!(live.tracked(), 0);
    }

    /// A 401 handshake is what makes the mux loop renew its cookie; a server
    /// that is merely down must not trigger a login.
    #[tokio::test]
    async fn only_a_401_handshake_counts_as_unauthorized() {
        let server = tiny_http::Server::http("127.0.0.1:0").unwrap();
        let port = server.server_addr().to_ip().unwrap().port();
        let gate = std::thread::spawn(move || {
            let request = server.recv().unwrap();
            let _ = request.respond(tiny_http::Response::empty(401));
        });
        let refused = connect(port, "a=1").await.err().expect("401");
        assert!(refused.unauthorized, "{}", refused.message);
        gate.join().unwrap();
        let down = connect(1, "a=1").await.err().expect("refused");
        assert!(!down.unauthorized);
    }
}
