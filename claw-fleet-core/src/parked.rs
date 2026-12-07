//! Parked decision cards — what happens when a Decision Card times out.
//!
//! Before this module, a card that nobody answered within `wait_seconds` was
//! simply destroyed: the producer (`fleet mcp` for `fleet__ask` /
//! `fleet__render_a2ui`, the `fleet elicitation` / `fleet plan-approval` hook
//! CLIs) deleted its request file — so the card vanished from the desktop and
//! the phone — and handed the agent an error / a `deny`. The agent, still mid
//! turn, would then do the one thing nobody wanted: retry the question through
//! another channel, or press on with the work *without* the answer it had just
//! declared it needed.
//!
//! For sessions Fleet launched itself, both halves of that are now avoidable,
//! because Fleet owns the process:
//!
//! * **The question survives.** On timeout the producer moves the request into
//!   `~/.fleet/parked/<id>.json` instead of deleting it. The card keeps showing
//!   up in `list_pending_decisions` (flagged `parked`), so it is still sitting
//!   there when the user comes back — hours later, across an app restart.
//! * **The turn stops.** Fleet SIGINTs the session's `claude` process. For a
//!   headless `-p` CLI — which is exactly what
//!   [`crate::session_launch::spawn_new_session`] spawns — that aborts the
//!   in-flight tool call, writes `[Request interrupted by user for tool use]`
//!   into the transcript and exits 0 (see [`crate::session::interrupt_pid_impl`]
//!   for the empirics). No reliance on the agent choosing to behave.
//! * **The answer is delivered later.** When the user finally resolves the card,
//!   [`answer`] spawns `claude --resume <id> -p "<question + answer>"`, so the
//!   agent picks the conversation back up holding the reply it was waiting for.
//!
//! Sessions Fleet did *not* launch keep the old behaviour (delete + error):
//! an interactive CLI attached to a pty reads SIGINT as "quit" and abandons its
//! tool child, and resuming it out from under the user's terminal would fork the
//! conversation. [`parkable_workspace`] is the gate.

use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Which Decision Card channel a parked card came from. Decides how [`answer`]
/// renders the resume prompt, and which pending-list the card rejoins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ParkedKind {
    FleetAsk,
    Elicitation,
    A2uiRender,
    PlanApproval,
}

/// A timed-out card, preserved verbatim so it can be re-rendered and answered
/// long after the process that asked the question is gone.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParkedCard {
    pub id: String,
    pub kind: ParkedKind,
    pub session_id: String,
    /// The session's launch directory (from its transcript), which is where the
    /// `claude --resume` must run. Captured at park time because the transcript
    /// lookup needs a live `~/.claude/projects` and we want [`answer`] to be a
    /// pure replay of what we already resolved.
    pub workspace_path: String,
    pub parked_at: String,
    /// `--model` spec the session was running, so the resume continues on the
    /// same model instead of falling through to whatever the CLI defaults to.
    /// `None` (including on cards parked before this field existed) means "let
    /// the CLI pick", which is the old behaviour.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Reasoning effort the session was running; same rationale as `model`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    /// The card had stepped aside for a message (see [`crate::ask_preempt`]) and
    /// its turn then ended on its own, so the resume must not claim a timeout
    /// interrupted it. Set by the orphan recovery via [`mark_stepped_aside`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stepped_aside: bool,
    /// The card did not time out: the dsh server running its turn went away
    /// (crash, restart) and took the turn with it. Set by [`mark_server_lost`].
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub server_lost: bool,
    /// The original request payload (`FleetAskRequest`, `ElicitationRequest`,
    /// `A2uiRenderRequest` or `PlanApprovalRequest`), verbatim.
    pub request: Value,
}

/// Handed to the agent the moment its card is parked. The SIGINT is what
/// actually stops the turn, but it lands a beat later — this text is what the
/// agent reads first, and it must not leave "retry" or "carry on" open.
pub const STOP_NOTICE: &str = "\
决策卡等待超时，问题已被挂起在 Fleet 里等老板回复——它没有丢失，仍然显示在桌面端和手机上。

本轮到此为止。不要重试这个工具，不要改用别的方式重新提问，也不要在没有答复的情况下自行继续执行。\
请立刻结束本轮，不要再调用任何工具。老板回复后 Fleet 会自动 resume 这个会话，并把回复原样交给你，你再从这里继续。";

// ── Store ────────────────────────────────────────────────────────────────────

fn parked_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("parked"))
}

fn card_path(id: &str) -> Option<PathBuf> {
    parked_dir().map(|d| d.join(format!("{id}.json")))
}

/// The workspace a card for `session_id` could be resumed in — `Some` only when
/// Fleet launched the session itself (its transcript carries a Fleet
/// entrypoint) *and* that transcript tells us where it was launched.
///
/// This is the single gate for the whole feature: a `None` here means the
/// producer falls back to the historical delete-and-error path.
pub fn parkable_workspace(session_id: &str) -> Option<String> {
    if session_id.trim().is_empty() {
        return None;
    }
    // Claude sessions: ownership + cwd from the `~/.claude` transcript.
    let entrypoint = crate::session::session_entrypoint(session_id);
    if crate::session_launch::is_fleet_owned_entrypoint(entrypoint.as_deref()) {
        return crate::session::resolve_session_cwd(session_id);
    }
    // Codex sessions: the identity lives in the rollout (`session_meta`), not a
    // Claude transcript, so the lookup above returns `None` for every Codex
    // thread. Fall back to the Codex-native lookup, which returns the workspace
    // only when the rollout is Fleet-owned (`originator == "fleet"`).
    crate::codex_source::codex_fleet_owned_cwd(session_id)
        // agy sessions: Fleet's own run records are the ownership record.
        .or_else(|| crate::agy_source::fleet_owned_cwd(session_id))
}

/// A dsh session's workspace, when Fleet launched it. dsh keeps no transcript
/// Fleet can read for ownership; the launch spec Fleet wrote at spawn time is
/// the record.
///
/// Deliberately not part of [`parkable_workspace`]: that gate's callers pair it
/// with [`session_alive`], which has no pid to find for a dsh session (its turns
/// run inside the shared `dsh web`), so every live dsh card would look orphaned.
/// dsh parks only from `dsh_decisions`, when the server under the turn is gone.
pub(crate) fn dsh_fleet_owned_cwd(session_id: &str) -> Option<String> {
    crate::launch_spec::get(session_id)
        .filter(|s| s.source.as_deref() == Some("dsh"))
        .and_then(|s| s.workspace)
        .filter(|w| !w.trim().is_empty())
}

/// Move a timed-out request into the parked store. `request` is the channel's
/// own request struct; it is stored (near-)verbatim and handed back to the
/// desktop and the phone as an ordinary pending card.
///
/// The one mutation is `parked: true`, stamped into the stored payload here — at
/// the single point where a request becomes parked — so no listing, relay or
/// event-emit path downstream has to remember to set it.
pub fn park(
    id: &str,
    kind: ParkedKind,
    session_id: &str,
    workspace_path: &str,
    request: &impl Serialize,
) -> Result<ParkedCard, String> {
    park_with(id, kind, session_id, workspace_path, request, None, None)
}

/// [`park`] plus the launch flags the resumed session must come back on.
///
/// Split out because only the *producer* can supply them: `model` is resolved
/// from the transcript and `effort` is read from `CLAUDE_EFFORT`, which only
/// exists in the environment of a process running inside the session — the
/// `fleet mcp` child and the hook CLIs, not the desktop.
#[allow(clippy::too_many_arguments)]
pub fn park_with(
    id: &str,
    kind: ParkedKind,
    session_id: &str,
    workspace_path: &str,
    request: &impl Serialize,
    model: Option<&str>,
    effort: Option<&str>,
) -> Result<ParkedCard, String> {
    let dir = parked_dir().ok_or("cannot determine home dir")?;
    fs::create_dir_all(&dir).map_err(|e| format!("create parked dir: {e}"))?;
    let mut payload =
        serde_json::to_value(request).map_err(|e| format!("serialize request: {e}"))?;
    if let Some(obj) = payload.as_object_mut() {
        obj.insert("parked".into(), Value::Bool(true));
    }
    let card = ParkedCard {
        id: id.to_string(),
        kind,
        session_id: session_id.to_string(),
        workspace_path: workspace_path.to_string(),
        parked_at: chrono::Utc::now().to_rfc3339(),
        model: model.map(str::to_string),
        effort: effort.map(str::to_string),
        stepped_aside: false,
        server_lost: false,
        request: payload,
    };
    let path = card_path(id).unwrap();
    let json = serde_json::to_string_pretty(&card).map_err(|e| format!("serialize card: {e}"))?;
    fs::write(&path, json).map_err(|e| format!("write parked card: {e}"))?;
    Ok(card)
}

/// Flag a just-parked card as one that had stepped aside, so [`answer`] resumes
/// it with [`STEPPED_ASIDE_RESUME_HEADER`].
pub fn mark_stepped_aside(id: &str) -> Result<(), String> {
    let mut card = get(id).ok_or_else(|| format!("no parked card {id}"))?;
    card.stepped_aside = true;
    let json = serde_json::to_string_pretty(&card).map_err(|e| format!("serialize card: {e}"))?;
    fs::write(card_path(id).unwrap(), json).map_err(|e| format!("write parked card: {e}"))
}

/// Flag a just-parked card as one whose turn died with its server, so
/// [`answer`] resumes it with [`SERVER_LOST_RESUME_HEADER`].
pub fn mark_server_lost(id: &str) -> Result<(), String> {
    let mut card = get(id).ok_or_else(|| format!("no parked card {id}"))?;
    card.server_lost = true;
    let json = serde_json::to_string_pretty(&card).map_err(|e| format!("serialize card: {e}"))?;
    fs::write(card_path(id).unwrap(), json).map_err(|e| format!("write parked card: {e}"))
}

pub fn get(id: &str) -> Option<ParkedCard> {
    let path = card_path(id)?;
    serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()
}

/// Every parked card, oldest first. Soft: unreadable entries are skipped rather
/// than taking the whole listing down.
pub fn list() -> Vec<ParkedCard> {
    let Some(dir) = parked_dir() else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut cards: Vec<ParkedCard> = entries
        .filter_map(|e| e.ok())
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("json"))
        .filter_map(|e| fs::read_to_string(e.path()).ok())
        .filter_map(|raw| serde_json::from_str::<ParkedCard>(&raw).ok())
        .collect();
    cards.sort_by(|a, b| a.parked_at.cmp(&b.parked_at));
    cards
}

/// Parked cards of one kind, with their request payloads deserialized back into
/// the channel's own request type. This is what each `/x/pending` listing folds
/// into its live requests.
pub fn list_requests<T: for<'de> Deserialize<'de>>(kind: ParkedKind) -> Vec<T> {
    list()
        .into_iter()
        .filter(|c| c.kind == kind)
        .filter_map(|c| serde_json::from_value::<T>(c.request).ok())
        .collect()
}

/// Ids of the parked cards on one channel. The desktop watchers union this into
/// the channel's live pending set: parking *deletes* the request file (the
/// producer is gone, nothing may block on it again), and without this the
/// watcher would read that deletion as "resolved" and pull the card off screen —
/// the exact disappearance this feature exists to prevent.
pub fn ids_of(kind: ParkedKind) -> Vec<String> {
    list()
        .into_iter()
        .filter(|c| c.kind == kind)
        .map(|c| c.id)
        .collect()
}

/// One parked card's request, typed. The watcher falls back to this when an id
/// in its pending set has no request file — i.e. the card is parked.
pub fn request_of<T: for<'de> Deserialize<'de>>(id: &str) -> Option<T> {
    serde_json::from_value(get(id)?.request).ok()
}

/// One watcher tick's parked bookkeeping, shared by every client that polls a
/// decision channel (the desktop's Tauri watchers, `fleet serve`'s SSE
/// broadcaster).
///
/// Two things have to happen on every tick, and a client that does only the
/// second one silently loses the card:
///
///  1. `parked_ids` join `pending`, because parking *deletes* the request file.
///     Without the union the tick's dismissal step reads the deletion as
///     "resolved", tells the UI to drop the card and (on the mobile relay)
///     resolves it for the phone too — the exact disappearance parking exists to
///     prevent. This was `fleet serve`'s bug until 2026-09-08: the desktop
///     unioned, the SSE broadcaster did not, so a timed-out card vanished from
///     the browser and the phone the moment it parked.
///  2. Cards that *just* became parked and are already on screen are announced
///     once, so the card can badge itself "timed out" instead of sitting there
///     looking like it is still counting down. `known` alone cannot carry that —
///     it only tracks existence.
///
/// Returns the ids to announce as newly parked (already recorded in
/// `announced`, so a later tick stays quiet).
pub fn fold_into_pending(
    parked_ids: &[String],
    pending: &mut std::collections::HashSet<String>,
    known: &std::collections::HashSet<String>,
    announced: &mut std::collections::HashSet<String>,
) -> Vec<String> {
    pending.extend(parked_ids.iter().cloned());
    parked_ids
        .iter()
        .filter(|id| known.contains(*id) && announced.insert((*id).clone()))
        .cloned()
        .collect()
}

/// True when this session already has a card waiting for the user. The producers
/// use it as a re-entry guard: an agent that ignored [`STOP_NOTICE`] and asked
/// again must not get a second card queued behind the first — it gets the notice
/// straight back instead.
pub fn has_parked_for_session(session_id: &str) -> bool {
    !session_id.trim().is_empty() && list().iter().any(|c| c.session_id == session_id)
}

pub fn is_parked(id: &str) -> bool {
    card_path(id).map(|p| p.is_file()).unwrap_or(false)
}

// ── In-flight guard ────────────────────────────────────────────────────────
//
// `has_parked_for_session` only catches a card that already *timed out* into the
// parked store. It does nothing while a card is still actively waiting. That was
// enough when one session meant one process, but a double-submitted prompt can
// briefly put *two* `claude` processes on one session (each with its own
// `fleet mcp` child and its own blocking `fleet__ask`), and their in-flight
// windows overlap — two cards stacked before either parks. The relay-side
// resume dedup kills that at the source; this file-based marker is the
// belt-and-braces second line: a second live process asking on a session that
// already has an in-flight ask bails instead of stacking a duplicate card.

#[derive(Serialize, Deserialize)]
struct InflightMarker {
    session_id: String,
    request_id: String,
    pid: u32,
    at_ms: u64,
}

fn inflight_dir() -> Option<PathBuf> {
    crate::session::real_home_dir().map(|h| h.join(".fleet").join("fleet-ask-inflight"))
}

/// One marker file per session. Session ids are uuids / hex thread ids, but
/// sanitize defensively so no id can escape the directory.
fn inflight_path(session_id: &str) -> Option<PathBuf> {
    let safe: String = session_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    inflight_dir().map(|d| d.join(format!("{safe}.json")))
}

fn now_ms() -> u64 {
    chrono::Utc::now().timestamp_millis().max(0) as u64
}

/// A marker older than this with a dead owner is stale. Comfortably past the
/// `fleet__ask` wait window (a live card either gets answered or parks — which
/// clears the marker — well within it), so only a crashed producer leaves one
/// behind this long.
fn inflight_ttl_ms() -> u64 {
    crate::decision_panel_config::load()
        .wait_duration()
        .as_millis() as u64
        + 60_000
}

/// A marker is live (still holds the session) when its owning process is alive
/// and it has not aged past the wait window. Either condition failing = stale =
/// free to overwrite, so a `kill -9`'d or hung producer self-heals.
fn inflight_marker_is_live(m: &InflightMarker) -> bool {
    crate::consumer_heartbeat::process_alive(m.pid)
        && now_ms().saturating_sub(m.at_ms) < inflight_ttl_ms()
}

fn read_inflight_marker(session_id: &str) -> Option<InflightMarker> {
    let path = inflight_path(session_id)?;
    serde_json::from_str(&fs::read_to_string(&path).ok()?).ok()
}

/// Register this process as the in-flight `fleet__ask`/elicitation owner for
/// `session_id`. Returns `false` when a *live* marker owned by a different,
/// still-running process already exists — the caller must bail rather than
/// stack a second card. A stale marker (owning pid dead, or older than the
/// wait window) is treated as free and overwritten, so a crashed producer
/// self-heals. When the home dir can't be resolved we fail open (return `true`)
/// rather than wedge the ask.
pub fn register_inflight_ask(session_id: &str, request_id: &str) -> bool {
    if session_id.trim().is_empty() {
        return true;
    }
    let Some(path) = inflight_path(session_id) else {
        return true;
    };
    if let Some(existing) = read_inflight_marker(session_id) {
        if existing.request_id != request_id && inflight_marker_is_live(&existing) {
            return false;
        }
        // Stale, or a re-register by the same owner → fall through and (over)write.
    }
    let marker = InflightMarker {
        session_id: session_id.to_string(),
        request_id: request_id.to_string(),
        pid: std::process::id(),
        at_ms: now_ms(),
    };
    if let Some(dir) = inflight_dir() {
        let _ = fs::create_dir_all(&dir);
    }
    if let Ok(json) = serde_json::to_string(&marker) {
        let _ = fs::write(&path, json);
    }
    true
}

/// Clear the in-flight marker for `session_id` iff it is ours (`request_id`
/// matches), so a different process's marker is never cleared.
pub fn clear_inflight_ask(session_id: &str, request_id: &str) {
    let Some(path) = inflight_path(session_id) else {
        return;
    };
    if let Some(existing) = read_inflight_marker(session_id) {
        if existing.request_id == request_id {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Drop a parked card without resuming anything — the user dismissed the
/// question rather than answering it.
pub fn discard(id: &str) -> Result<(), String> {
    let Some(path) = card_path(id) else {
        return Err("cannot determine home dir".into());
    };
    // `with_card_lock`'s sibling; whoever is blocked on it re-checks
    // `is_parked` once it gets in, so removing it under the lock is safe.
    let _ = fs::remove_file(path.with_extension("json.lock"));
    match fs::remove_file(&path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("remove parked card: {e}")),
    }
}

/// The whole timeout path, in one call: park the question and stop the turn
/// that asked it. Returns `false` when the session is not Fleet-owned — the
/// caller must then fall back to the historical delete-the-request-and-error
/// behaviour, which is still the only safe thing to do to someone's terminal.
///
/// Ordering is load-bearing. The parked file is written *before* anything else,
/// because the SIGINT takes the caller's own parent (`claude`) down with it and
/// the caller may itself be swept up if the interrupt escalates to a tree kill.
/// Everything that must survive has to be on disk by then.
///
/// The SIGINT itself is deferred ([`interrupt_after_result`]): the caller first
/// returns [`STOP_NOTICE`] as the tool result, and the turn is cut only once the
/// CLI has recorded it. Signalling first (the old order) meant the notice was
/// never read — Claude Code logged the interrupted call as "The user doesn't
/// want to proceed with this tool use. The tool use was rejected", so the
/// transcript blamed the boss for what was a timeout (session 68393c2c,
/// 2026-10-19). `tool_use_id` is the call's `_meta["claudecode/toolUseId"]`;
/// without it (Codex) the interrupt fires after a short fixed delay.
pub fn park_and_stop(
    id: &str,
    kind: ParkedKind,
    session_id: &str,
    request: &impl Serialize,
    tool_use_id: Option<&str>,
) -> bool {
    if !park_for_stop(id, kind, session_id, request) {
        return false;
    }
    interrupt_after_result(session_id, tool_use_id);
    true
}

/// The parking half of [`park_and_stop`]: `false` when the session is not
/// Fleet-owned or the card could not be written.
fn park_for_stop(id: &str, kind: ParkedKind, session_id: &str, request: &impl Serialize) -> bool {
    let Some(workspace) = parkable_workspace(session_id) else {
        return false;
    };
    // Capture the launch flags *here*, in the producer, because this is the only
    // place they exist: `park_and_stop` runs inside the session's own process
    // tree (the `fleet mcp` child / a hook CLI), so `CLAUDE_EFFORT` is in the
    // environment. The desktop process that later answers the card has neither.
    let model = crate::session::resolve_session_model_spec(session_id);
    let effort = std::env::var("CLAUDE_EFFORT")
        .ok()
        .map(|e| e.trim().to_string())
        .filter(|e| !e.is_empty());
    if let Err(e) = park_with(
        id,
        kind,
        session_id,
        &workspace,
        request,
        model.as_deref(),
        effort.as_deref(),
    ) {
        // Couldn't preserve the question — don't strand the agent behind a card
        // that isn't there. Fall back to the old path.
        crate::log_debug(&format!("parked: park {id} failed: {e}; not parking"));
        return false;
    }
    crate::log_debug(&format!(
        "parked: card {id} ({kind:?}) parked for session {session_id}; interrupting the turn once the stop notice is recorded"
    ));
    true
}

/// Upper bound on waiting for the CLI to record the stop notice before the
/// interrupt fires anyway. Claude Code appends a tool result within
/// milliseconds; this only matters when the transcript cannot be found or read.
const RESULT_RECORDED_BUDGET: Duration = Duration::from_secs(5);

/// Delay before the interrupt when there is no tool-use id to look for (Codex):
/// enough for the client to take in the result, too short for the agent to act
/// on anything else.
const BLIND_INTERRUPT_DELAY: Duration = Duration::from_secs(2);

/// [`park_and_stop`] for a hook CLI, which prints its verdict and exits: a
/// thread of its own would die with it, and Claude Code records the verdict
/// only after the hook has exited. The wait-then-interrupt runs instead in a
/// detached `fleet parked-interrupt` child (`exe` is the running `fleet`
/// binary). If that child cannot be started, the turn is interrupted right
/// away, as before.
pub fn park_and_stop_detached(
    id: &str,
    kind: ParkedKind,
    session_id: &str,
    request: &impl Serialize,
    tool_use_id: Option<&str>,
    exe: &std::path::Path,
) -> bool {
    if !park_for_stop(id, kind, session_id, request) {
        return false;
    }
    let watch = ResultWatch::begin(session_id, tool_use_id);
    if let Err(e) = spawn_interrupter(exe, &watch) {
        crate::log_debug(&format!(
            "parked: deferred interrupter for {session_id} failed to start ({e}); interrupting now"
        ));
        interrupt_session(session_id);
    }
    true
}

/// Where to look for the tool result that must land before the interrupt.
/// Taken in the producer *before* it hands the result over, so the wait scans
/// only what the CLI appends from then on.
#[derive(Debug, Clone, PartialEq)]
pub struct ResultWatch {
    pub session_id: String,
    pub tool_use_id: Option<String>,
    /// The transcript and its length at [`ResultWatch::begin`].
    pub transcript: Option<(PathBuf, u64)>,
}

impl ResultWatch {
    pub fn begin(session_id: &str, tool_use_id: Option<&str>) -> Self {
        let tool_use_id = tool_use_id.filter(|s| !s.is_empty()).map(str::to_string);
        let transcript = tool_use_id
            .as_ref()
            .and_then(|_| crate::session::find_session_jsonl(session_id))
            .map(|p| {
                let start = fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
                (p, start)
            });
        Self {
            session_id: session_id.to_string(),
            tool_use_id,
            transcript,
        }
    }

    /// The `fleet parked-interrupt` arguments that hand this watch to a child.
    pub fn to_args(&self) -> Vec<String> {
        let mut args = vec![
            "parked-interrupt".to_string(),
            "--session".to_string(),
            self.session_id.clone(),
        ];
        if let Some(id) = &self.tool_use_id {
            args.extend(["--tool-use-id".to_string(), id.clone()]);
        }
        if let Some((path, start)) = &self.transcript {
            args.extend([
                "--transcript".to_string(),
                path.display().to_string(),
                "--from".to_string(),
                start.to_string(),
            ]);
        }
        args
    }

    /// Block until the tool result is recorded (or the budget runs out), then
    /// SIGINT the session. A session that ended its turn by itself meanwhile
    /// has no live pid, and [`interrupt_session`] does nothing.
    pub fn interrupt_once_recorded(&self) {
        match (self.tool_use_id.as_deref(), &self.transcript) {
            (Some(id), Some((path, start))) => {
                let started = Instant::now();
                while started.elapsed() < RESULT_RECORDED_BUDGET {
                    if appended_tool_result(path, *start, id) || !session_alive(&self.session_id)
                    {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
            _ => std::thread::sleep(BLIND_INTERRUPT_DELAY),
        }
        interrupt_session(&self.session_id);
    }
}

#[cfg(unix)]
fn spawn_interrupter(exe: &std::path::Path, watch: &ResultWatch) -> std::io::Result<()> {
    use std::os::unix::process::CommandExt;
    let mut cmd = std::process::Command::new(exe);
    cmd.args(watch.to_args())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    // Own session: out of the CLI's process group and tree, so the interrupt
    // it sends (and the tree sweep after it) cannot take it down mid-wait, and
    // Claude Code is not left holding a pipe to it.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn().map(|_| ())
}

#[cfg(not(unix))]
fn spawn_interrupter(exe: &std::path::Path, watch: &ResultWatch) -> std::io::Result<()> {
    std::process::Command::new(exe)
        .args(watch.to_args())
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map(|_| ())
}

/// In-process form of the deferred interrupt, for the long-lived `fleet mcp`
/// server: a detached thread, so the caller can return the result first.
fn interrupt_after_result(session_id: &str, tool_use_id: Option<&str>) {
    let watch = ResultWatch::begin(session_id, tool_use_id);
    std::thread::spawn(move || watch.interrupt_once_recorded());
}

/// Whether the bytes appended to `path` after offset `start` hold the tool
/// result for `tool_use_id`. Only a `tool_result` block carries the id under a
/// `tool_use_id` key — the `tool_use` row it answers keys it as `id`.
fn appended_tool_result(path: &std::path::Path, start: u64, tool_use_id: &str) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let Ok(mut f) = fs::File::open(path) else {
        return false;
    };
    if f.seek(SeekFrom::Start(start)).is_err() {
        return false;
    }
    let mut tail = Vec::new();
    if f.read_to_end(&mut tail).is_err() {
        return false;
    }
    contains_tool_result(&tail, tool_use_id)
}

fn contains_tool_result(bytes: &[u8], tool_use_id: &str) -> bool {
    let needle = format!("\"tool_use_id\":\"{tool_use_id}\"");
    bytes
        .windows(needle.len())
        .any(|w| w == needle.as_bytes())
}

// ── Interrupting the session ─────────────────────────────────────────────────

/// The pid of the process Fleet spawned for `session_id` (Claude, Codex or an
/// agy turn), if it is still up — the launch note's pid, checked against its
/// recorded start time so a reused pid is never SIGINTed. A note with no pid
/// (an older build spawned the process) falls back to the process table.
///
/// agy writes no spawn note (its turns are found from agy's own run records),
/// so a note naming another agent settles the question without consulting
/// agy. A session with no note, or one whose agent is unknown, still does.
pub fn session_pid(session_id: &str) -> Option<u32> {
    let spec = crate::launch_spec::get(session_id);
    if let Some(pid) = spec
        .as_ref()
        .and_then(|s| crate::launch_spec::live_pid_or_scan_spec(session_id, s))
    {
        return Some(pid);
    }
    if spec
        .as_ref()
        .is_some_and(|s| note_rules_out_agy(s.source.as_deref()))
    {
        return None;
    }
    crate::agy_source::live_turn_pid(session_id)
}

/// Whether a launch note's agent proves the session is not an agy one. Only
/// the agents whose spawn paths record themselves count; an absent or
/// `unknown` source proves nothing.
fn note_rules_out_agy(source: Option<&str>) -> bool {
    matches!(source, Some("claude" | "codex" | "dsh"))
}

/// Whether the Fleet-owned process for this session is still live, across
/// Claude and Codex. Orphaned decision recovery uses this as its safety gate:
/// it must never launch a resume while the original producer can still consume
/// the response itself.
pub fn session_alive(session_id: &str) -> bool {
    session_pid(session_id).is_some()
}

/// SIGINT the session's CLI and wait (briefly) for it to go. Returns `true` when
/// it was running and is now gone.
///
/// Called twice in a card's life: once at park time (stop the turn that asked),
/// and again from [`answer`] as a safety net — if the first SIGINT never landed,
/// resuming would put a second `claude` on the same transcript.
pub fn interrupt_session(session_id: &str) -> bool {
    let Some(pid) = session_pid(session_id) else {
        return false;
    };
    if let Err(e) = crate::session::interrupt_pid_impl(pid) {
        crate::log_debug(&format!("parked: interrupt {session_id} (pid {pid}): {e}"));
        return false;
    }
    wait_for_exit(pid, Duration::from_secs(8))
}

fn wait_for_exit(pid: u32, budget: Duration) -> bool {
    let start = Instant::now();
    while start.elapsed() < budget {
        if !crate::session::is_process_alive(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    crate::log_debug(&format!(
        "parked: pid {pid} still alive {budget:?} after SIGINT"
    ));
    false
}

// ── Answering: resume the session with the reply ─────────────────────────────

/// Resolve a parked card with the user's response and wake the session up.
///
/// `response` is the channel's own response payload — `FleetAskResponse`,
/// `ElicitationResponse`, `A2uiRenderResponse` or `PlanApprovalResponse` — the
/// same value the desktop would have written to the (long-gone) response file.
/// It is rendered, together with the original question, into the prompt of a
/// `claude --resume`.
pub fn answer(id: &str, response: &Value) -> Result<(), String> {
    answer_with(
        id,
        response,
        |session_id, workspace, prompt, model, effort, perm| {
            resume_session(session_id, workspace, prompt, model, effort, perm)
        },
    )
}

/// Resume a parked session through the launcher that owns its transcript.
/// Parked cards predate Codex support and historically called the Claude-only
/// `auto_resume` helper directly, which made a Codex card wake the wrong CLI.
pub(crate) fn resume_session(
    session_id: &str,
    workspace: &str,
    prompt: &str,
    model: Option<&str>,
    effort: Option<&str>,
    permission_mode: Option<&str>,
) -> Result<(), String> {
    let source = resume_source(session_id);
    let resumed = crate::agent_source::resume_session(
        source,
        &crate::agent_source::ResumeSpec {
            session_id: session_id.to_string(),
            workspace_path: workspace.to_string(),
            prompt: prompt.to_string(),
            model: model.map(str::to_string),
            effort: effort.map(str::to_string),
            permission_mode: permission_mode.map(str::to_string),
            images: Vec::new(),
            rewind_from_refusal: None,
        },
        crate::session_driver::Driver::answer("parked_card"),
        Box::new(|_| {}),
    );
    match resumed {
        // The session was taken over after it parked: the boss's answer is for
        // whoever owns the work now, and `enqueue` re-addresses it there.
        Err(e) if e.starts_with(crate::agent_source::RETIRED_ERR_PREFIX) => crate::pending_message::enqueue(
            session_id,
            workspace,
            prompt,
            crate::pending_message::Sender::User,
        )
        .map(|how| crate::log_debug(&format!("parked: {e} -> answer {how:?} to the successor")))
        .map_err(|q| format!("{e}; forwarding the answer failed: {q}")),
        other => other,
    }
}

fn resume_source(session_id: &str) -> &'static str {
    if crate::codex_source::codex_fleet_owned_cwd(session_id).is_some() {
        "codex"
    } else if dsh_fleet_owned_cwd(session_id).is_some() {
        // dsh "resumes" by taking a new prompt on the same session.
        "dsh"
    } else if crate::agy_source::fleet_owned_cwd(session_id).is_some() {
        "agy"
    } else {
        "claude"
    }
}

/// [`answer`] with the resume injected, so tests can observe what the session
/// would actually have been relaunched with.
pub fn answer_with<S>(id: &str, response: &Value, spawn: S) -> Result<(), String>
where
    S: FnOnce(&str, &str, &str, Option<&str>, Option<&str>, Option<&str>) -> Result<(), String>,
{
    let card = get(id).ok_or_else(|| format!("no parked card {id}"))?;

    // The turn that asked should already be dead (we SIGINT'd it at park time).
    // If it isn't — the signal never landed, or the card was parked by an older
    // build — kill it before resuming: two `claude` processes appending to one
    // transcript is how you corrupt a session.
    if session_pid(&card.session_id).is_some() {
        crate::log_debug(&format!(
            "parked: session {} still running at answer time; interrupting before resume",
            card.session_id
        ));
        interrupt_session(&card.session_id);
    }

    let mut prompt = build_resume_prompt(&card, response);
    // A kickoff card settles the task here, before the session wakes, so the
    // resumed turn already runs under the type the boss approved — and is told
    // what was set up. See `crate::task_kickoff`.
    if card.kind == ParkedKind::FleetAsk {
        if let Some(note) = crate::task_kickoff::on_parked_answer(id, response) {
            prompt.push_str("\n\n");
            prompt.push_str(&note);
        }
    }
    // The resumed session is the *same* session continuing its work, so it has to
    // come back on the same model and effort it was running. Falling through to
    // the CLI default would silently switch models mid-task — an `opus[1m]`
    // session would wake up as plain `opus`, losing 800K of context window. Same
    // reasoning as `handoff`, which makes the launch flags follow the relay.
    // `permission_mode` is deliberately not carried: an answer should not
    // re-grant an elevated mode.
    spawn(
        &card.session_id,
        &card.workspace_path,
        &prompt,
        card.model.as_deref(),
        card.effort.as_deref(),
        None,
    )?;
    discard(id)
}

/// Deliver a user's answer for card `id`, whichever surface it came from.
///
/// **Every consumer must answer a card through this**, not by calling the
/// channel's `write_response` directly. There are four surfaces that resolve
/// Decision Cards — the desktop panel (`local_backend`), the probe API
/// (`hooks_server`, which is what a remote desktop talks to) and the phone
/// (`mobile_relay`) — and "is this card parked?" is a property of the
/// *card*, not of the surface. Leaving each surface to remember the check is how
/// the phone shipped broken: it filed answers into `<id>.response.json` for a
/// producer that had already exited, so a parked card answered from a phone
/// never woke its session and never left the screen.
///
/// `write` is the channel's own `write_response`, used only on the live path.
/// `dismissed` is per-channel: `cancelled` for `fleet__ask` / A2UI, `declined`
/// for elicitation, and always `false` for plan approval (a rejection is an
/// answer the agent must be woken up to hear, not a card waved away).
pub fn deliver<T, W>(id: &str, response: &T, dismissed: bool, write: W) -> Result<(), String>
where
    T: Serialize,
    W: FnOnce(&T) -> Result<(), String>,
{
    let payload = serde_json::to_value(response).map_err(|e| format!("serialize response: {e}"))?;
    match try_resolve(id, &payload, dismissed) {
        Some(resolved) => resolved,
        None => write(response),
    }
}

/// The seam every `respond_to_*` path goes through, on both backends.
///
/// `None` — this id is a live card; the caller writes its response file as it
/// always did, and the blocked producer picks it up.
/// `Some(..)` — this id is parked: there is no producer left to unblock, so the
/// response instead either wakes the session up with the answer, or (when the
/// user dismissed the card rather than answering it) quietly drops the question.
///
/// `dismissed` is per-channel: `cancelled` for `fleet__ask` / A2UI, `declined`
/// for elicitation. Plan approval passes `false` — a *rejection* is a real
/// answer that the agent must be woken up to hear, not a dismissal.
pub fn try_resolve(id: &str, response: &Value, dismissed: bool) -> Option<Result<(), String>> {
    if !is_parked(id) {
        return None;
    }
    // Under the card lock: `ask_preempt::unpark_for_messages` may be turning
    // this card back into an open request right now.
    with_card_lock(id, || {
        if !is_parked(id) {
            return None;
        }
        Some(resolve_with(id, response, dismissed, answer))
    })
}

/// Run `f` holding the exclusive lock of parked card `id`.
pub fn with_card_lock<R>(id: &str, f: impl FnOnce() -> R) -> R {
    match card_path(id) {
        Some(path) => crate::atomic_json::with_file_lock(&path, f),
        None => f(),
    }
}

/// [`try_resolve`]'s body with the wake-up injected, so tests can exercise the
/// history bookkeeping without spawning a real agent CLI.
fn resolve_with<A>(id: &str, response: &Value, dismissed: bool, answer_fn: A) -> Result<(), String>
where
    A: FnOnce(&str, &Value) -> Result<(), String>,
{
    // Captured before the action runs: both branches destroy the card.
    let card = get(id);
    let outcome = if dismissed {
        // A dismissed kickoff card settles nothing; drop its filed kickoff.
        crate::task_kickoff::take_pending(id);
        discard(id)
    } else {
        answer_fn(id, response)
    };
    if outcome.is_ok() {
        if let Some(card) = card {
            record_resolution(&card, response, dismissed);
        }
    }
    outcome
}

/// Write the card's *real* terminal state into the per-session decision history.
///
/// The producer already recorded this card once — as `timeout`, with no answers,
/// the moment it parked ([`crate::mcp_server`]'s `persist_fleet_ask_history` and
/// the hook CLIs do the same for their channels). That record is what the
/// transcript's inline card and the history view read, so without this second,
/// superseding record an answered parked card reads "timed out" with every
/// option unpicked *forever*: the boss's reply reaches the agent (as the resume
/// prompt) but is nowhere on the card they answered. Same for "end task" /
/// "abandon task", whose verdict would otherwise be lost behind the earlier
/// `timeout`.
///
/// Duplicate ids are collapsed on the read side
/// ([`crate::decision_history::list_session_records`] keeps the last), so
/// appending is enough — no rewrite of a file other appenders share.
///
/// Best-effort: a disk hiccup here must not fail an answer that already woke the
/// session up.
fn record_resolution(card: &ParkedCard, response: &Value, dismissed: bool) {
    use crate::decision_history as dh;
    let resolved_at = chrono::Utc::now().to_rfc3339();
    let record = match card.kind {
        ParkedKind::FleetAsk => {
            let Ok(req) =
                serde_json::from_value::<crate::mcp_ipc::FleetAskRequest>(card.request.clone())
            else {
                return;
            };
            let resp =
                serde_json::from_value::<crate::mcp_ipc::FleetAskResponse>(response.clone()).ok();
            let task_outcome = resp.as_ref().and_then(|r| r.task_outcome);
            let answers = resp.map(|r| r.answers).unwrap_or_default();
            dh::DecisionHistoryRecord::FleetAsk(dh::build_fleet_ask_record(
                &req,
                dh::FleetAskOutcome::for_resolution(dismissed, task_outcome),
                answers,
                resolved_at,
            ))
        }
        ParkedKind::Elicitation => {
            let Ok(req) = serde_json::from_value::<crate::elicitation::ElicitationRequest>(
                card.request.clone(),
            ) else {
                return;
            };
            let answers =
                serde_json::from_value::<crate::elicitation::ElicitationResponse>(response.clone())
                    .map(|r| r.answers)
                    .unwrap_or_default();
            let outcome = if dismissed {
                dh::ElicitationOutcome::Declined
            } else {
                dh::ElicitationOutcome::Answered
            };
            dh::DecisionHistoryRecord::Elicitation(dh::build_elicitation_record(
                &req,
                outcome,
                &answers,
                resolved_at,
            ))
        }
        ParkedKind::PlanApproval => {
            let Ok(req) = serde_json::from_value::<crate::plan_approval::PlanApprovalRequest>(
                card.request.clone(),
            ) else {
                return;
            };
            let resp = serde_json::from_value::<crate::plan_approval::PlanApprovalResponse>(
                response.clone(),
            )
            .ok();
            let outcome = match resp.as_ref() {
                Some(r) if r.decision == "approve" && r.edited_plan.is_some() => {
                    dh::PlanApprovalOutcome::ApprovedWithEdits
                }
                Some(r) if r.decision == "approve" => dh::PlanApprovalOutcome::Approved,
                Some(_) => dh::PlanApprovalOutcome::Rejected,
                None => return,
            };
            dh::DecisionHistoryRecord::PlanApproval(dh::build_plan_approval_record(
                &req,
                outcome,
                resp.as_ref(),
                resolved_at,
            ))
        }
        // A2UI renders have no decision-history variant to supersede.
        ParkedKind::A2uiRender => return,
    };
    if let Err(e) = crate::decision_history::append_record(&record) {
        crate::log_debug(&format!("parked: history append for {}: {e}", card.id));
    }
}

/// Opening line of every timeout-resume prompt. Shared with
/// [`crate::fleet_event::classify`], which folds the turn into a collapsed
/// `decision` event card instead of a user bubble — the two must not drift, or
/// the card silently reverts to a wall of text.
pub(crate) const RESUME_PROMPT_HEADER: &str =
    "[Fleet] 你上一轮通过决策卡向老板提问，等待超时，那一轮已被中断。老板现在回复了：\n\n";

/// Opening line when the card had stepped aside for a message and the agent then
/// ended its turn itself — nothing timed out and nothing was interrupted.
pub(crate) const STEPPED_ASIDE_RESUME_HEADER: &str =
    "[Fleet] 你之前发出的决策卡曾为一条新消息让路，之后那一轮由你自己结束了，卡一直留在老板的屏幕上。老板现在回答了这张卡：\n\n";

/// Opening line when the dsh server under the asking turn went away: nothing
/// timed out, the turn simply died with the process.
pub(crate) const SERVER_LOST_RESUME_HEADER: &str =
    "[Fleet] 你上一轮通过决策卡向老板提问时，运行这一轮的 dsh 后台进程中断了，那一轮已结束，但卡一直留在老板的屏幕上。老板现在回答了这张卡：\n\n";

/// Whether `text` is a resume prompt [`build_resume_prompt`] wrote, under any
/// header. The single matcher behind [`crate::fleet_event::classify`].
pub(crate) fn is_resume_prompt(text: &str) -> bool {
    [
        RESUME_PROMPT_HEADER,
        STEPPED_ASIDE_RESUME_HEADER,
        SERVER_LOST_RESUME_HEADER,
    ]
        .iter()
        .any(|h| text.starts_with(h.trim_end()))
}

/// Render "here is what you asked, here is what the boss said" for the resume
/// prompt. The agent reads this as a fresh user turn, so it has to carry enough
/// context to stand alone — the tool call it came from was interrupted and never
/// produced a result.
fn build_resume_prompt(card: &ParkedCard, response: &Value) -> String {
    let mut out = String::from(if card.stepped_aside {
        STEPPED_ASIDE_RESUME_HEADER
    } else if card.server_lost {
        SERVER_LOST_RESUME_HEADER
    } else {
        RESUME_PROMPT_HEADER
    });
    match card.kind {
        ParkedKind::FleetAsk | ParkedKind::Elicitation => {
            render_question_answers(&mut out, &card.request, response);
            // See `mcp_ipc::FleetAskResponse::side_question_digest`.
            if let Some(digest) = response
                .get("sideQuestionDigest")
                .and_then(|v| v.as_str())
                .filter(|d| !d.trim().is_empty())
            {
                out.push('\n');
                out.push_str(digest.trim());
                out.push('\n');
            }
            // Same reminder a live answer carries; see `ask_definition`.
            if let Some(reminder) = card
                .request
                .get("questions")
                .cloned()
                .and_then(|q| {
                    serde_json::from_value::<Vec<crate::mcp_ipc::FleetAskQuestion>>(q).ok()
                })
                .and_then(|qs| crate::ask_definition::answer_reminder(&qs))
            {
                out.push('\n');
                out.push_str(&reminder);
                out.push('\n');
            }
        }
        ParkedKind::A2uiRender => {
            let action = response
                .get("actionName")
                .and_then(|v| v.as_str())
                .unwrap_or("(未触发任何 Action)");
            out.push_str(&format!("【A2UI 操作】{action}\n"));
            if let Some(ctx) = response.get("actionContext").and_then(|v| v.as_object()) {
                for (k, v) in ctx {
                    out.push_str(&format!("【{k}】{}\n", value_text(v)));
                }
            }
        }
        ParkedKind::PlanApproval => {
            let decision = response
                .get("decision")
                .and_then(|v| v.as_str())
                .unwrap_or("");
            out.push_str(&format!("【计划审批】{decision}\n"));
            if let Some(edited) = response.get("editedPlan").and_then(|v| v.as_str()) {
                out.push_str(&format!("【老板改过的计划】\n{edited}\n"));
            }
            if let Some(fb) = response.get("feedback").and_then(|v| v.as_str()) {
                out.push_str(&format!("【老板的意见】{fb}\n"));
            }
        }
    }
    if card.stepped_aside {
        out.push_str("\n请直接基于这个回复继续之前的工作——不要重新问一遍同样的问题。");
    } else if card.server_lost {
        out.push_str("\n请直接基于这个回复，从被中断的地方继续之前的工作——不要重新问一遍同样的问题。");
        out.push_str(SERVER_LOST_NOTE);
    } else {
        out.push_str("\n请直接基于这个回复，从被中断的地方继续之前的工作——不要重新问一遍同样的问题。");
        out.push_str(RESUME_PROMPT_INTERRUPT_NOTE);
    }
    out
}

/// dsh records the question its dead server never answered as an interrupted
/// call of unknown outcome; say what actually happened so the agent neither
/// re-asks nor reads a refusal into it.
const SERVER_LOST_NOTE: &str = "\n\n（上一轮记录里那次提问如果显示为 interrupted 或「outcome is unknown」，是 dsh 后台进程中断造成的，不是老板拒绝了你；老板的回答就是上面这段。）";

/// Older builds interrupted the turn before the stop notice could be returned,
/// so their transcripts record the timed-out call as rejected by the user (or,
/// when Claude Code's own MCP idle timeout fired first, as an MCP error). Say
/// so, lest the agent read a rebuke into it — that rejection text even invites
/// it to save "the correction" to memory.
const RESUME_PROMPT_INTERRUPT_NOTE: &str = "\n\n（上一轮记录里那次决策卡调用如果显示为「用户拒绝了这个工具」「Request interrupted by user」或 MCP 超时报错，那是 Fleet 因等待超时中断本轮造成的，不是老板拒绝或纠正了你，不要据此调整做法，也不要写进 memory。）";

/// `answers` is a flat map on every ask-shaped channel: question text → picked
/// option label, and form-field name → value, in the same map. Pair each entry
/// back with its question so the agent sees "ask X / answer Y" rather than a
/// bare map.
fn render_question_answers(out: &mut String, request: &Value, response: &Value) {
    let answers: BTreeMap<String, String> = response
        .get("answers")
        .and_then(|v| serde_json::from_value(v.clone()).ok())
        .unwrap_or_default();

    let questions = request
        .get("questions")
        .and_then(|q| q.as_array())
        .cloned()
        .unwrap_or_default();

    let mut rendered: Vec<&String> = Vec::new();
    for (i, q) in questions.iter().enumerate() {
        let text = q.get("question").and_then(|v| v.as_str()).unwrap_or("");
        let header = q.get("header").and_then(|v| v.as_str()).unwrap_or("");
        out.push_str(&format!("【问题 {}｜{}】{}\n", i + 1, header, text.trim()));
        match answers.get_key_value(text) {
            Some((k, v)) => {
                out.push_str(&format!("【老板的选择】{v}\n\n"));
                rendered.push(k);
            }
            None => out.push_str("【老板的选择】(未作答)\n\n"),
        }
    }

    // Form-field answers (and anything else the card collected) key on the field
    // name, not on a question, so they never match above.
    for (k, v) in &answers {
        if !rendered.contains(&k) {
            out.push_str(&format!("【{k}】{v}\n"));
        }
    }
}

fn value_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => other.to_string(),
    }
}

#[cfg(test)]
mod fold_tests {
    use super::*;
    use std::collections::HashSet;

    fn set(ids: &[&str]) -> HashSet<String> {
        ids.iter().map(|s| s.to_string()).collect()
    }

    /// The union is the whole point: without it the caller's dismissal step
    /// (`known - pending`) reads a parked card as resolved and drops it.
    #[test]
    fn parked_ids_stay_pending_so_the_card_is_not_dismissed() {
        let mut pending = set(&["live"]);
        let known = set(&["live", "gone-quiet"]);
        let mut announced = HashSet::new();
        fold_into_pending(
            &["gone-quiet".to_string()],
            &mut pending,
            &known,
            &mut announced,
        );
        assert!(
            pending.contains("gone-quiet"),
            "parked id must rejoin pending"
        );
        let dismissed: Vec<&String> = known.iter().filter(|id| !pending.contains(*id)).collect();
        assert!(
            dismissed.is_empty(),
            "nothing may be dismissed: {dismissed:?}"
        );
    }

    #[test]
    fn a_card_already_on_screen_is_announced_exactly_once() {
        let known = set(&["a"]);
        let mut announced = HashSet::new();
        let mut pending = HashSet::new();
        let first = fold_into_pending(&["a".to_string()], &mut pending, &known, &mut announced);
        assert_eq!(first, vec!["a".to_string()]);
        let mut pending = HashSet::new();
        let second = fold_into_pending(&["a".to_string()], &mut pending, &known, &mut announced);
        assert!(second.is_empty(), "second tick must stay quiet: {second:?}");
    }

    /// A card that parked before this client ever saw it needs no flip event —
    /// it arrives as a brand-new request that already carries `parked: true`.
    #[test]
    fn a_card_the_client_never_saw_is_not_announced_as_parked() {
        let mut pending = HashSet::new();
        let mut announced = HashSet::new();
        let out = fold_into_pending(
            &["never-seen".to_string()],
            &mut pending,
            &HashSet::new(),
            &mut announced,
        );
        assert!(out.is_empty(), "{out:?}");
        assert!(
            pending.contains("never-seen"),
            "but it must still be pending"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    struct TmpHome {
        dir: PathBuf,
        prev: Option<std::ffi::OsString>,
        prev_codex: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl TmpHome {
        fn new(tag: &str) -> Self {
            let lock = crate::session::fleet_home_lock();
            let dir = std::env::temp_dir().join(format!(
                "fleet-parked-{}-{}-{}",
                tag,
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            fs::create_dir_all(&dir).unwrap();
            let prev = std::env::var_os("FLEET_HOME");
            let prev_codex = std::env::var_os("CODEX_HOME");
            // SAFETY: serialized on the process-wide FLEET_HOME lock. CODEX_HOME
            // is redirected under the same lock so the Codex rollout lookup reads
            // this temp dir, not the real `~/.codex`.
            unsafe {
                std::env::set_var("FLEET_HOME", &dir);
                std::env::set_var("CODEX_HOME", dir.join(".codex"));
            }
            Self {
                dir,
                prev,
                prev_codex,
                _lock: lock,
            }
        }

        /// Plant a transcript for `session_id` carrying `entrypoint` + `cwd`,
        /// exactly as the Claude CLI would write it.
        fn plant_session(&self, session_id: &str, entrypoint: Option<&str>, cwd: &str) {
            let proj = self.dir.join(".claude").join("projects").join("proj");
            fs::create_dir_all(&proj).unwrap();
            let mut rec = json!({ "type": "user", "cwd": cwd });
            if let Some(e) = entrypoint {
                rec["entrypoint"] = json!(e);
            }
            fs::write(proj.join(format!("{session_id}.jsonl")), format!("{rec}\n")).unwrap();
        }

        /// Plant a Codex rollout for `thread_id` carrying `originator` + `cwd` in
        /// its `session_meta` line — the shape the Codex scanner reads ownership
        /// and cwd from (no SQLite, so the filesystem fallback resolves it).
        fn plant_codex_session(&self, thread_id: &str, originator: Option<&str>, cwd: &str) {
            let sessions = self
                .dir
                .join(".codex")
                .join("sessions")
                .join("2026")
                .join("07")
                .join("14");
            fs::create_dir_all(&sessions).unwrap();
            let mut payload = json!({ "id": thread_id, "cwd": cwd, "source": "exec" });
            if let Some(o) = originator {
                payload["originator"] = json!(o);
            }
            let meta = json!({ "type": "session_meta", "payload": payload });
            fs::write(
                sessions.join(format!("rollout-2026-07-14T00-00-00-{thread_id}.jsonl")),
                format!("{meta}\n"),
            )
            .unwrap();
        }
    }

    impl Drop for TmpHome {
        fn drop(&mut self) {
            unsafe {
                match self.prev.take() {
                    Some(p) => std::env::set_var("FLEET_HOME", p),
                    None => std::env::remove_var("FLEET_HOME"),
                }
                match self.prev_codex.take() {
                    Some(p) => std::env::set_var("CODEX_HOME", p),
                    None => std::env::remove_var("CODEX_HOME"),
                }
            }
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn fleet_ask_request(id: &str, session_id: &str) -> crate::mcp_ipc::FleetAskRequest {
        crate::mcp_ipc::FleetAskRequest {
            parked: false,
            id: id.into(),
            session_id: session_id.into(),
            workspace_name: "claude-fleet".into(),
            ai_title: None,
            task: None,
            timestamp: "2026-07-13T00:00:00Z".into(),
            review_docs: vec![],
            task_complete: false,
            questions: vec![crate::mcp_ipc::FleetAskQuestion {
                question: "要不要保留向后兼容？".into(),
                header: "兼容性".into(),
                multi_select: false,
                options: vec![],
                html: None,
                form_fields: vec![],
                images: vec![],
            }],
        }
    }

    /// Write a launch spec the way Fleet records a dsh spawn.
    fn plant_dsh_spec(home: &TmpHome, session_id: &str, workspace: &str) {
        let dir = home.dir.join(".fleet").join("launch-spec");
        fs::create_dir_all(&dir).unwrap();
        let spec = json!({
            "entrypoint": "claw-fleet-newsession",
            "source": "dsh",
            "workspace": workspace,
            "kind": "new",
        });
        fs::write(dir.join(format!("{session_id}.json")), spec.to_string()).unwrap();
    }

    /// A dsh card parked because its server died resumes through dsh, says
    /// what happened, and does not stay out of the general gate: that gate's
    /// callers would read a pid-less dsh session as dead.
    #[test]
    fn server_lost_dsh_card_resumes_through_dsh_with_its_own_header() {
        let home = TmpHome::new("dsh-lost");
        plant_dsh_spec(&home, "session-dsh", "/ws/dsh");

        assert_eq!(dsh_fleet_owned_cwd("session-dsh").as_deref(), Some("/ws/dsh"));
        assert_eq!(resume_source("session-dsh"), "dsh");
        assert_eq!(parkable_workspace("session-dsh"), None);
        assert_eq!(dsh_fleet_owned_cwd("never-existed"), None);

        let req = fleet_ask_request("q-dsh", "session-dsh");
        park("q-dsh", ParkedKind::Elicitation, "session-dsh", "/ws/dsh", &req).unwrap();
        mark_server_lost("q-dsh").unwrap();

        let mut seen = None;
        answer_with(
            "q-dsh",
            &json!({ "answers": { "要不要保留向后兼容？": "保留" } }),
            |sid, ws, prompt, _, _, _| {
                seen = Some((sid.to_string(), ws.to_string(), prompt.to_string()));
                Ok(())
            },
        )
        .unwrap();
        let (sid, ws, prompt) = seen.expect("resume spawned");
        assert_eq!((sid.as_str(), ws.as_str()), ("session-dsh", "/ws/dsh"));
        assert!(prompt.starts_with(SERVER_LOST_RESUME_HEADER), "{prompt}");
        assert!(prompt.contains("【老板的选择】保留"), "{prompt}");
        assert!(!prompt.contains("等待超时"), "{prompt}");
        assert!(is_resume_prompt(&prompt));
        assert!(get("q-dsh").is_none(), "answered card is discarded");
    }

    /// The gate: only a session Fleet launched itself may be parked. A session
    /// the user started in their own terminal reads SIGINT as "quit" and cannot
    /// be resumed out from under them, so it must keep the old delete-and-error
    /// path — a `None` here is what routes it there.
    #[test]
    fn only_fleet_owned_sessions_are_parkable() {
        let home = TmpHome::new("gate");
        home.plant_session(
            "fleet-one",
            Some(crate::session_launch::NEW_SESSION_ENTRYPOINT),
            "/ws/a",
        );
        home.plant_session(
            "handoff-one",
            Some(crate::handoff::HANDOFF_ENTRYPOINT),
            "/ws/b",
        );
        home.plant_session("terminal-one", Some("cli"), "/ws/c");
        home.plant_session("no-entrypoint", None, "/ws/d");

        assert_eq!(parkable_workspace("fleet-one").as_deref(), Some("/ws/a"));
        assert_eq!(parkable_workspace("handoff-one").as_deref(), Some("/ws/b"));
        assert_eq!(parkable_workspace("terminal-one"), None);
        assert_eq!(parkable_workspace("no-entrypoint"), None);
        assert_eq!(parkable_workspace("never-existed"), None);
        assert_eq!(parkable_workspace(""), None);
    }

    /// The gate must recognise Fleet-owned *Codex* sessions too, not only Claude
    /// ones. A Codex session's identity lives in its rollout (`session_meta`), not
    /// a `~/.claude` transcript, so the Claude-only lookup returns `None` for
    /// every Codex thread — which would wrongly reject a queued follow-up on a
    /// Codex session (M5 P15). Ownership is `originator == "fleet"`; the workspace
    /// is the rollout `cwd`.
    #[test]
    fn fleet_owned_codex_sessions_are_parkable() {
        let home = TmpHome::new("codex-gate");
        home.plant_codex_session("codex-fleet", Some("fleet"), "/ws/codex-fleet");
        home.plant_codex_session("codex-user", Some("codex_cli_rs"), "/ws/codex-user");

        assert_eq!(
            parkable_workspace("codex-fleet").as_deref(),
            Some("/ws/codex-fleet"),
            "a Fleet-launched codex session must be parkable/enqueueable"
        );
        assert_eq!(
            parkable_workspace("codex-user"),
            None,
            "a user-launched codex session stays non-parkable"
        );
        assert_eq!(resume_source("codex-fleet"), "codex");
        assert_eq!(resume_source("codex-user"), "claude");
        assert_eq!(parkable_workspace("codex-missing"), None);
    }

    /// Fleet-launched agy sessions park before agy's 3-minute MCP cap and must
    /// resume through `"agy"`, not fall through to `"claude"`.
    #[test]
    fn fleet_owned_agy_sessions_park_and_resume_through_agy() {
        let home = TmpHome::new("agy-gate");
        let dir = home.dir.join(".fleet").join("agy-runs");
        fs::create_dir_all(&dir).unwrap();
        let meta = serde_json::json!({
            "runId": "run-agy-1",
            "kind": "new",
            "workspace": "/ws/agy-fleet",
            "prompt": "hi",
            "startedMs": 1_000,
            "conversationId": "agy-conv-1",
            "entrypoint": "claw-fleet-newsession",
        });
        fs::write(dir.join("run-agy-1.json"), meta.to_string()).unwrap();

        assert_eq!(parkable_workspace("agy-conv-1").as_deref(), Some("/ws/agy-fleet"));
        assert_eq!(resume_source("agy-conv-1"), "agy");
        assert_eq!(parkable_workspace("agy-missing"), None);
    }

    /// The liveness gate still finds a running agy turn — agy writes no spawn
    /// note, and `launch_spec::record` (model/effort) leaves the source empty —
    /// while a note naming another agent never consults agy's records.
    #[test]
    fn session_pid_finds_live_agy_turns_and_skips_agy_for_other_agents() {
        let home = TmpHome::new("agy-live");
        let dir = home.dir.join(".fleet").join("agy-runs");
        fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        let meta = serde_json::json!({
            "runId": "run-live",
            "kind": "new",
            "workspace": "/ws/agy",
            "prompt": "hi",
            "startedMs": 1_000,
            "pid": me,
            "conversationId": "agy-live-conv",
        });
        fs::write(dir.join("run-live.json"), meta.to_string()).unwrap();

        assert_eq!(session_pid("agy-live-conv"), Some(me), "no note");
        crate::launch_spec::record("agy-live-conv", Some("gemini-4-carbon"), None);
        assert_eq!(session_pid("agy-live-conv"), Some(me), "model-only note");
        assert!(session_alive("agy-live-conv"));

        assert!(note_rules_out_agy(Some("claude")));
        assert!(note_rules_out_agy(Some("codex")));
        assert!(note_rules_out_agy(Some("dsh")));
        assert!(!note_rules_out_agy(None));
        assert!(!note_rules_out_agy(Some("unknown")));
    }

    /// The in-flight guard must block a *second* live owner (a double-submit put a
    /// second process on this session) while letting the same owner re-register and
    /// a fresh owner take over after a clear. The P3 stub (`register` always true)
    /// fails the second-owner assertion.
    #[test]
    fn inflight_ask_blocks_second_live_owner_then_frees_on_clear() {
        let _home = TmpHome::new("inflight");
        let sess = "inflight-sess-1";
        // First owner (this process's pid, freshly stamped) registers fine.
        assert!(
            register_inflight_ask(sess, "req-A"),
            "first owner registers"
        );
        // A different request id = a second process asking on the same session.
        // Its marker is live (our pid) → must be refused.
        assert!(
            !register_inflight_ask(sess, "req-B"),
            "a second live owner on the same session must be refused"
        );
        // An unrelated session is unaffected.
        assert!(register_inflight_ask("inflight-sess-other", "req-X"));
        // Owner clears; the session is free again for a new owner.
        clear_inflight_ask(sess, "req-A");
        assert!(
            register_inflight_ask(sess, "req-C"),
            "after the owner clears, a new owner may register"
        );
        // A clear that is not ours is a no-op (must not free req-C's hold).
        clear_inflight_ask(sess, "req-not-owner");
        assert!(
            !register_inflight_ask(sess, "req-D"),
            "non-owner clear must not free the hold"
        );
        clear_inflight_ask(sess, "req-C");
        clear_inflight_ask("inflight-sess-other", "req-X");
    }

    /// A parked card outlives the process that asked the question: it must round
    /// trip through disk with its request intact, stay listed until resolved, and
    /// come back typed so the pending listing can re-render the very same card.
    #[test]
    fn park_survives_and_relists_as_its_own_request_type() {
        let _home = TmpHome::new("store");
        let req = fleet_ask_request("card-1", "sess-1");
        park("card-1", ParkedKind::FleetAsk, "sess-1", "/ws/a", &req).unwrap();

        assert!(is_parked("card-1"));
        assert!(has_parked_for_session("sess-1"));
        assert!(!has_parked_for_session("sess-other"));

        let back: Vec<crate::mcp_ipc::FleetAskRequest> = list_requests(ParkedKind::FleetAsk);
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].id, "card-1");
        assert_eq!(back[0].questions[0].question, "要不要保留向后兼容？");
        // A card of another kind must not leak into this channel's listing.
        assert!(
            list_requests::<crate::elicitation::ElicitationRequest>(ParkedKind::Elicitation)
                .is_empty()
        );

        discard("card-1").unwrap();
        assert!(!is_parked("card-1"));
        assert!(list().is_empty());
        // Discarding twice is not an error — the desktop and the phone can both
        // resolve the same card.
        discard("card-1").unwrap();
    }

    /// The resume prompt is the agent's *only* view of what happened: the tool
    /// call it asked from was interrupted and never returned a result. So it has
    /// to restate the question, attach the boss's pick, carry any form fields,
    /// and tell the agent not to ask again.
    #[test]
    fn resume_prompt_restates_question_with_answer() {
        let _home = TmpHome::new("prompt");
        let req = fleet_ask_request("card-2", "sess-2");
        let card = park("card-2", ParkedKind::FleetAsk, "sess-2", "/ws/a", &req).unwrap();

        let resp = json!({
            "id": "card-2",
            "answers": {
                "要不要保留向后兼容？": "保留",
                "commit_msg": "fix: 兼容旧字段"
            },
            "cancelled": false
        });
        let prompt = build_resume_prompt(&card, &resp);

        assert!(prompt.contains("要不要保留向后兼容？"), "{prompt}");
        assert!(prompt.contains("【老板的选择】保留"), "{prompt}");
        // Form fields key on the field name, not a question — they must still
        // reach the agent rather than being silently dropped.
        assert!(prompt.contains("【commit_msg】fix: 兼容旧字段"), "{prompt}");
        assert!(prompt.contains("不要重新问一遍同样的问题"), "{prompt}");
        // An answered question is rendered once, under its question — never a
        // second time as a bare `【<question text>】<answer>` k/v line.
        assert!(!prompt.contains("【要不要保留向后兼容？】"), "{prompt}");
        // The interrupted call reads as a user rejection in older transcripts;
        // the prompt must say it was Fleet's timeout, and stay recognisable to
        // `fleet_event::classify` by its unchanged header.
        assert!(prompt.contains("不是老板拒绝或纠正了你"), "{prompt}");
        assert!(prompt.starts_with(RESUME_PROMPT_HEADER), "{prompt}");
        assert!(!prompt.contains("老板作答前查看了"), "{prompt}");
    }

    /// A parked card's answer reaches the agent only through the resume
    /// prompt, so the side-question digest has to ride there too.
    #[test]
    fn resume_prompt_carries_side_question_digest() {
        let _home = TmpHome::new("prompt-digest");
        let req = fleet_ask_request("card-2d", "sess-2d");
        let card = park("card-2d", ParkedKind::FleetAsk, "sess-2d", "/ws/a", &req).unwrap();
        let digest = "老板作答前查看了：\n- 反方论证（保留）：删掉更省维护。\n- 翻转条件（保留）：旧客户端占比低于 1%。";
        let resp = json!({
            "id": "card-2d",
            "answers": { "要不要保留向后兼容？": "保留" },
            "cancelled": false,
            "sideQuestionDigest": digest
        });
        let prompt = build_resume_prompt(&card, &resp);
        assert!(prompt.contains(digest), "{prompt}");
        let pick = prompt.find("【老板的选择】保留").unwrap();
        assert!(prompt.find(digest).unwrap() > pick, "{prompt}");
        // Not mistaken for a form field.
        assert!(!prompt.contains("【sideQuestionDigest】"), "{prompt}");
    }

    /// The deferred interrupt waits for the stop notice's `tool_result` row, so
    /// it must not mistake the `tool_use` row it answers for it.
    #[test]
    fn tool_result_match_ignores_the_tool_use_row() {
        let tool_use = br#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_A","name":"mcp__fleet__fleet__ask"}]}}"#;
        let result = br#"{"type":"user","message":{"content":[{"type":"tool_result","content":"stop","is_error":true,"tool_use_id":"toolu_A"}]}}"#;
        assert!(!contains_tool_result(tool_use, "toolu_A"));
        assert!(contains_tool_result(result, "toolu_A"));
        assert!(!contains_tool_result(result, "toolu_B"));
    }

    #[test]
    fn appended_tool_result_scans_only_past_the_offset() {
        let dir = std::env::temp_dir().join(format!("parked-tail-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        let old = "{\"tool_use_id\":\"toolu_old\"}\n";
        fs::write(&path, old).unwrap();
        let start = old.len() as u64;
        assert!(!appended_tool_result(&path, start, "toolu_old"));
        assert!(!appended_tool_result(&path, start, "toolu_new"));
        let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
        std::io::Write::write_all(&mut f, b"{\"tool_use_id\":\"toolu_new\"}\n").unwrap();
        assert!(appended_tool_result(&path, start, "toolu_new"));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resume_prompt_renders_plan_and_a2ui_channels() {
        let _home = TmpHome::new("prompt-kinds");

        let plan = park(
            "card-3",
            ParkedKind::PlanApproval,
            "sess-3",
            "/ws/a",
            &json!({ "id": "card-3", "planContent": "# 计划" }),
        )
        .unwrap();
        let p = build_resume_prompt(
            &plan,
            &json!({ "id": "card-3", "decision": "approve", "feedback": "先做 P1" }),
        );
        assert!(p.contains("【计划审批】approve"), "{p}");
        assert!(p.contains("【老板的意见】先做 P1"), "{p}");

        let a2ui = park(
            "card-4",
            ParkedKind::A2uiRender,
            "sess-4",
            "/ws/a",
            &json!({ "id": "card-4", "messageTree": {} }),
        )
        .unwrap();
        let a = build_resume_prompt(
            &a2ui,
            &json!({ "actionName": "submit", "actionContext": { "score": "7" } }),
        );
        assert!(a.contains("【A2UI 操作】submit"), "{a}");
        assert!(a.contains("【score】7"), "{a}");
    }

    /// A card whose question the boss never answered (unanswered question in a
    /// multi-question card) must say so rather than silently omitting it — the
    /// agent needs to know which half it still doesn't have.
    #[test]
    fn resume_prompt_marks_unanswered_questions() {
        let _home = TmpHome::new("prompt-unanswered");
        let req = fleet_ask_request("card-5", "sess-5");
        let card = park("card-5", ParkedKind::FleetAsk, "sess-5", "/ws/a", &req).unwrap();
        let prompt = build_resume_prompt(&card, &json!({ "id": "card-5", "answers": {} }));
        assert!(prompt.contains("(未作答)"), "{prompt}");
    }

    /// A parked card's whole point is that the *same* session picks the work back
    /// up. Resuming it on whatever `~/.claude/settings.json` happens to default
    /// to silently switches the model mid-task — an `opus[1m]` session would wake
    /// up as plain `opus` and lose 800K of context window, a fable-5 session would
    /// wake up as opus. The launch flags have to follow the card, exactly as
    /// `handoff` makes them follow the relay.
    #[test]
    fn resume_is_launched_on_the_session_s_own_model_and_effort() {
        let _home = TmpHome::new("resume-model");
        let req = fleet_ask_request("card-m", "sess-m");
        park_with(
            "card-m",
            ParkedKind::FleetAsk,
            "sess-m",
            "/ws/a",
            &req,
            Some("claude-opus-4-8[1m]"),
            Some("high"),
        )
        .unwrap();

        let spy = std::cell::RefCell::new((None::<String>, None::<String>, None::<String>));
        answer_with(
            "card-m",
            &json!({ "id": "card-m", "answers": { "要不要保留向后兼容？": "保留" } }),
            |_sid, _ws, prompt, model, effort, _perm| {
                *spy.borrow_mut() = (
                    Some(prompt.to_string()),
                    model.map(str::to_string),
                    effort.map(str::to_string),
                );
                Ok(())
            },
        )
        .unwrap();

        let (prompt, model, effort) = spy.into_inner();
        assert_eq!(
            model.as_deref(),
            Some("claude-opus-4-8[1m]"),
            "the resumed session must stay on its own model, not the CLI default"
        );
        assert_eq!(effort.as_deref(), Some("high"), "same for reasoning effort");
        assert!(
            prompt.unwrap().contains("保留"),
            "the answer still has to get through"
        );
    }

    /// A card parked with no recorded model (its transcript had no assistant turn
    /// to read one from) must not invent one — passing a guess would be the same
    /// silent switch, just in the other direction. The CLI default stands.
    #[test]
    fn resume_without_a_recorded_model_passes_no_override() {
        let _home = TmpHome::new("resume-nomodel");
        let req = fleet_ask_request("card-n", "sess-n");
        park_with(
            "card-n",
            ParkedKind::FleetAsk,
            "sess-n",
            "/ws/a",
            &req,
            None,
            None,
        )
        .unwrap();

        let spy = std::cell::RefCell::new((None::<String>, None::<String>));
        answer_with(
            "card-n",
            &json!({ "id": "card-n", "answers": {} }),
            |_s, _w, _p, model, effort, _perm| {
                *spy.borrow_mut() = (model.map(str::to_string), effort.map(str::to_string));
                Ok(())
            },
        )
        .unwrap();

        assert_eq!(spy.into_inner(), (None, None));
    }

    #[test]
    fn interrupt_and_answer_are_noops_without_a_live_session() {
        let _home = TmpHome::new("no-proc");
        // No claude process carries this id, so there is nothing to signal.
        assert!(!interrupt_session("sess-ghost"));
        assert_eq!(session_pid("sess-ghost"), None);
        // Answering a card that was never parked is an error, not a panic.
        assert!(answer("nope", &json!({})).is_err());
    }

    /// The card the boss finally answers must stop reading "timed out".
    ///
    /// The producer records the card as `timeout` with no answers the moment it
    /// parks — that record is what the transcript's inline card and the history
    /// view render. Before this, resolving the parked card wrote nothing, so the
    /// boss's reply reached the agent (as the resume prompt) but was invisible on
    /// the card they had just answered, forever.
    #[test]
    fn answering_a_parked_card_supersedes_its_timeout_record() {
        let _home = TmpHome::new("history-answer");
        let req = fleet_ask_request("card-h1", "sess-h1");
        // What the producer wrote on its way out.
        crate::decision_history::append_record(
            &crate::decision_history::DecisionHistoryRecord::FleetAsk(
                crate::decision_history::build_fleet_ask_record(
                    &req,
                    crate::decision_history::FleetAskOutcome::Timeout,
                    Default::default(),
                    "2026-07-13T00:10:00Z".into(),
                ),
            ),
        )
        .unwrap();
        park("card-h1", ParkedKind::FleetAsk, "sess-h1", "/ws/a", &req).unwrap();

        let mut answers = std::collections::BTreeMap::new();
        answers.insert("要不要保留向后兼容？".to_string(), "保留".to_string());
        let resp = crate::mcp_ipc::FleetAskResponse {
            id: "card-h1".into(),
            answers,
            cancelled: false,
            task_outcome: None,
            side_question_digest: None,
        };
        // `answer` would spawn a real `claude --resume`; the seam stands in for it.
        resolve_with(
            "card-h1",
            &serde_json::to_value(&resp).unwrap(),
            false,
            |id, _| discard(id),
        )
        .unwrap();

        let records = crate::decision_history::list_session_records("sess-h1");
        assert_eq!(
            records.len(),
            1,
            "the stale timeout record must be superseded, not duplicated: {records:?}"
        );
        let crate::decision_history::DecisionHistoryRecord::FleetAsk(rec) = &records[0] else {
            panic!("expected a fleet-ask record, got {records:?}");
        };
        assert_eq!(
            rec.outcome,
            crate::decision_history::FleetAskOutcome::Answered
        );
        assert_eq!(
            rec.answers.get("要不要保留向后兼容？").map(String::as_str),
            Some("保留"),
            "the boss's pick has to be on the card"
        );
    }

    /// "End task" / "abandon task" on a parked card is a verdict, not a shrug: it
    /// has to land as `task-abandoned`, not stay behind the earlier `timeout`.
    #[test]
    fn a_terminal_press_on_a_parked_card_records_its_verdict() {
        let _home = TmpHome::new("history-terminal");
        let req = fleet_ask_request("card-h2", "sess-h2");
        crate::decision_history::append_record(
            &crate::decision_history::DecisionHistoryRecord::FleetAsk(
                crate::decision_history::build_fleet_ask_record(
                    &req,
                    crate::decision_history::FleetAskOutcome::Timeout,
                    Default::default(),
                    "2026-07-13T00:10:00Z".into(),
                ),
            ),
        )
        .unwrap();
        park("card-h2", ParkedKind::FleetAsk, "sess-h2", "/ws/a", &req).unwrap();

        let resp = crate::mcp_ipc::FleetAskResponse {
            id: "card-h2".into(),
            answers: Default::default(),
            cancelled: true,
            task_outcome: Some(crate::task_outcome::TaskOutcome::Abandoned),
            side_question_digest: None,
        };
        assert!(try_resolve("card-h2", &serde_json::to_value(&resp).unwrap(), true).is_some());

        let records = crate::decision_history::list_session_records("sess-h2");
        assert_eq!(records.len(), 1, "{records:?}");
        let crate::decision_history::DecisionHistoryRecord::FleetAsk(rec) = &records[0] else {
            panic!("expected a fleet-ask record, got {records:?}");
        };
        assert_eq!(
            rec.outcome,
            crate::decision_history::FleetAskOutcome::TaskAbandoned
        );
    }

    /// Real-process end-to-end for the liveness gate the watch/auto-resume fixes
    /// depend on: a live process named `claude --resume <id>` must be *found* by
    /// `session_pid`/`session_alive` and *killed* by `interrupt_session`. The
    /// unit tests mock this seam; this exercises the real `scan_cli_processes`
    /// (name=="claude" + argv `--resume`) and SIGINT path against a genuine OS
    /// process. Ignored by default: it shells out to `cc` and spawns a process.
    ///   cargo test -p claw-fleet-core parked::tests::live_ -- --ignored --nocapture
    #[test]
    #[ignore = "compiles a helper with cc and spawns a real process; run with --ignored"]
    fn live_interrupt_kills_a_real_claude_named_session() {
        use std::time::{Duration, Instant};

        // A binary literally named `claude` (scan_cli_processes matches on the
        // process name) that ignores its argv and blocks forever.
        let dir = std::env::temp_dir().join(format!("fleet-live-gate-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("blk.c");
        std::fs::write(
            &src,
            "#include <unistd.h>\nint main(){for(;;)pause();return 0;}\n",
        )
        .unwrap();
        let bin = dir.join("claude");
        let cc = std::process::Command::new("cc")
            .arg("-o")
            .arg(&bin)
            .arg(&src)
            .status()
            .expect("run cc");
        assert!(cc.success(), "cc must compile the blocking helper");

        // A session id no real session would carry, so the scan can only match
        // the process we spawn here.
        let sid = format!("live-gate-{}-{}", std::process::id(), 42);
        // A pidless note, the shape a pre-pid build's spawn leaves behind:
        // only the process-table fallback can find this session's process.
        let _home = TmpHome::new("live-gate");
        crate::launch_spec::note_spawn(
            &sid,
            crate::launch_spec::Spawn {
                source: "claude",
                kind: crate::launch_spec::SpawnKind::New,
                workspace: &dir.to_string_lossy(),
                pid: None,
                parent: None,
                transcript: None,
            },
        );
        let child = std::process::Command::new(&bin)
            .arg("--resume")
            .arg(&sid)
            .current_dir(&dir)
            .spawn()
            .expect("spawn fake claude session");
        // Reap in the background: a SIGINT'd child of *this* test process would
        // otherwise linger as an unreaped zombie, which `is_process_alive`
        // (kill(pid,0)) still reports as alive — making `wait_for_exit` time out.
        // In production the resumed CLI is detached and reaped by init, so this
        // is purely a test-harness concern, not something the gate has to handle.
        let reaper = std::thread::spawn(move || {
            let mut child = child;
            let _ = child.wait();
        });

        // The gate must SEE it as live.
        let mut found = false;
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(5) {
            if session_alive(&sid) {
                found = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(
            found,
            "session_pid/session_alive must find the live claude --resume process"
        );

        // The gate must KILL it (this is what watch::interrupt_if_live calls).
        let interrupted = interrupt_session(&sid);
        assert!(
            interrupted,
            "interrupt_session must SIGINT the live session and see it exit"
        );
        assert_eq!(
            session_pid(&sid),
            None,
            "no live process should remain after interrupt"
        );

        let _ = reaper.join();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
