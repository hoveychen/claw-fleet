//! [`AgentSource`] for dsh (DeepSeek Harness).
//!
//! Read-only half: list sessions and read their history. Unlike the other two
//! sources, dsh keeps its transcripts in a zstd-compressed private layout under
//! `~/.dsh/sessions` and exposes them only through a running `dsh web` server —
//! so this source talks RPC ([`crate::dsh_client`]) to a server it owns
//! ([`crate::dsh_server`]) rather than reading files.
//!
//! One server covers every workspace: `session/list` returns all sessions the
//! harness home knows about regardless of their cwd, including ones written by
//! a completely different profile (a `dsh --profile headless` run shows up
//! here). The server's own cwd only decides where *new* sessions would root.
//!
//! # No account or quota surface (measured — do not re-probe)
//!
//! [`AgentSource::fetch_account`] stays at its refusing default for dsh, and
//! that is not an omission: **dsh exposes nothing to implement it with.**
//! `fetch_usage` / `usage_summary` are implemented, but *not* out of dsh — they
//! go straight to the providers behind the configured keys (see
//! [`crate::dsh_balance`]), which is the only place the number exists.
//!
//! The `/api` method catalog (read off `@deepseek-ai/dsh-host-apiproxy`, then
//! called against a live server) is `agentPresets/*`, `credentials/*`, `goal.*`,
//! `host.*`, `llm.*`, `session.*`, `settings.*`, `skill.list`, `subagent.*`,
//! `workspace.*`. There is no `account.*`, `usage.*`, `quota.*`, or
//! `rateLimit.*`. Of the near misses:
//!
//! * `credentials/describe` takes `{refs: [...]}` and reports whether *those
//!   credential refs* are set — presence, not an account or a balance.
//! * `llm.providers` returns the provider catalog with an `active` flag
//!   (measured on this machine: `openrouter` and `deepseek-official` active,
//!   ~35 others declared-but-inactive). No plan, no limit, no reset.
//! * `host.describe` returns `{version, cwd, provider, model, attachedSessions,
//!   canOpenPath}` — the host's default route, not the session's, and no usage.
//! * `QUOTA_EXCEEDED` / `RATE_LIMIT` exist only as *error classifications* an
//!   adapter assigns to a request that already failed (HTTP 429 and friends in
//!   `dsh-llm-deepseek` / `dsh-llm-pi-ai`). They are not a pollable window with
//!   a utilization and a reset time, which is what [`crate::ui_types::UsageBar`]
//!   needs.
//!
//! This follows from what dsh *is*: a bring-your-own-key harness. The quota
//! belongs to whichever provider the user configured, so any real usage view for
//! a dsh user has to come from that provider's own API — which is exactly what
//! [`crate::dsh_balance`] does, and what the OpenRouter generation-cost path in
//! [`dsh_token_breakdown`]'s neighbourhood already did — not from dsh. Per-session token accounting is a different question and dsh *does*
//! answer it — see [`dsh_token_breakdown`], which reads the `session/list`
//! projections `@deepseek-ai/dsh-token-meter` publishes.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use base64::Engine as _;
use serde_json::{json, Value};

use crate::agent_source::{AgentSource, WatchStrategy};
use crate::dsh_client::DshClient;
use crate::dsh_events::DshEventWatcher;
use crate::dsh_server::DshServer;
use crate::session::{SessionInfo, SessionStatus};

/// URI scheme for this source's `SessionInfo::jsonl_path`.
pub const DSH_URI_PREFIX: &str = "dsh://";

/// dsh has no filesystem signal Fleet can watch (its logs are compressed and
/// written by a server that owns them), so the session list is polled.
///
/// The `events.mux` / `events.host` downlinks do not replace this poll: they
/// carry a session's *phase*, not its roster or its token totals, and the
/// registry's watch loop is a shared thread no single source may block. So the
/// poll stays the roster refresh and [`DshEventWatcher`] sharpens the status of
/// what it returns.
const POLL_INTERVAL: Duration = Duration::from_secs(3);

/// How long to wait for a session's follow stream to publish its cursor before
/// giving up on a history read: one loopback round trip plus the server's own
/// snapshot build.
const HISTORY_CURSOR_TIMEOUT: Duration = Duration::from_secs(5);

/// The same wait, for the background re-pricing walk instead of a read someone
/// is looking at.
///
/// The 5s budget above buys a *transcript* — a human opened a session and the
/// alternative to waiting is an empty pane. Re-pricing is neither seen nor
/// urgent: it runs off the poll tick, its result is one number on a card, and
/// the next tick will try again. Meanwhile the wait is not free — it runs inside
/// `scan_sessions`, so every second of it is a second the whole rescan (and, via
/// the shared scan gate, the filesystem-watch rescan behind it) is stalled.
const SPEND_CURSOR_TIMEOUT: Duration = Duration::from_millis(750);

/// How long one `session/list` answer may be reused for a later roster scan.
///
/// Long on purpose. One `session/list` costs dsh 0.2.1 about 0.6 CPU-seconds
/// (it re-reads the first line of every session file, ~1000 thread-pool round
/// trips for 208 sessions, and answers ~890KB); measured 2026-12-08, a 2s TTL
/// had Fleet calling it every ~3s and kept an otherwise idle `dsh web` at ~23%
/// of a core. On an overloaded machine those round trips queue for CPU and the
/// call ran into the 30s client timeout (6–9s at load 60).
///
/// Freshness comes from the `$events` socket instead: every status push and
/// every `api-session/added|removed|activity` emit drops the cache
/// ([`invalidate_roster`]), so a change reaches the next scan at once and only
/// an idle roster waits out the TTL. A session another dsh process creates is
/// not announced here; the session-store stamp ([`ROSTER_DIR_STAMP`]) catches
/// those. What the TTL still bounds is a change neither sees, such as a title
/// or token count moving mid-turn.
pub const ROSTER_TTL: Duration = Duration::from_secs(30);

/// Drop the cached roster so the next scan asks dsh again.
///
/// Called by the `$events` follower when the host announces a list change.
pub fn invalidate_roster() {
    ROSTER_GENERATION.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    *lock(roster_slot()) = None;
}

/// Bumped by every [`invalidate_roster`].
///
/// A `session/list` that was already in flight when the cache was dropped
/// answers with the list as it stood before the change, so it must not be
/// cached as fresh: under load one call takes 2–4s against a 3s poll, so a new
/// session's `added`/`status`/`activity` burst nearly always lands inside some
/// flight, and caching that answer hid the session for the whole TTL.
static ROSTER_GENERATION: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// The [`sessions_tree_stamp`] the cached roster was fetched under.
///
/// `$events` only announces sessions created through the `dsh web` this
/// process follows. A session made by another dsh process — a second `dsh web`
/// a different Fleet process started, or a terminal `dsh` — never reaches it,
/// and used to wait out the whole TTL. dsh stores each session as a directory
/// under `<dsh home>/sessions/<cwd>/`, so creating one moves the mtime of that
/// cwd directory (or of `sessions/` itself, for a new cwd); a changed stamp
/// drops the cache like an invalidation does.
static ROSTER_DIR_STAMP: Mutex<Option<std::time::SystemTime>> = Mutex::new(None);

/// The newest mtime among `root` and its immediate subdirectories, or `None`
/// when `root` cannot be read.
///
/// One `stat` per cwd directory (about 200 on a busy host, well under a
/// millisecond); session files inside them are not looked at, so a running
/// turn's writes do not count as a roster change.
fn tree_stamp(root: &std::path::Path) -> Option<std::time::SystemTime> {
    let mut newest = std::fs::metadata(root).ok()?.modified().ok()?;
    for entry in std::fs::read_dir(root).ok()?.flatten() {
        let Ok(meta) = entry.metadata() else { continue };
        if !meta.is_dir() {
            continue;
        }
        if let Ok(modified) = meta.modified() {
            newest = newest.max(modified);
        }
    }
    Some(newest)
}

/// [`tree_stamp`] of dsh's session store.
fn sessions_tree_stamp() -> Option<std::time::SystemTime> {
    tree_stamp(&crate::session::get_dsh_dir()?.join("sessions"))
}

/// Fleet's single `dsh web` instance, shared by every [`DshSource`] in the
/// process rather than owned by one.
///
/// It has to be process-global: `agent_source::spawn_session` and
/// `resume_session` call `build_sources()` on every invocation, so the source
/// they route through is a throwaway. An instance-owned server would be started
/// for the call and killed by `Drop` on the way out — taking the turn that had
/// just been admitted with it. One shared server also matches what the source
/// already does, which is root itself at the harness home and observe every
/// workspace from there.
///
/// Because it is never dropped, normal process exit leaves the authenticated
/// machine service alive for the next Fleet process to adopt. [`shutdown`] is
/// reserved for explicit global teardown (tests, upgrades, or a user action).
static SERVER: OnceLock<Mutex<Option<DshServer>>> = OnceLock::new();

/// Follower of [`SERVER`]'s two downlinks, rebuilt whenever the server lands on
/// a new port.
static WATCHER: OnceLock<Mutex<Option<DshEventWatcher>>> = OnceLock::new();

/// The last `session/list` answer, with the instant it landed. Shared by every
/// roster scan in the process — see [`DshSource::roster`].
static ROSTER: OnceLock<Mutex<Option<(std::time::Instant, Value)>>> = OnceLock::new();

/// Held by whoever is currently fetching the roster, so simultaneous scans wait
/// on that one flight instead of each starting its own.
static ROSTER_FETCH: OnceLock<Mutex<()>> = OnceLock::new();

/// How long a roster scan stays off `dsh web` after failing to start it.
///
/// A dsh that cannot boot does not fail fast: on 2026-09-23 an orphaned
/// `~/.dsh/.credentials.yaml.lock` (its writer long dead, and dsh never breaks
/// a lock it did not take) made every `dsh web` wait out its lock timeout and
/// exit, and `connect_or_start` tries twice (remembered port, then port 0) —
/// about 70s per scan. The desktop rescans every source on one thread, so
/// every Claude rescan queued behind that and a freshly spawned session took
/// 30s+ to appear. Backing off turns the failing source into a cheap error for
/// the scans in between; interactive calls still go through and retry.
const START_FAILURE_BACKOFF: Duration = Duration::from_secs(120);

/// When [`DshSource::with_client`] last failed to bring `dsh web` up, and why.
static START_FAILURE: OnceLock<Mutex<Option<(std::time::Instant, String)>>> = OnceLock::new();

fn start_failure_slot() -> &'static Mutex<Option<(std::time::Instant, String)>> {
    START_FAILURE.get_or_init(|| Mutex::new(None))
}

/// The error a roster scan reports while `failure` is inside the backoff window.
fn start_backoff_message(failure: Option<&(std::time::Instant, String)>) -> Option<String> {
    failure
        .filter(|(at, _)| at.elapsed() < START_FAILURE_BACKOFF)
        .map(|(at, e)| {
            format!(
                "dsh web failed to start {}s ago, not retrying yet: {e}",
                at.elapsed().as_secs()
            )
        })
}

/// A `session/list` that fails after at least this long stalled rather than
/// failed: the server took the request and never answered.
///
/// On 2026-10-03 and again 2026-10-04 a long-lived `dsh web` kept answering
/// every other RPC in milliseconds but never answered `session/list`, so each
/// roster scan ran into the client's 30s timeout (`dsh_client::DEFAULT_TIMEOUT`)
/// — for hours, because the process was alive and `ensure_alive` saw nothing
/// wrong. A fresh `dsh web` answered the same call in 0.3s.
const ROSTER_STALL_THRESHOLD: Duration = Duration::from_secs(20);

/// How long roster scans stay off a server whose `session/list` stalled and
/// that was not restarted for it (see [`WEDGE_RESTART_INTERVAL`]).
const ROSTER_STALL_BACKOFF: Duration = Duration::from_secs(120);

/// At most one wedge restart per this interval. A restart interrupts any dsh
/// turn the server is running, so a dsh that is merely slow at listing must
/// not be killed on every scan; past the first restart it is backed off.
const WEDGE_RESTART_INTERVAL: Duration = Duration::from_secs(600);

/// Consecutive stalls (no successful `session/list` in between) before a stall
/// is treated as a wedge worth a restart.
///
/// A single stall is almost always an overloaded machine, not a wedged dsh:
/// measured 2026-12-08, 17 of 23 stalls followed desktop heartbeat starvation,
/// the stalled server's main thread was runnable but getting ~12% CPU, and the
/// restarted server was slower still (6–9s per list in its first two minutes).
/// The October wedge that restarts exist for lasted hours, so it still crosses
/// this bar within a few backoff windows.
const WEDGE_STALL_STREAK: u32 = 3;

/// Stalls since the last successful `session/list`.
static ROSTER_STALL_STREAK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

/// The last stalled `session/list` that put scans into backoff, and why.
static ROSTER_STALL: OnceLock<Mutex<Option<(std::time::Instant, String)>>> = OnceLock::new();

/// When a stalled `session/list` last made Fleet restart `dsh web`.
static WEDGE_RESTART: OnceLock<Mutex<Option<std::time::Instant>>> = OnceLock::new();

/// Set once a process declares itself short-lived; see [`disable_event_watcher`].
static WATCHER_DISABLED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Never start the downlink follower (`dsh-events` + `dsh-decisions` threads)
/// in this process.
///
/// For one-shot processes such as `fleet send` or `fleet agents`: they exit
/// within seconds, so a follower they start only reconnects to the server's
/// mux socket, may pick up a decision frame it will never see through, and is
/// torn down again. Without it their dsh rows carry the roster's status rather
/// than the live phase, which is all a one-shot listing needs. Long-lived
/// processes (desktop, `fleet serve` / `webui` / `mcp` / `acp`) never call it.
pub fn disable_event_watcher() {
    WATCHER_DISABLED.store(true, std::sync::atomic::Ordering::Relaxed);
}

fn roster_stall_slot() -> &'static Mutex<Option<(std::time::Instant, String)>> {
    ROSTER_STALL.get_or_init(|| Mutex::new(None))
}

fn wedge_restart_slot() -> &'static Mutex<Option<std::time::Instant>> {
    WEDGE_RESTART.get_or_init(|| Mutex::new(None))
}

/// The error a roster scan reports while `stall` is inside the backoff window.
fn stall_backoff_message(stall: Option<&(std::time::Instant, String)>) -> Option<String> {
    stall
        .filter(|(at, _)| at.elapsed() < ROSTER_STALL_BACKOFF)
        .map(|(at, e)| {
            format!(
                "dsh session/list stalled {}s ago, not retrying yet: {e}",
                at.elapsed().as_secs()
            )
        })
}

/// Should a stall restart the server, given when the last wedge restart was?
fn wedge_restart_due(last_restart: Option<std::time::Instant>) -> bool {
    last_restart.is_none_or(|at| at.elapsed() >= WEDGE_RESTART_INTERVAL)
}

/// Whether the `streak`-th stall in a row (counting from 1) is a wedge rather
/// than a busy machine. See [`WEDGE_STALL_STREAK`].
fn stall_streak_warrants_restart(streak: u32) -> bool {
    let over = WEDGE_STALL_STREAK_OVERRIDE.load(std::sync::atomic::Ordering::SeqCst);
    streak >= if over == 0 { WEDGE_STALL_STREAK } else { over }
}

/// Test-only override of [`WEDGE_STALL_STREAK`]; 0 means the default.
static WEDGE_STALL_STREAK_OVERRIDE: std::sync::atomic::AtomicU32 =
    std::sync::atomic::AtomicU32::new(0);

/// Lower the stall streak that triggers a wedge restart, so an integration
/// test can reach the restart with one stalled `session/list` instead of
/// three (each 30s, separated by [`ROSTER_STALL_BACKOFF`]).
#[doc(hidden)]
pub fn set_wedge_stall_streak_for_tests(streak: u32) {
    WEDGE_STALL_STREAK_OVERRIDE.store(streak, std::sync::atomic::Ordering::SeqCst);
}

/// Whether a wedge restart is running on its background thread.
#[doc(hidden)]
pub fn wedge_restart_in_flight() -> bool {
    WEDGE_RESTART_IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst)
}

/// Set while a wedge restart runs on its own thread (see
/// [`DshSource::handle_roster_stall`]).
///
/// The restart used to run inline in the scan that saw the stall. Measured on
/// 2026-12-08 it took 64s, on top of the 30s `session/list` timeout, and that
/// scan was the desktop's initial whole-list scan: the task list waited 94s
/// on dsh alone. Roster scans now answer at once while this is set, so the
/// caller keeps the last good rows and the next poll picks up the new server.
static WEDGE_RESTART_IN_FLIGHT: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// The error a roster scan reports while a wedge restart is in flight.
fn restart_in_flight_message(in_flight: bool) -> Option<String> {
    in_flight.then(|| "dsh web is restarting after a stalled session/list".to_string())
}

fn server_slot() -> &'static Mutex<Option<DshServer>> {
    SERVER.get_or_init(|| Mutex::new(None))
}

fn watcher_slot() -> &'static Mutex<Option<DshEventWatcher>> {
    WATCHER.get_or_init(|| Mutex::new(None))
}

fn roster_slot() -> &'static Mutex<Option<(std::time::Instant, Value)>> {
    ROSTER.get_or_init(|| Mutex::new(None))
}

fn roster_fetch_slot() -> &'static Mutex<()> {
    ROSTER_FETCH.get_or_init(|| Mutex::new(()))
}

/// How long a failing roster keeps serving the rows of the last scan that
/// succeeded.
///
/// A `session/list` error is not dsh saying the sessions are gone: it is the
/// server stalling, restarting or being backed off (see
/// [`ROSTER_STALL_BACKOFF`]). Answering it with an empty list made every client
/// drop all ~100 dsh rows for the 18–50s until dsh recovered, and then add them
/// back. Past this bound the outage is no blip any more (dsh down for good, or
/// uninstalled while the server lingered) and the rows go, so a dead harness
/// does not keep its sessions listed forever.
const LAST_GOOD_SCAN_GRACE: std::time::Duration = std::time::Duration::from_secs(10 * 60);

/// The rows of the last successful roster scan, with the instant it landed.
static LAST_GOOD_SCAN: OnceLock<Mutex<Option<(std::time::Instant, Vec<SessionInfo>)>>> =
    OnceLock::new();

fn last_good_scan_slot() -> &'static Mutex<Option<(std::time::Instant, Vec<SessionInfo>)>> {
    LAST_GOOD_SCAN.get_or_init(|| Mutex::new(None))
}

/// What a roster scan hands its callers: the fresh rows on success (recorded as
/// the last good scan), the last good rows on an error within
/// [`LAST_GOOD_SCAN_GRACE`] of that success, and nothing after it.
///
/// The kept rows are returned unchanged, so a consumer that fingerprints scans
/// (the desktop's `PollSkip`) sees an identical tick and skips it, exactly as
/// it would for a quiet dsh — the outage costs no extra commit.
fn keep_last_good(
    slot: &mut Option<(std::time::Instant, Vec<SessionInfo>)>,
    scanned: Result<Vec<SessionInfo>, String>,
    now: std::time::Instant,
) -> Vec<SessionInfo> {
    match scanned {
        Ok(rows) => {
            *slot = Some((now, rows.clone()));
            rows
        }
        Err(_) => match slot.as_ref() {
            Some((at, rows)) if now.duration_since(*at) < LAST_GOOD_SCAN_GRACE => rows.clone(),
            Some(_) => {
                crate::log_debug(&format!(
                    "dsh scan_sessions: roster failing for over {}s, dropping the kept rows",
                    LAST_GOOD_SCAN_GRACE.as_secs()
                ));
                *slot = None;
                Vec::new()
            }
            None => Vec::new(),
        },
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Stop Fleet's `dsh web` and its downlink follower, if either is running.
///
/// Idempotent, and a no-op when dsh was never used. Every long-lived Fleet
/// process must call this on exit — see [`SERVER`].
pub fn shutdown() {
    // Watcher first: it holds sockets onto the server it follows.
    *lock(watcher_slot()) = None;
    if let Some(mut server) = lock(server_slot()).take() {
        server.stop();
    }
    // The roster described sessions as one server saw them; a later server is a
    // different view, so it must not inherit this one.
    *lock(roster_slot()) = None;
}

pub struct DshSource;

impl Default for DshSource {
    fn default() -> Self {
        Self::new()
    }
}

impl DshSource {
    pub fn new() -> Self {
        Self
    }

    /// Run `f` against a live server, starting or restarting it as needed.
    ///
    /// The client is rebuilt per call on purpose: a restart lands on a fresh
    /// OS-assigned port, so a memoized client would silently point at a dead
    /// listener.
    ///
    /// **The lock is released before `f` runs.** It guards the `Option<DshServer>`
    /// — the start / restart / port handoff — and nothing about an in-flight RPC
    /// needs it: a [`DshClient`] is just a port plus an HTTP client, and `dsh web`
    /// answers concurrent requests. Holding it across the call instead made every
    /// dsh RPC in the process serial, so the `session.history` behind the conversation
    /// panel queued behind the 3s roster poll — measured at 4.15s for a call that costs
    /// 50ms, and worse than one poll's worth because `std`'s mutex lets a later
    /// poller barge past a waiting reader (`tests/dsh_read_starvation.rs`).
    ///
    /// The narrow race this opens: another thread may restart the server while
    /// `f` is on the wire, and that call then fails against a dead port. That is
    /// the same outcome the call had before — the restart happens precisely
    /// because the server died under it — and the next call rebuilds its client
    /// off the new port.
    pub(crate) fn with_client<T>(
        &self,
        f: impl FnOnce(&DshClient) -> Result<T, String>,
    ) -> Result<T, String> {
        let client = {
            let mut guard = lock(server_slot());

            let started = match guard.as_mut() {
                Some(server) => server.ensure_alive(),
                None => Self::start_server().map(|server| *guard = Some(server)),
            };
            match &started {
                Ok(()) => *lock(start_failure_slot()) = None,
                Err(e) => {
                    *lock(start_failure_slot()) = Some((std::time::Instant::now(), e.clone()))
                }
            }
            started?;

            let server = guard.as_ref().expect("server started above");
            Self::ensure_watcher(server.port(), server.launch_token());
            server.client()?
        };

        f(&client)
    }

    /// Adopt or launch the process-global `dsh web`.
    fn start_server() -> Result<DshServer, String> {
        let binary = crate::dsh_server::discover()
            .ok_or_else(|| "dsh is not installed (npm i -g @deepseek-ai/dsh)".to_string())?;
        // Root the server at the harness home rather than a project:
        // observation spans every workspace, and a server rooted in a
        // directory that later disappears would fail to restart.
        let cwd = crate::session::real_home_dir()
            .ok_or_else(|| "cannot determine home dir".to_string())?;
        let server = DshServer::connect_or_start(&binary, &cwd)?;
        crate::log_debug(&format!(
            "dsh source: connected persistent dsh web pid={} port={}",
            server.pid(),
            server.port()
        ));
        // Converge on this one server: an idle leftover would keep every session
        // it loaded locked against it. Off-thread, since each probe is a
        // `session/list` and the caller holds the server slot.
        let keep = server.pid();
        std::thread::spawn(move || crate::dsh_server::retire_idle_orphans(keep));
        Ok(server)
    }

    /// The recent start failure a roster scan should report instead of trying
    /// again, if one is younger than [`START_FAILURE_BACKOFF`].
    fn backed_off_start_failure() -> Option<String> {
        start_backoff_message(lock(start_failure_slot()).as_ref())
    }

    /// One `session/page` of a session's log.
    ///
    /// `before_seq` walks backwards through the history (absent = the tail page,
    /// which additionally carries the in-flight partial); `max_messages` is
    /// dsh's own unit — whole append-origin messages *and every raw event they
    /// own*, chunks included. That is the reason [`history_with`] folds pages
    /// onto a cache rather than asking for the whole thing on every poll.
    ///
    /// 0.1.2 replaced the standalone `session.history` read with a paged one
    /// anchored to a `throughSeq` the *follow stream* hands out, so this asks
    /// the watcher for that cut first — see
    /// [`crate::dsh_events::DshEventWatcher::cursor_for_history`]. No cursor
    /// means no read: a guessed cut either truncates the history (too low) or is
    /// refused outright (too high).
    fn fetch_history(
        &self,
        id: &str,
        before_seq: Option<i64>,
        max: Option<usize>,
    ) -> Result<Value, String> {
        self.fetch_history_within(id, before_seq, max, HISTORY_CURSOR_TIMEOUT)
    }

    /// [`Self::fetch_history`] with an explicit cursor budget — see
    /// [`SPEND_CURSOR_TIMEOUT`].
    fn fetch_history_within(
        &self,
        id: &str,
        before_seq: Option<i64>,
        max: Option<usize>,
        cursor_budget: Duration,
    ) -> Result<Value, String> {
        let through = self.history_cursor(id, cursor_budget)?;
        let mut request = json!({
            "address": crate::dsh_events::session_address(id),
            "throughSeq": through,
        });
        if let Some(before) = before_seq {
            request["beforeSeq"] = json!(before);
        }
        if let Some(n) = max {
            request["maxMessages"] = json!(n);
        }
        self.with_client(|client| {
            client
                .call("session/page", json!({ "request": request }))
                .map_err(Into::into)
        })
    }

    /// The log cut this session's pages are read against.
    ///
    /// Touching the client first is deliberate: the watcher only exists once a
    /// server does, and the cursor only exists once that watcher has a follow
    /// stream open on this session.
    fn history_cursor(&self, id: &str, budget: Duration) -> Result<u64, String> {
        self.with_client(|_| Ok(()))?;
        let watcher = lock(watcher_slot());
        let watcher = watcher
            .as_ref()
            .ok_or_else(|| "dsh: no event watcher to read a history cursor from".to_string())?;
        watcher
            .cursor_for_history(id, budget)
            .ok_or_else(|| format!("dsh: {id} published no history cursor"))
    }

    /// Turn the image references in one session's records into renderable store
    /// paths (see [`crate::dsh_attachments::resolve_image_blocks`]).
    ///
    /// The fetch is `session/attachment`, which answers only for an attachment
    /// the named session's log references — so this cannot be turned into a
    /// read of arbitrary attachments by handing it another session's id. It runs
    /// at most once per image ever, since the bytes then live in the store.
    fn resolve_images(&self, session_id: &str, records: &mut [Value]) {
        crate::dsh_attachments::resolve_image_blocks(records, |attachment_id| {
            let answer = self
                .with_client(|client| {
                    client
                        .call(
                            "session/attachment",
                            json!({ "request": { "sessionId": session_id, "attachmentId": attachment_id } }),
                        )
                        .map_err(Into::into)
                })
                .ok()?;
            let data = answer.get("data")?.as_str()?;
            base64::engine::general_purpose::STANDARD.decode(data).ok()
        });
    }

    /// The session roster, shared across simultaneous scans.
    ///
    /// Fleet scans the roster from several places at once — the registry watch
    /// loop, the desktop's rescan, and one per scan-bearing `fleet serve` route.
    /// Each used to mean its own `session/list`, which is fine against a fast dsh
    /// and ruinous against a slow one: a frontend polling faster than the call
    /// completes queues scans without bound (measured through `fleet serve` with
    /// a 5s dsh: `/sessions` 61s, `/health` 26–29s behind the pile).
    ///
    /// So a scan either reuses an answer younger than [`ROSTER_TTL`], or — when
    /// another scan is already fetching — waits for that flight and reuses its
    /// answer. N simultaneous scans cost one call. The roster cannot freeze:
    /// every `$events` list change drops the cache ([`invalidate_roster`]), and
    /// an answer that was in flight across such a drop is returned but not
    /// cached.
    ///
    /// Only the roster takes this path. Interactive reads (`session.history`,
    /// `dsh_token_breakdown`) go straight to [`with_client`] as before: making
    /// them queue behind a scan's in-flight call is the very thing this module
    /// just stopped doing.
    ///
    /// [`with_client`]: Self::with_client
    fn roster(&self) -> Result<Value, String> {
        if let Some(fresh) = Self::fresh_roster() {
            return Ok(fresh);
        }

        let _flight = lock(roster_fetch_slot());
        // Another scan's flight may have landed while this one queued for it.
        if let Some(fresh) = Self::fresh_roster() {
            return Ok(fresh);
        }
        if let Some(e) = Self::backed_off_start_failure() {
            return Err(e);
        }
        if let Some(e) = restart_in_flight_message(
            WEDGE_RESTART_IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst),
        ) {
            return Err(e);
        }
        if let Some(e) = stall_backoff_message(lock(roster_stall_slot()).as_ref()) {
            return Err(e);
        }

        let started = std::time::Instant::now();
        let generation = ROSTER_GENERATION.load(std::sync::atomic::Ordering::SeqCst);
        // Taken before the call, so a session created mid-flight leaves the
        // stored stamp behind the tree and the next scan refetches.
        let stamp = sessions_tree_stamp();
        let value = self
            .with_client(|client| {
                client
                    .call("session/list", json!({ "_request": {} }))
                    .map_err(Into::into)
            })
            .inspect_err(|e| {
                if started.elapsed() >= ROSTER_STALL_THRESHOLD {
                    Self::handle_roster_stall(e);
                }
            })?;
        *lock(roster_stall_slot()) = None;
        ROSTER_STALL_STREAK.store(0, std::sync::atomic::Ordering::SeqCst);
        // Checked under the slot lock, so an invalidation either lands before
        // this check (and the answer is not cached) or after the store (and
        // clears it).
        let mut slot = lock(roster_slot());
        if ROSTER_GENERATION.load(std::sync::atomic::Ordering::SeqCst) == generation {
            *slot = Some((std::time::Instant::now(), value.clone()));
            *lock(&ROSTER_DIR_STAMP) = stamp;
        }
        Ok(value)
    }

    /// A `session/list` stalled on a live server: back roster scans off, and
    /// restart it only after [`WEDGE_STALL_STREAK`] stalls in a row, at most
    /// once per [`WEDGE_RESTART_INTERVAL`].
    ///
    /// Never while a dsh session is mid-turn: every turn runs inside that one
    /// process, so a restart kills them all. On 2026-10-30 one landed 13s after
    /// a session raised `ask_user_question`, and the card died with the turn. A
    /// stalled roster costs a stale task list; a killed turn costs the work.
    fn handle_roster_stall(error: &str) {
        let in_turn = lock(watcher_slot())
            .as_ref()
            .map(DshEventWatcher::sessions_in_turn)
            .unwrap_or_default();
        if !in_turn.is_empty() {
            crate::log_debug(&format!(
                "dsh source: session/list stalled but {} session(s) mid-turn ({}), backing roster scans off instead of restarting: {error}",
                in_turn.len(),
                in_turn.join(", ")
            ));
            *lock(roster_stall_slot()) = Some((std::time::Instant::now(), error.to_string()));
            return;
        }
        let streak = ROSTER_STALL_STREAK.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
        if !stall_streak_warrants_restart(streak) {
            crate::log_debug(&format!(
                "dsh source: session/list stalled ({streak}/{WEDGE_STALL_STREAK} before a restart), backing roster scans off: {error}"
            ));
            *lock(roster_stall_slot()) = Some((std::time::Instant::now(), error.to_string()));
            return;
        }
        let mut last_restart = lock(wedge_restart_slot());
        if !wedge_restart_due(*last_restart) {
            crate::log_debug(&format!(
                "dsh source: session/list stalled again, backing roster scans off: {error}"
            ));
            *lock(roster_stall_slot()) = Some((std::time::Instant::now(), error.to_string()));
            return;
        }
        *last_restart = Some(std::time::Instant::now());
        drop(last_restart);

        // Restart off this thread: the caller is a scan, and a restart takes
        // tens of seconds (see `WEDGE_RESTART_IN_FLIGHT`).
        use std::sync::atomic::Ordering;
        if WEDGE_RESTART_IN_FLIGHT.swap(true, Ordering::SeqCst) {
            return;
        }
        let error = error.to_string();
        let spawned = std::thread::Builder::new()
            .name("dsh-wedge-restart".into())
            .spawn(move || {
                Self::restart_wedged_server(&error);
                WEDGE_RESTART_IN_FLIGHT.store(false, Ordering::SeqCst);
            });
        if let Err(e) = spawned {
            crate::log_debug(&format!("dsh source: could not spawn the wedge restart thread: {e}"));
            WEDGE_RESTART_IN_FLIGHT.store(false, Ordering::SeqCst);
        }
    }

    /// Restart the `dsh web` whose `session/list` stalled with `error`.
    fn restart_wedged_server(error: &str) {
        let mut guard = lock(server_slot());
        let Some(server) = guard.as_mut() else {
            return;
        };
        crate::log_debug(&format!(
            "dsh source: session/list stalled on live dsh web pid={}, restarting it: {error}",
            server.pid()
        ));
        match server.restart() {
            Ok(()) => {
                crate::log_debug(&format!(
                    "dsh source: restarted wedged dsh web, now pid={} port={}",
                    server.pid(),
                    server.port()
                ));
                *lock(roster_stall_slot()) = None;
                ROSTER_STALL_STREAK.store(0, std::sync::atomic::Ordering::SeqCst);
                // The old server's roster described a process that is gone.
                *lock(roster_slot()) = None;
            }
            Err(e) => {
                crate::log_debug(&format!("dsh source: wedge restart failed: {e}"));
                *lock(start_failure_slot()) = Some((std::time::Instant::now(), e));
            }
        }
    }

    /// The cached roster, if it is younger than [`ROSTER_TTL`].
    fn fresh_roster() -> Option<Value> {
        let cached = lock(roster_slot())
            .as_ref()
            .filter(|(at, _)| at.elapsed() < ROSTER_TTL)
            .map(|(_, value)| value.clone())?;
        // Checked only on a hit: a miss is about to ask dsh anyway.
        if *lock(&ROSTER_DIR_STAMP) != sessions_tree_stamp() {
            return None;
        }
        Some(cached)
    }

    /// Point the downlink follower at the server on `port` with `launch_token`,
    /// replacing one that follows a previous server.
    ///
    /// Both have to match: `DshServer::restart` usually lands on the remembered
    /// port again, so a port-only check kept a crash-restarted server's
    /// follower on the old token, whose cookie the new process rejects.
    ///
    /// Called from inside [`with_client`], so the lock order is always
    /// server-then-watcher; nothing takes them the other way round.
    ///
    /// [`with_client`]: Self::with_client
    fn ensure_watcher(port: u16, launch_token: &str) {
        if WATCHER_DISABLED.load(std::sync::atomic::Ordering::Relaxed) {
            return;
        }
        let mut guard = lock(watcher_slot());
        if guard
            .as_ref()
            .is_some_and(|w| w.follows(port, launch_token))
        {
            return;
        }
        // Assigning drops the old watcher, which stops its follower thread. Its
        // live view goes with it: those phases belong to sessions as seen by a
        // server that no longer exists.
        *guard = Some(DshEventWatcher::start(port, launch_token));
    }

    /// The port Fleet's `dsh web` instance is listening on, or `None` before
    /// the first RPC starts it. Diagnostics, and how the tests drive a turn
    /// through the same server this source observes.
    pub fn server_port(&self) -> Option<u16> {
        lock(server_slot()).as_ref().map(DshServer::port)
    }

    /// The launch token that instance announced, or `None` before the first RPC
    /// starts it. The companion of [`Self::server_port`]: since 0.1.2 a port
    /// alone cannot build a client, because `/api` admits only the cookie this
    /// token buys.
    pub fn server_launch_token(&self) -> Option<String> {
        lock(server_slot())
            .as_ref()
            .map(|s| s.launch_token().to_string())
    }

    /// The launcher pid, or 0 when the server is not up. Reported as a dsh
    /// session's pid — see [`DshServer::pid`] for why it is shared.
    fn server_pid() -> u32 {
        lock(server_slot())
            .as_ref()
            .map(DshServer::pid)
            .unwrap_or(0)
    }

    /// The phase the downlinks report for `session_id`, if any is fresh.
    fn live_phase(&self, session_id: &str) -> Option<SessionStatus> {
        lock(watcher_slot())
            .as_ref()
            .and_then(|w| w.phase_of(session_id))
    }

    /// When the sockets last saw an event for this session — the activity clock
    /// [`overlay_activity`] folds over the poll's `updatedAt`.
    fn live_activity_ms(&self, session_id: &str) -> Option<u64> {
        lock(watcher_slot())
            .as_ref()
            .and_then(|w| w.last_event_at_ms(session_id))
    }

    /// Strip the `dsh://` scheme off a session URI.
    ///
    /// `pub(crate)` for [`crate::dsh_cost`], which namespaces its frozen metered
    /// prices by session id.
    pub(crate) fn session_id_of(path: &str) -> Option<&str> {
        path.strip_prefix(DSH_URI_PREFIX).filter(|s| !s.is_empty())
    }

    /// Point an existing session at a model, when the caller named one.
    ///
    /// Also the step that makes resume work: a session written by another
    /// process is cold to this server until something touches it, and
    /// `session/selectModel` loads it (verified against a session created by a
    /// different `dsh web` instance).
    pub(crate) fn select_model(
        client: &DshClient,
        session_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
    ) -> Result<(), String> {
        let Some((spec, effort)) = resolve_selection(model, effort, || {
            Self::current_model_for(client, session_id)
        }) else {
            return Ok(());
        };
        let Some((provider, model)) = split_model(&spec) else {
            return Ok(());
        };
        let mut payload = json!({
            "sessionId": session_id,
            "provider": provider,
            "model": model,
        });
        if let Some(effort) = effort {
            payload["reasoningEffort"] = json!(effort);
        }
        client
            .call("session/selectModel", json!({ "request": payload }))
            .map(|_| ())
            .map_err(Into::into)
    }

    /// The model a session is on when the caller names only an effort.
    ///
    /// `session/selectModel` insists on `provider` + `model`, so an effort-only
    /// request has to be completed with the model the session would run on
    /// anyway. Two sources, in order:
    ///
    /// 1. The route Fleet last saw in this session's own log
    ///    ([`known_model`]) — exact, but only present once this process has
    ///    read the session's history (a resume from a card that was opened).
    /// 2. dsh's default selection from `session/modelCatalog`. Exact for a
    ///    brand-new session (that is precisely the model dsh will mount) and
    ///    the only answer available for a cold resume; it is what
    ///    `session/models` would also say, without that RPC's side effect of
    ///    attaching an agent to the session for good.
    ///
    /// `None` when neither answers, in which case the effort is dropped — as
    /// it always was — rather than guessed.
    fn current_model_for(client: &DshClient, session_id: &str) -> Option<String> {
        if let Some(spec) = known_model(session_id) {
            return Some(spec);
        }
        let value = client.call("session/modelCatalog", json!({})).ok()?;
        let spec = parse_model_catalog(&value).default_spec;
        if spec.is_none() {
            crate::log_debug(&format!(
                "dsh select_model: effort given for {session_id} but no model is known and \
                 the catalogue names no default — effort not applied"
            ));
        }
        spec
    }

    /// Hand a prompt to a session. Returns once dsh has admitted the turn, not
    /// when it finishes — completion arrives on the mux as `turn/end`.
    ///
    /// The content is built by [`crate::dsh_attachments::prompt_content`], which
    /// lifts any attached images out of the composer's `Context files:` block
    /// into real image parts: a path alone never reaches dsh's model, since dsh
    /// admits images only as content parts on this call. A deployment that
    /// refuses those images (a text-only model route, an over-limit batch) gets
    /// the prompt again as plain text rather than losing the turn — see
    /// [`crate::dsh_attachments::send_with_text_fallback`].
    pub(crate) fn prompt(client: &DshClient, session_id: &str, prompt: &str) -> Result<(), String> {
        Self::prompt_in_mode(client, session_id, prompt, "queue")
    }

    /// `session/prompt` with an explicit inbox mode. `"queue"` lands in dsh's
    /// `next-turn` lane (read once the running turn ends); `"steer"` lands in
    /// `next-step` (read at the next step boundary, and wakes an idle agent).
    fn prompt_in_mode(
        client: &DshClient,
        session_id: &str,
        prompt: &str,
        mode: &str,
    ) -> Result<(), String> {
        crate::dsh_attachments::send_with_text_fallback(prompt, |content| {
            client
                .call(
                    "session/prompt",
                    json!({
                        "request": {
                            // 0.1.2 persists a client-minted id on the exact
                            // accepted user message (`SessionPromptRequest
                            // .requestId`), and refuses the call without it.
                            // Fleet never has to correlate it back — the turn's
                            // outcome arrives on the mux — so a fresh v4 per
                            // send is all this needs.
                            "requestId": uuid::Uuid::new_v4().to_string(),
                            "sessionId": session_id,
                            "mode": mode,
                            "content": content,
                        }
                    }),
                )
                .map(|_| ())
        })
        .map_err(Into::into)
    }

    /// Hand a follow-up to a session that may be mid-turn.
    ///
    /// Fleet's own follow-up queue (`pending_message`) exists because a claude
    /// or codex turn cannot take input until it ends. A dsh session can, so the
    /// message goes straight to dsh instead.
    ///
    /// It is sent as `"steer"`, not `"queue"`: `"queue"` parks it in dsh's
    /// `next-turn` lane, which a long turn does not read until it ends — a
    /// follow-up sent during a 40-minute download sat unread for the whole
    /// turn while the UI said "read once the current tool finishes". `"steer"`
    /// is the `next-step` lane dsh's own background-job notices use: absorbed
    /// at the next step boundary without aborting the running tool, a turn
    /// does not end while it is non-empty, and it wakes an idle agent.
    pub(crate) fn send_follow_up(&self, session_id: &str, text: &str) -> Result<(), String> {
        let id = Self::session_id_of(session_id).unwrap_or(session_id);
        if id.is_empty() {
            return Err("dsh follow-up: session_id is required".into());
        }
        self.with_session_writer(|client| Self::prompt_in_mode(client, id, text, "steer"))
    }

    /// [`Self::with_client`] for a call that writes to a session. dsh refuses it
    /// with `session/writer-held` while another `dsh web` has the session
    /// loaded, and only that process exiting releases it; when the holder is a
    /// leftover no Fleet owns, retire it and try once more. On 2026-10-30 such a
    /// leftover made every answer to a parked dsh card fail.
    fn with_session_writer<T>(
        &self,
        f: impl Fn(&DshClient) -> Result<T, String>,
    ) -> Result<T, String> {
        match self.with_client(&f) {
            Err(e) if is_writer_held(&e) => {
                let retired = crate::dsh_server::retire_idle_orphans(Self::server_pid());
                crate::log_debug(&format!(
                    "dsh source: {e}; retired {retired} idle ownerless dsh web server(s)"
                ));
                if retired == 0 {
                    return Err(format!(
                        "{e} (another dsh web process has this session open and could not be retired)"
                    ));
                }
                self.with_client(&f)
            }
            other => other,
        }
    }

    /// Receive every raw follow item of `session_id` until the handle drops
    /// (see [`crate::dsh_events::LiveView::tap`]). Brings the server and its
    /// follower up first: the tap registry lives on the watcher.
    pub(crate) fn tap(
        &self,
        session_id: &str,
        tap: crate::dsh_events::RawItemTap,
    ) -> Result<crate::dsh_events::TapHandle, String> {
        self.with_client(|_| Ok(()))?;
        lock(watcher_slot())
            .as_ref()
            .map(|w| w.tap(session_id, tap))
            .ok_or_else(|| "dsh: no event watcher to tap".to_string())
    }

    /// The route and effort the roster reports for `session_id` — what its
    /// last request went out with — or `None` when the roster does not list
    /// it. Falls back to what this process last read from the session's own
    /// log, then to Fleet's launch note.
    pub(crate) fn session_selection(&self, session_id: &str) -> RosterSelection {
        let from_roster = self.roster().ok().and_then(|roster| {
            roster
                .get("items")
                .and_then(Value::as_array)?
                .iter()
                .find(|item| item.get("sessionId").and_then(Value::as_str) == Some(session_id))
                .and_then(|item| roster_selection(item.get("projections").unwrap_or(&Value::Null)))
        });
        let route = from_roster
            .as_ref()
            .and_then(|s| s.route.clone())
            .or_else(|| known_model(session_id))
            .or_else(|| crate::launch_spec::model_of(session_id));
        let effort = from_roster
            .as_ref()
            .and_then(|s| s.effort.clone())
            .or_else(|| known_effort(session_id))
            .or_else(|| crate::launch_spec::effort_of(session_id));
        RosterSelection { route, effort }
    }

    /// dsh's `agent-default-model` selection — the model a session mounts when
    /// nobody names one — as `(provider/model, effort)`.
    pub(crate) fn default_selection(client: &DshClient) -> Result<RosterSelection, String> {
        let value = client
            .call("session/modelCatalog", json!({}))
            .map_err(String::from)?;
        let cat = parse_model_catalog(&value);
        Ok(RosterSelection {
            route: cat.default_spec,
            effort: cat.default_effort,
        })
    }

    /// Arrange for `on_exit` to fire when `session_id`'s turn ends.
    ///
    /// Returns a handle that fires it with `false` if the caller never gets the
    /// turn started — registering *before* prompting is what closes the race
    /// where a very short turn ends before the callback is in place.
    fn arm_turn_end(session_id: &str, on_exit: Box<dyn FnOnce(bool) + Send>) -> ArmedCallback {
        let cell: ArmedCallback = Arc::new(Mutex::new(Some(on_exit)));
        let for_watcher = cell.clone();
        let fired = move |ok: bool| {
            if let Some(cb) = lock(&for_watcher).take() {
                cb(ok);
            }
        };
        match lock(watcher_slot()).as_ref() {
            Some(watcher) => watcher.on_turn_end(session_id, Box::new(fired)),
            // No follower means no completion signal will ever arrive; say so
            // now rather than leaving the caller's slot held forever.
            None => fired(false),
        }
        cell
    }
}

/// A `on_exit` callback that has been handed to the watcher but can still be
/// reclaimed by the caller if the turn never starts. Whoever takes it first runs
/// it, so it fires exactly once.
type ArmedCallback = Arc<Mutex<Option<Box<dyn FnOnce(bool) + Send>>>>;

// PRD/TASKS.md injection for dsh lives in `dsh-plugin/index.js`, fed by
// `fleet dsh-context` (see [`crate::dsh_plugin`]). It used to be prepended to
// the prompt here, which made it part of a `source.kind = "user"` message —
// and dsh's session-title provider frames the first such message for its title
// model under a hard 4096-byte budget that rejects rather than truncates. The
// plan block alone runs 4.7-5.3 KB, so every Fleet-spawned dsh session lost its
// LLM title and was named `<system-reminder> The workspace `TASKS.m` instead.
// A plugin-sourced message reaches the same request without being an eligible
// title message.

/// The agent preset a new session in `workspace_path` should be created under,
/// or `None` to let dsh mount its own default.
///
/// Only the chat workspace asks for one: dsh loads `$DSH_HOME/AGENTS.md` — where
/// Fleet writes its engineering doctrine — unconditionally, and `session/create`
/// carries no per-session instruction knob, so the preset is the only seam (see
/// [`crate::dsh_chat_preset`]). `agentPresets/list` to learn the deployment's
/// own default, `agentPresets/read` to get its composition text, then Fleet
/// re-declares `fleet-chat` from it in the watched patch file.
///
/// The preset is only named once the roster offers it. dsh activates a patched
/// declaration asynchronously, and naming a preset it has not registered yet is
/// not a soft miss: `session/create` fails outright with
/// `agent-preset/not-found`, which is exactly how every chat spawn broke when
/// dsh 0.2 stopped reading the old preset directory. So a changed declaration
/// is followed by re-listing until it appears, bounded by
/// [`CHAT_PRESET_ACTIVATION_WAIT`].
///
/// `call` is a parameter so the orchestration is testable without a live server,
/// the same way [`history_with`] takes its `fetch`.
///
/// Every failure degrades to `None` — a chat session that carries the doctrine
/// is worse than one that doesn't, but no session at all is worse than both, and
/// the chat brief still wins on precedence (dsh renders the project file after
/// the user-global one and tells the model the specific file takes precedence).
fn resolve_chat_preset<F>(workspace_path: &str, call: F) -> Option<String>
where
    F: Fn(&str, Value) -> Result<Value, String>,
{
    resolve_chat_preset_within(workspace_path, call, CHAT_PRESET_ACTIVATION_WAIT)
}

/// How long a chat spawn waits for a just-written declaration to show up on
/// the roster. Measured on dsh 0.2.1-rc.2: a few seconds, most of it the patch
/// watcher's debounce plus mounting the composition.
const CHAT_PRESET_ACTIVATION_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Interval between roster re-reads while waiting for activation.
const CHAT_PRESET_POLL: std::time::Duration = std::time::Duration::from_millis(300);

fn resolve_chat_preset_within<F>(
    workspace_path: &str,
    call: F,
    wait: std::time::Duration,
) -> Option<String>
where
    F: Fn(&str, Value) -> Result<Value, String>,
{
    if !crate::dsh_chat_preset::wants_chat_preset(workspace_path) {
        return None;
    }
    let listed = call("agentPresets/list", json!({}))
        .inspect_err(|e| log_chat_preset_skip(&format!("agentPresets/list failed: {e}")))
        .ok()?;
    let source_id = crate::dsh_chat_preset::default_preset_id(&listed).or_else(|| {
        log_chat_preset_skip("agentPresets/list reported no usable default preset");
        None
    })?;
    let read = call("agentPresets/read", json!({ "agentPreset": source_id }))
        .inspect_err(|e| log_chat_preset_skip(&format!("agentPresets/read failed: {e}")))
        .ok()?;
    let composition = read.get("content").and_then(Value::as_str).or_else(|| {
        log_chat_preset_skip("agentPresets/read answered without a composition");
        None
    })?;
    let changed = crate::dsh_chat_preset::ensure_chat_preset(composition)
        .inspect_err(|e| log_chat_preset_skip(e))
        .ok()?;
    let offered = |list: &Value| crate::dsh_chat_preset::roster_offers_chat_preset(list);
    if !changed && offered(&listed) {
        return Some(crate::dsh_chat_preset::CHAT_PRESET_ID.to_string());
    }
    let deadline = std::time::Instant::now() + wait;
    loop {
        if let Ok(list) = call("agentPresets/list", json!({})) {
            if offered(&list) {
                return Some(crate::dsh_chat_preset::CHAT_PRESET_ID.to_string());
            }
        }
        if std::time::Instant::now() >= deadline {
            log_chat_preset_skip(&format!(
                "{} not on the roster {}s after declaring it",
                crate::dsh_chat_preset::CHAT_PRESET_ID,
                wait.as_secs()
            ));
            return None;
        }
        std::thread::sleep(CHAT_PRESET_POLL);
    }
}

/// Say why a chat session is about to run with the doctrine loaded. Silent
/// degradation here is exactly the failure the preset exists to prevent, so it
/// is never swallowed.
fn log_chat_preset_skip(reason: &str) {
    eprintln!(
        "fleet dsh: chat preset unavailable, session keeps the default composition — {reason}"
    );
}

/// Split Fleet's single `model` string into dsh's `provider` + `model` pair.
///
/// dsh addresses a model as two fields, Fleet's [`SpawnSpec`] carries one
/// string, so the first `/` separates them: `openrouter/anthropic/claude-haiku-4.5`
/// → provider `openrouter`, model `anthropic/claude-haiku-4.5`. A string with no
/// `/` names no provider and is ignored, leaving the session on the model the
/// harness itself is configured with.
///
/// [`SpawnSpec`]: crate::agent_source::SpawnSpec
fn split_model(model: &str) -> Option<(&str, &str)> {
    let (provider, rest) = model.trim().split_once('/')?;
    if provider.is_empty() || rest.is_empty() {
        return None;
    }
    Some((provider, rest))
}

/// What `session/selectModel` should be told, given what the caller named.
///
/// * model named → that spec, with the effort if one was named too;
/// * effort only → `current()`'s spec (the model the session is on or will
///   mount) with the effort, or nothing when it cannot be resolved;
/// * neither → nothing: dsh's own default applies, no RPC.
///
/// Blank strings count as absent — the launchers send `""` for "inherit".
/// Pure, so the effort-only branch (the one that used to be dropped on the
/// floor because `selectModel` needs a model) is unit-testable without a
/// server.
fn resolve_selection(
    model: Option<&str>,
    effort: Option<&str>,
    current: impl FnOnce() -> Option<String>,
) -> Option<(String, Option<String>)> {
    fn clean(s: Option<&str>) -> Option<&str> {
        s.map(str::trim).filter(|s| !s.is_empty())
    }
    let effort = clean(effort).map(str::to_string);
    match (clean(model), effort) {
        (Some(model), effort) => Some((model.to_string(), effort)),
        (None, Some(effort)) => current().map(|spec| (spec, Some(effort))),
        (None, None) => None,
    }
}

/// Whether a dsh error is the refusal of a session write held by another server.
fn is_writer_held(error: &str) -> bool {
    error.contains("session/writer-held")
}

/// dsh's own id shape. Fleet mints one when the caller did not pre-assign an id,
/// and prefixes a bare one so every dsh session id looks the same on the wire.
fn normalize_session_id(id: Option<&str>) -> String {
    match id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) if id.starts_with("session-") => id.to_string(),
        Some(id) => format!("session-{id}"),
        None => format!("session-{}", uuid::Uuid::new_v4()),
    }
}

/// Read a token count out of a `session/list` projections block.
fn projection_u64(projections: &Value, key: &str, field: &str) -> u64 {
    projections
        .get("values")
        .and_then(|v| v.get(key))
        .and_then(|v| v.get(field))
        .and_then(Value::as_u64)
        .unwrap_or(0)
}

/// The route and effort a roster item names, if it names either.
#[derive(Debug, Default, Clone, PartialEq)]
pub(crate) struct RosterSelection {
    /// `provider/model`, on the same shape [`known_model`] produces.
    pub(crate) route: Option<String>,
    pub(crate) effort: Option<String>,
}

/// Read `projections.values.modelSelection` off one roster item.
///
/// dsh publishes two selections: `lastUsed` — what the most recent request
/// actually went out with — and `next`, what the following turn is configured
/// to use. `lastUsed` wins, because the card is a report of what this session
/// *is*, and for a running session that is the model generating right now. A
/// session that has never taken a turn has no `lastUsed`, and there `next` is
/// the only honest answer available: it is what will run the moment it does.
fn roster_selection(projections: &Value) -> Option<RosterSelection> {
    let selection = projections
        .get("values")
        .and_then(|v| v.get("modelSelection"))?;
    let pick = |key: &str| selection.get(key).filter(|v| v.is_object());
    let chosen = pick("lastUsed").or_else(|| pick("next"))?;

    let text = |key: &str| {
        chosen
            .get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
    };
    let route = match (text("provider"), text("model")) {
        (Some(provider), Some(model)) => Some(format!("{provider}/{model}")),
        _ => None,
    };
    Some(RosterSelection {
        route,
        effort: text("reasoningEffort").map(str::to_string),
    })
}

/// The last thing the agent said, for [`SessionInfo::last_message_preview`] —
/// the line under a session card and under each live subagent card.
///
/// dsh's `turnOutline` projection already holds a per-turn `response` excerpt,
/// so the preview costs nothing extra: the alternative is fetching a
/// transcript per session, and the roster carries 430 of them on this machine.
/// The excerpt is shorter than the 200 characters Claude's parse keeps and
/// arrives with its own ellipsis, which is a fair trade for not making the
/// roster N times more expensive.
///
/// A session that has not answered yet — and one dsh killed mid-turn — has no
/// `turnOutline` at all, which is why this returns `None` rather than an empty
/// string: the card then shows nothing instead of a blank quote.
fn roster_preview(projections: &Value) -> Option<String> {
    let outline = projections
        .get("values")
        .and_then(|v| v.get("turnOutline"))
        .and_then(Value::as_array)?;
    outline
        .last()?
        .get("response")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
}

/// The card line for a stopped session whose last turn dsh gave up on with a
/// permanent error, or `None` when the turn did not end that way.
///
/// Without this the card keeps quoting the agent's last words ("now re-running
/// the full flow…") and a turn that died on the provider reads as a session
/// that silently stalled — session 46f6d3d5 stopped on OpenRouter's 402
/// `in_flight_budget_exhausted` and looked like a crash. Transient failures are
/// not covered: those become `ServerErrored` and get retried.
fn failure_preview(verdict: &crate::session_probe::TailVerdict) -> Option<String> {
    let crate::session_probe::TailVerdict::Fatal(e) = verdict else {
        return None;
    };
    // Matched on the human message, not on `metadata.reason`
    // (`in_flight_budget_exhausted`): the verdict keeps only the first 200
    // characters of the error, and the reason sits past that cut.
    if e.contains("402") && e.contains("in-flight requests") {
        return Some(
            "OpenRouter 在飞预算耗尽（402）：余额不够覆盖同时进行的请求，充值或等其他会话跑完后再续跑"
                .to_string(),
        );
    }
    Some(format!("API 错误：{e}"))
}

/// A roster item's subagent identity, or `None` when the item is a main
/// session.
///
/// dsh delegates by *spawning a real session*: the child gets its own
/// `~/.dsh/sessions/<cwd>/<childId>/session.v3.jsonl.zstd` and its own
/// `session/list` item, and the only thing marking it as delegated work is the
/// pair of fields read here. Fleet used to read neither, so every dsh subagent
/// landed in the roster as a main session sitting beside its own parent —
/// measured 2026-09-19, 427 dsh sessions on this machine and not one with
/// `is_subagent` set.
///
/// `origin` is the discriminator rather than `parentSessionId` alone: a future
/// origin that also carries a parent (a fork, a resume) must not be silently
/// folded into "subagent" by a presence check.
fn roster_subagent(item: &Value, projections: &Value) -> Option<SubagentIdentity> {
    let origin = item.get("origin").and_then(Value::as_str)?;
    if origin != "subagent" {
        return None;
    }
    let descriptor = projections
        .get("values")
        .and_then(|v| v.get("subagent"))
        .filter(|v| v.is_object());
    let text = |key: &str| {
        descriptor
            .and_then(|d| d.get(key))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let parent_session_id = item
        .get("parentSessionId")
        .and_then(Value::as_str)
        .map(str::to_string);
    // Reads of this child's log must name its parent — see
    // `dsh_events::session_address`.
    if let (Some(child), Some(parent)) = (
        item.get("sessionId").and_then(Value::as_str),
        parent_session_id.as_deref(),
    ) {
        crate::dsh_events::note_subagent(child, parent, text("mode").as_deref());
    }
    Some(SubagentIdentity {
        parent_session_id,
        // dsh has no named agent roster (`agent-loop.agents` ships empty), so
        // the delegation `mode` — `one-shot` today — is the only type-shaped
        // fact there is. It feeds the same ⎇ chip Claude fills with an agent
        // type and Codex with an `agent_role`.
        agent_type: text("mode"),
        agent_description: text("label"),
    })
}

/// The three [`SessionInfo`] fields [`roster_subagent`] fills.
struct SubagentIdentity {
    parent_session_id: Option<String>,
    agent_type: Option<String>,
    agent_description: Option<String>,
}

/// Context-window occupancy from `projections.values.contextPressure`, as the
/// 0..1 fraction [`SessionInfo::context_percent`] carries.
///
/// `pressureTokens` rather than `projectedTokens`: the former is what the
/// retained surface currently weighs, which is the same thing Claude's chip
/// measures (its last turn's input snapshot). The latter includes what the
/// *next* request would add, and a chip that moves before anything has been
/// sent would be reporting a forecast as a fact.
///
/// The denominator comes from dsh rather than from Fleet's
/// [`crate::session::stats::context_window_for_model`] table: dsh knows the
/// window the session is actually configured against, and the table would have
/// to learn every model in an open routing space to guess it.
fn roster_context_percent(projections: &Value) -> Option<f64> {
    let pressure = projections
        .get("values")
        .and_then(|v| v.get("contextPressure"))?;
    let used = pressure.get("pressureTokens").and_then(Value::as_u64)?;
    let window = pressure.get("contextWindow").and_then(Value::as_u64)?;
    (window > 0).then(|| (used as f64 / window as f64).min(1.0))
}

/// Map one `session/list` item onto Fleet's [`SessionInfo`].
///
/// dsh hands over its own projections (title, token usage, context breakdown)
/// already folded, so this is a field rename rather than a transcript parse.
/// Everything Fleet derives from a transcript it does not have here (entrypoint,
/// pid liveness, todos, skills) stays at its default.
/// The roster's `running` bit for one dsh session: `Ok(None)` when the
/// server does not list it. Shares the roster cache with the scanner, so a
/// poller asking about several sessions costs one `session/list` per TTL.
pub(crate) fn session_running(session_id: &str) -> Result<Option<bool>, String> {
    let roster = DshSource::new().roster()?;
    Ok(roster
        .get("items")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .find(|item| item.get("sessionId").and_then(Value::as_str) == Some(session_id))
        .map(|item| item.get("running").and_then(Value::as_bool).unwrap_or(false)))
}

/// Where each dsh session keeps its log directory
/// (`<dsh home>/sessions/<encoded cwd>/<session id>/`), indexed by session id
/// and stamped with when the index was built. Rebuilt on a miss, at most once
/// per [`LOG_INDEX_MIN_AGE`], so sessions without a log do not rescan the tree.
static LOG_INDEX: OnceLock<Mutex<(Option<std::time::Instant>, HashMap<String, PathBuf>)>> =
    OnceLock::new();
const LOG_INDEX_MIN_AGE: Duration = Duration::from_secs(30);

/// `(log path, mtime, len)` → verdict, so an unchanged log is decoded once.
type LogVerdictCache =
    HashMap<String, (PathBuf, std::time::SystemTime, u64, crate::session_probe::TailVerdict)>;
static LOG_VERDICTS: OnceLock<Mutex<LogVerdictCache>> = OnceLock::new();

fn session_log_dir(session_id: &str) -> Option<PathBuf> {
    let index = LOG_INDEX.get_or_init(Default::default);
    let mut index = lock(index);
    if let Some(dir) = index.1.get(session_id) {
        return Some(dir.clone());
    }
    if index.0.is_some_and(|built| built.elapsed() < LOG_INDEX_MIN_AGE) {
        return None;
    }
    let root = crate::session::get_dsh_dir()?.join("sessions");
    let mut map = HashMap::new();
    for cwd in std::fs::read_dir(&root).ok()?.flatten() {
        for dir in std::fs::read_dir(cwd.path()).into_iter().flatten().flatten() {
            if let Some(name) = dir.file_name().to_str() {
                if name.starts_with("session-") {
                    map.insert(name.to_string(), dir.path());
                }
            }
        }
    }
    *index = (Some(std::time::Instant::now()), map);
    index.1.get(session_id).cloned()
}

/// The newest-format log in a session directory: dsh migrates a log forward
/// (`session.v3.jsonl.zstd` → `session.v4.jsonl.zstd`) and leaves the old one.
fn newest_log_in(dir: &std::path::Path) -> Option<PathBuf> {
    std::fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let v: u32 = name.strip_prefix("session.v")?.strip_suffix(".jsonl.zstd")?.parse().ok()?;
            Some((v, e.path()))
        })
        .max_by_key(|(v, _)| *v)
        .map(|(_, p)| p)
}

/// How a dsh session's last turn ended, read off its on-disk log, with the
/// log's mtime (epoch ms). `None` when the session has no readable log.
///
/// The roster carries no turn outcome (none of the `session/list`
/// projections records `turn/end`'s reason), so this is the one place Fleet
/// decodes dsh's private log. It only reads the `turn/*` lines, and caches the
/// verdict per `(path, mtime, len)`: a stopped session's log is decoded once.
/// Measured 2026-10-20 on this machine: the largest log (720 KB zstd, 4.1 MB
/// plain) decodes in ~16 ms.
pub(crate) fn session_log_verdict(session_id: &str) -> Option<(crate::session_probe::TailVerdict, u64)> {
    let path = newest_log_in(&session_log_dir(session_id)?)?;
    let meta = std::fs::metadata(&path).ok()?;
    let mtime = meta.modified().ok()?;
    let mtime_ms = mtime.duration_since(std::time::UNIX_EPOCH).ok()?.as_millis() as u64;
    let cache = LOG_VERDICTS.get_or_init(Default::default);
    if let Some((p, m, l, v)) = lock(cache).get(session_id) {
        if *p == path && *m == mtime && *l == meta.len() {
            return Some((v.clone(), mtime_ms));
        }
    }
    let mut raw = Vec::new();
    {
        use std::io::Read as _;
        let file = std::fs::File::open(&path).ok()?;
        zstd::Decoder::new(file).ok()?.read_to_end(&mut raw).ok()?;
    }
    let content = String::from_utf8_lossy(&raw);
    let lines: Vec<Value> = content
        .lines()
        .filter(|l| l.starts_with(r#"{"type":"turn/"#))
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect();
    let verdict = crate::session_probe::dsh_tail_verdict(&lines);
    lock(cache).insert(session_id.to_string(), (path, mtime, meta.len(), verdict.clone()));
    Some((verdict, mtime_ms))
}

/// A roster row's status before the live overlay. `running` is all the roster
/// knows; for a stopped session whose log was read, a transient failure as the
/// last turn's end reads as `ServerErrored` — the status the auto-resume
/// scheduler's server-error retry keys on, which dsh sessions never reached
/// before (a turn dsh gave up on just sat there as Idle). Rate limits stay Idle:
/// that retry needs a `RateLimitState` dsh's log does not carry.
fn roster_status(running: bool, verdict: Option<&crate::session_probe::TailVerdict>) -> SessionStatus {
    if running {
        SessionStatus::Active
    } else if matches!(verdict, Some(crate::session_probe::TailVerdict::ServerError)) {
        SessionStatus::ServerErrored
    } else {
        SessionStatus::Idle
    }
}

pub(crate) fn session_info_from_list_item(item: &Value) -> Option<SessionInfo> {
    let id = item.get("sessionId").and_then(Value::as_str)?.to_string();
    let workspace_path = item
        .get("cwd")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let updated_at = item.get("updatedAt").and_then(Value::as_u64).unwrap_or(0);
    let running = item
        .get("running")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let projections = item
        .get("projections")
        .cloned()
        .unwrap_or_else(|| json!({}));
    let title = projections
        .get("values")
        .and_then(|v| v.get("title"))
        .and_then(Value::as_str)
        .map(str::to_string);

    // dsh reports the four usage buckets separately; Fleet's "input" total is
    // everything sent to the API, cache re-reads included — the same accounting
    // standard as the other two sources.
    let output = projection_u64(&projections, "tokenUsage", "outputTokens");
    let input = projection_u64(&projections, "tokenUsage", "uncachedInputTokens")
        + projection_u64(&projections, "tokenUsage", "cacheReadTokens")
        + projection_u64(&projections, "tokenUsage", "cacheWriteTokens");

    // Fleet ownership. dsh has no originator channel of its own (every session
    // runs inside one shared server, so there is no per-session environment to
    // stamp), so the spawn note written by `DshSource::spawn` is the only
    // evidence — and the desktop's Tasks list needs *both* fields, not one.
    let fleet_spawned = crate::launch_spec::was_fleet_spawned(&id);
    let entrypoint = fleet_spawned.then(|| {
        crate::launch_spec::entrypoint_of(&id)
            .unwrap_or_else(|| crate::session_launch::NEW_SESSION_ENTRYPOINT.to_string())
    });

    let selection = roster_selection(&projections);
    let subagent = roster_subagent(item, &projections);
    // Only for the sessions the task page labels and the server-error retry may
    // touch (Fleet's own, stopped): a running session's log changes every
    // event, and the roster also lists hundreds of sessions nobody asked Fleet
    // about.
    let verdict = (fleet_spawned && !running)
        .then(|| session_log_verdict(&id))
        .flatten()
        .map(|(v, _)| v);
    let last_turn_end = verdict.as_ref().and_then(crate::session_probe::turn_end_of);

    Some(SessionInfo {
        // The roster *does* name a route, in `modelSelection` — it just took
        // until 2026-09-13 to notice. Preferred over the two older sources
        // because it is present on the very first scan, where reading a
        // session's history ([`known_model`]) only answers once something has
        // opened that session in this process.
        model: selection
            .as_ref()
            .and_then(|s| s.route.clone())
            .or_else(|| known_model(&id)),
        // Same precedence for the effort, over the same two fallbacks: the log
        // header this process has read, then — for a session Fleet spawned with
        // an explicit `--effort` — what Fleet asked for at launch.
        effort: selection
            .as_ref()
            .and_then(|s| s.effort.clone())
            .or_else(|| known_effort(&id))
            .or_else(|| crate::launch_spec::effort_of(&id)),
        // dsh reports no per-message thinking blocks, so the extended-thinking
        // marker stays empty — the effort dial above is the whole story here.
        thinking_level: None,
        id: id.clone(),
        workspace_name: crate::session::workspace_name(&workspace_path),
        workspace_path,
        ai_title: title,
        entrypoint,
        fleet_spawned,
        // `running` is the only liveness bit `session/list` carries. Finer
        // phases (Thinking / Streaming / Executing / Processing) come off the
        // mux downlink and are overlaid by `scan_sessions`.
        status: roster_status(running, verdict.as_ref()),
        total_output_tokens: output,
        total_input_tokens: input,
        context_percent: roster_context_percent(&projections),
        last_activity_ms: updated_at,
        agent_last_activity_ms: updated_at,
        created_at_ms: updated_at,
        jsonl_path: format!("{DSH_URI_PREFIX}{id}"),
        agent_source: "dsh".to_string(),
        last_message_preview: verdict
            .as_ref()
            .and_then(failure_preview)
            .or_else(|| roster_preview(&projections)),
        is_subagent: subagent.is_some(),
        parent_session_id: subagent.as_ref().and_then(|s| s.parent_session_id.clone()),
        agent_type: subagent.as_ref().and_then(|s| s.agent_type.clone()),
        agent_description: subagent.as_ref().and_then(|s| s.agent_description.clone()),
        last_turn_end,
        ..Default::default()
    })
}

/// Bring **one** session's recorded spend up to date, and patch it into `infos`.
///
/// Pricing a session means walking its whole history, so the roster cannot do it
/// for everyone on every poll. It does it for one session per poll instead — the
/// most recently active of those whose roster reading has moved past the figure
/// we hold — which converges the whole roster in as many polls as there are
/// stale sessions, and keeps an actively-running session at most one poll
/// behind.
///
/// Deliberately silent on failure: a card showing a slightly stale figure is a
/// far better outcome than a scan that errors because one session's history was
/// briefly unreadable.
fn refresh_one_stale_spend(
    infos: &mut [SessionInfo],
    roster_updated: &[i64],
    spend: &std::collections::BTreeMap<String, crate::dsh_cost::SessionSpend>,
) {
    let idx = {
        let failed = lock(spend_failures());
        pick_stale_spend(infos, roster_updated, spend, &failed)
    };
    let Some(idx) = idx else {
        return;
    };
    let updated = roster_updated[idx];
    let tokens = infos[idx].total_output_tokens;
    let info = &mut infos[idx];
    match crate::dsh_cost::refresh_session_spend(&info.jsonl_path, updated, tokens) {
        Ok(fresh) => {
            info.total_cost_usd = fresh.usd.unwrap_or(0.0);
            lock(spend_failures()).remove(&info.id);
        }
        Err(e) => {
            // Remember the exact reading this failed at, so the next poll does
            // not pick the same session again. Without this the pick is a closed
            // loop: a failed refresh writes no cache entry, so
            // `spend_is_current` stays false and the same session is chosen
            // forever. Measured on 2026-09-10: one session that never published
            // a history cursor was retried 14472 times over 36 hours, each
            // attempt burning the full cursor budget — which is what made the
            // dsh poll tick cost 5–9s and starve every other rescan.
            //
            // The token count is part of the key for the same reason it is part
            // of `spend_is_current`: a session generating through a failure has
            // genuinely changed and deserves another attempt. That does mean a
            // permanently unreadable session still retries while it generates —
            // bounded, since it is one attempt per poll and only while tokens
            // are actually moving.
            lock(spend_failures()).insert(info.id.clone(), (updated, tokens));
            crate::log_debug(&format!("dsh spend refresh {}: {e}", info.id));
        }
    }
}

/// Sessions whose last re-price attempt failed, and the `(updatedAt, output
/// tokens)` reading it failed at. Process-memory only: a restart, or the session
/// generating anything more, is enough to earn another attempt.
static SPEND_FAILURES: OnceLock<Mutex<std::collections::HashMap<String, (i64, u64)>>> =
    OnceLock::new();

fn spend_failures() -> &'static Mutex<std::collections::HashMap<String, (i64, u64)>> {
    SPEND_FAILURES.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Which session to re-price this poll, if any: the most recently persisted one
/// whose recorded spend predates its current reading **and** that we have not
/// already failed to price at that same reading. Pure, so the choice is testable
/// without a server.
fn pick_stale_spend(
    infos: &[SessionInfo],
    roster_updated: &[i64],
    spend: &std::collections::BTreeMap<String, crate::dsh_cost::SessionSpend>,
    failed: &std::collections::HashMap<String, (i64, u64)>,
) -> Option<usize> {
    infos
        .iter()
        .enumerate()
        .filter(|(i, info)| {
            let reading = (
                roster_updated.get(*i).copied().unwrap_or_default(),
                info.total_output_tokens,
            );
            !crate::dsh_cost::spend_is_current(spend.get(&info.id), reading.0, reading.1)
                && failed.get(&info.id) != Some(&reading)
        })
        .max_by_key(|(i, _)| roster_updated.get(*i).copied().unwrap_or_default())
        .map(|(idx, _)| idx)
}

/// Fold the mux's event clock into a polled session's activity timestamps.
///
/// **`session/list`'s `updatedAt` is a persistence timestamp, not a
/// last-activity one.** Measured against a live 0.1.2 server on 2026-09-07: a
/// running session whose `projections.asOfSeq` climbed 62587 → 62874 over 40
/// seconds reported the same `updatedAt` throughout, and that value was the
/// moment its turn's prompt went in — 18 minutes earlier. The desktop card
/// renders `agent_last_activity_ms` as a "time ago", so on the poll alone a
/// mid-turn session reads as idle for as long as the turn takes.
///
/// The socket knows better, and knows it for free: [`pump`] follows every
/// session the host reports running, so an active session's events reach
/// [`crate::dsh_events::LiveView`] whether or not anyone opened it.
///
/// `max` rather than a plain overwrite, because between turns the poll is the
/// fresher of the two — dsh persists the session at turn end, while the sockets
/// go quiet — and a session nobody has followed has no event clock at all.
/// `created_at_ms` is left on the poll: it is wrong there too (it is the same
/// `updatedAt`), but a "last write" timestamp is no closer to a creation time
/// than the event clock is.
///
/// [`pump`]: crate::dsh_events
/// Fill in every session's generation speed by differencing this poll's
/// counters against the last ([`crate::dsh_speed`]).
///
/// Runs *after* [`refresh_one_stale_spend`] so the one session re-priced this
/// poll contributes its fresh dollars to the same sample the tokens go into,
/// rather than a poll later.
///
/// **Why the roster has to do this at all:** the desktop's realtime readout is
/// a sum over every session's `token_speed` (`store.ts`), so a source that
/// leaves the field at its `0.0` default does not merely under-report itself —
/// it makes the whole panel read zero whenever it is the only source running.
fn overlay_speed(infos: &mut [SessionInfo]) {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    for info in infos.iter_mut() {
        let (token_speed, cost_speed) = crate::dsh_speed::observe(
            &info.id,
            info.total_output_tokens,
            info.total_cost_usd,
            now_ms,
        );
        info.token_speed = token_speed;
        // `agent_token_speed` is "this session plus its subagents", and this
        // seeds it with the session's own speed only.
        //
        // This comment used to claim dsh had no subagent roster entries to roll
        // up. That was wrong: a dsh subagent *is* a roster entry of its own
        // (see [`roster_subagent`]), so a parent's tree speed is genuinely
        // larger than this. The rollup itself is not this function's to do —
        // `session::scan::aggregate_subagent_rollup` owns it, and it currently
        // runs only inside the Claude scan, so Codex sits in the same gap.
        // Seeding the field keeps the desktop's global sum (which adds up every
        // session's speed) correct in the meantime.
        info.agent_token_speed = token_speed;
        info.cost_speed_usd_per_min = cost_speed;
    }
    crate::dsh_speed::sweep(now_ms);
}

fn overlay_activity(info: &mut SessionInfo, last_event_at_ms: Option<u64>) {
    let Some(ms) = last_event_at_ms else { return };
    info.last_activity_ms = info.last_activity_ms.max(ms);
    info.agent_last_activity_ms = info.agent_last_activity_ms.max(ms);
}

impl DshSource {
    /// One roster scan: the Fleet-registered sessions `session/list` reports,
    /// or why it could not be listed. [`AgentSource::scan_sessions`] decides
    /// what an error means for the rows (see [`keep_last_good`]).
    fn scan_roster(&self) -> Result<Vec<SessionInfo>, String> {
        let value = self.roster()?;
        value
            .get("items")
            .and_then(Value::as_array)
            .map(|items| {
                // One cheap read for the whole roster: the recorded spend
                // of every session Fleet has ever priced. No RPC, and no
                // file read at all when nothing has been priced since the
                // last poll — see `dsh_cost::all_session_spend`.
                let spend = crate::dsh_cost::all_session_spend();
                let mut infos: Vec<SessionInfo> = Vec::with_capacity(items.len());
                // The roster's own `updatedAt`, kept before the socket clock
                // is overlaid on top of it. That is the clock the spend cache
                // is keyed on: it moves once per persisted turn, whereas the
                // overlaid activity clock ticks continuously through a turn
                // and would mark a running session stale on every poll.
                let mut roster_updated: Vec<i64> = Vec::with_capacity(items.len());
                for item in items {
                    let Some(mut info) = session_info_from_list_item(item) else {
                        continue;
                    };
                    // A child `session_explain` forked for one side
                    // question persists like any session (dsh has no
                    // ephemeral fork and no delete RPC) but is not one.
                    if crate::session_explain::is_fork_session(&info.id) {
                        continue;
                    }
                    roster_updated.push(info.last_activity_ms as i64);
                    // The poll only knows running/not-running; the downlinks
                    // know which phase of the turn it is in.
                    if let Some(phase) = self.live_phase(&info.id) {
                        info.status = phase;
                    }
                    // …and the poll's `updatedAt` is only a persistence
                    // timestamp, so the socket's event clock is what keeps a
                    // mid-turn session's "last activity" alive.
                    let live_ms = self.live_activity_ms(&info.id);
                    overlay_activity(&mut info, live_ms);
                    if let Some(s) = spend.get(&info.id) {
                        info.total_cost_usd = s.usd.unwrap_or(0.0);
                    }
                    infos.push(info);
                }
                // Only the sessions Fleet started are listed (see
                // `launch_spec::registry`) — and filtered before the spend
                // refresh, which would otherwise spend RPCs on the rest.
                // `roster_updated` is filtered alongside to stay aligned.
                let registry = crate::launch_spec::registry();
                let mut kept = infos.clone();
                crate::launch_spec::retain_registered(&mut kept, &registry);
                let kept: std::collections::HashSet<String> =
                    kept.into_iter().map(|s| s.id).collect();
                let (mut infos, roster_updated): (Vec<SessionInfo>, Vec<i64>) = infos
                    .into_iter()
                    .zip(roster_updated)
                    .filter(|(info, _)| kept.contains(&info.id))
                    .unzip();
                for info in &infos {
                    if registry
                        .get(&info.id)
                        .is_some_and(|s| s.workspace.is_none())
                    {
                        crate::launch_spec::note_workspace(&info.id, &info.workspace_path);
                    }
                }
                refresh_one_stale_spend(&mut infos, &roster_updated, &spend);
                overlay_speed(&mut infos);
                infos
            })
            .ok_or_else(|| "dsh session/list answer has no `items` array".to_string())
    }
}

impl AgentSource for DshSource {
    fn name(&self) -> &'static str {
        "dsh"
    }

    fn uri_prefix(&self) -> &'static str {
        DSH_URI_PREFIX
    }

    fn is_available(&self) -> bool {
        crate::dsh_server::is_available()
    }

    /// What is left to spend behind this install.
    ///
    /// `fetch_account` stays refusing — dsh has no account to describe — but
    /// usage does have an answer once you accept that for a BYOK harness the
    /// answer is money rather than a quota window. It comes from the providers'
    /// own APIs, reached with the keys dsh already stores; see
    /// [`crate::dsh_balance`] for why dsh itself cannot answer.
    fn fetch_usage(&self) -> Result<Value, String> {
        serde_json::to_value(crate::dsh_balance::fetch_balances()).map_err(|e| e.to_string())
    }

    fn usage_summary(&self) -> Option<crate::ui_types::SourceUsageSummary> {
        let item = crate::dsh_balance::fetch_balances();
        if item.balances.is_empty() {
            // No provider key configured: nothing to report, and an empty card
            // is worse than no card.
            return None;
        }
        Some(crate::ui_types::SourceUsageSummary::from_dsh(&item))
    }

    fn scan_sessions(&self) -> Vec<SessionInfo> {
        let scanned = self.scan_roster();
        if let Err(e) = &scanned {
            crate::log_debug(&format!("dsh scan_sessions: {e}"));
        }
        // `session/list` returns every session dsh ever persisted; age them
        // out like the other sources so a dsh sub-task does not outlive the
        // task that spawned it.
        crate::agent_source::drop_aged_out_now(keep_last_good(
            &mut lock(last_good_scan_slot()),
            scanned,
            std::time::Instant::now(),
        ))
    }

    fn get_messages(&self, path: &str) -> Result<Vec<Value>, String> {
        let id = Self::session_id_of(path).ok_or_else(|| format!("invalid dsh URI: {path}"))?;
        let mut records =
            history_with(id, None, |before, max| self.fetch_history(id, before, max))?;
        self.resolve_images(id, &mut records);
        records.iter_mut().for_each(crate::fleet_event::annotate);
        Ok(records)
    }

    fn get_messages_tail(&self, path: &str, n: usize) -> Result<Vec<Value>, String> {
        let id = Self::session_id_of(path).ok_or_else(|| format!("invalid dsh URI: {path}"))?;
        let mut records = history_with(id, Some(n), |before, max| {
            self.fetch_history(id, before, max)
        })?;
        self.resolve_images(id, &mut records);
        records.iter_mut().for_each(crate::fleet_event::annotate);
        Ok(records)
    }

    fn watch_strategy(&self) -> WatchStrategy {
        WatchStrategy::Poll(POLL_INTERVAL)
    }

    fn owns_path(&self, path: &str) -> bool {
        path.starts_with(DSH_URI_PREFIX)
    }

    /// Start a brand-new dsh session and give it its first prompt.
    ///
    /// Three RPCs, no process: `session/create` with a Fleet-minted id (dsh
    /// honours a pre-assigned one, so the caller can correlate immediately
    /// instead of guessing which session appeared), an optional
    /// `session/selectModel`, then `session/prompt`.
    fn spawn(
        &self,
        spec: &crate::agent_source::SpawnSpec,
    ) -> Result<crate::session_launch::SpawnSessionResponse, String> {
        if spec.workspace_path.trim().is_empty() {
            return Err("dsh spawn: workspace_path is required".into());
        }
        let session_id = normalize_session_id(spec.session_id.as_deref());

        // Mark it as Fleet's, the way every other spawn path does. Without this
        // the session is created and healthy but never enters the Tasks list
        // (`isFleetOwnedTask` needs both `fleet_spawned` and a known
        // `entrypoint`), so the "New session" dialog waits for an id that can never
        // arrive and spins forever. dsh has no per-session process to stamp an
        // entrypoint on — its turns run inside the shared server — so the note
        // carries the launcher surface too.
        //
        // Recorded *before* `session/create`: the Fleet dsh plugin only injects
        // guidance into sessions that have a launch spec, and its pre-step for
        // the very first turn runs inside `session/prompt`. Recording afterwards
        // left turn 1 without the doctrine. Any failure below withdraws it again.
        let entrypoint = Some(spec.entrypoint.trim())
            .filter(|e| !e.is_empty())
            .unwrap_or(crate::session_launch::NEW_SESSION_ENTRYPOINT);
        crate::launch_spec::record_with_entrypoint(
            &session_id,
            spec.model.as_deref(),
            spec.effort.as_deref(),
            Some(entrypoint),
        );
        // No pid: every dsh session runs inside the one shared server.
        crate::launch_spec::note_spawn(
            &session_id,
            crate::launch_spec::Spawn {
                source: "dsh",
                kind: crate::launch_spec::SpawnKind::New,
                workspace: &spec.workspace_path,
                pid: None,
                parent: None,
                transcript: None,
            },
        );

        let started = self.with_client(|client| {
            let mut payload = json!({ "cwd": spec.workspace_path, "sessionId": session_id });
            let asked_preset = resolve_chat_preset(&spec.workspace_path, |m, p| {
                client.call(m, p).map_err(String::from)
            });
            if let Some(preset) = &asked_preset {
                payload["agentPreset"] = json!(preset);
            }
            let created = client
                .call("session/create", json!({ "request": payload }))
                .map_err(String::from)?;
            // `session/create` echoes the preset it mounted. A mismatch means the
            // chat session silently kept the doctrine, which is the whole failure
            // the preset exists to prevent — so it is said out loud rather than
            // inferred later from a transcript. Not fatal: the session is healthy
            // and the chat brief still wins on precedence.
            if let Some(asked) = &asked_preset {
                let got = created.get("agentPreset").and_then(Value::as_str);
                if got != Some(asked.as_str()) {
                    log_chat_preset_skip(&format!(
                        "asked for preset {asked}, dsh mounted {}",
                        got.unwrap_or("<none>")
                    ));
                }
            }
            // dsh echoes the id it actually used. If it ever stopped honouring
            // the pre-assignment, silently returning our own id would hand the
            // caller a session that does not exist.
            let assigned = created
                .get("sessionId")
                .and_then(Value::as_str)
                .unwrap_or_default();
            if assigned != session_id {
                return Err(format!(
                    "dsh spawn: asked for session {session_id}, got {assigned}"
                ));
            }
            Self::select_model(
                client,
                &session_id,
                spec.model.as_deref(),
                spec.effort.as_deref(),
            )?;
            Self::prompt(client, &session_id, &spec.prompt)
        });
        if let Err(e) = started {
            crate::launch_spec::forget(&session_id);
            return Err(e);
        }

        Ok(crate::session_launch::SpawnSessionResponse {
            // Every dsh session shares the server's pid — there is no per-session
            // process. See `DshServer::pid`.
            pid: Self::server_pid(),
            session_id: Some(session_id),
        })
    }

    /// Continue an existing dsh session.
    ///
    /// dsh has no separate resume method and needs none: `session/selectModel`
    /// loads a session this server has never seen (verified against one written
    /// by a different `dsh web` process) and `session/prompt` appends to it, so
    /// the history is already back in the model's context.
    fn resume(
        &self,
        spec: &crate::agent_source::ResumeSpec,
        on_exit: Box<dyn FnOnce(bool) + Send>,
    ) -> Result<(), String> {
        let session_id = Self::session_id_of(&spec.session_id)
            .unwrap_or(&spec.session_id)
            .to_string();
        if session_id.is_empty() {
            let _ = on_exit;
            return Err("dsh resume: session_id is required".into());
        }
        let prompt = if spec.prompt.trim().is_empty() {
            "continue"
        } else {
            &spec.prompt
        };

        // Make sure the server and its follower are up before arming: the
        // callback registry lives on the watcher.
        self.with_client(|_| Ok(()))?;
        let armed = Self::arm_turn_end(&session_id, on_exit);

        let started = self.with_session_writer(|client| {
            Self::select_model(
                client,
                &session_id,
                spec.model.as_deref(),
                spec.effort.as_deref(),
            )?;
            Self::prompt(client, &session_id, prompt)
        });

        if let Err(e) = started {
            // The turn never began, so no `turn/end` is coming. Reclaim the
            // callback and report the failure ourselves.
            if let Some(cb) = lock(&armed).take() {
                cb(false);
            }
            return Err(e);
        }
        crate::launch_spec::note_spawn(
            &session_id,
            crate::launch_spec::Spawn {
                source: "dsh",
                kind: crate::launch_spec::SpawnKind::Resume,
                workspace: &spec.workspace_path,
                pid: None,
                parent: None,
                transcript: None,
            },
        );
        Ok(())
    }

    /// Cut the session's current turn short.
    ///
    /// This is the whole reason [`AgentSource::interrupt_session`] exists: every
    /// dsh session shares one server process, so the pid-based stop path would
    /// signal that server and take down every dsh session on the machine
    /// (Fleet's included). `session/cancel` is the per-session lever — measured
    /// live, it ends the turn with `turn/end.data.reason = {"kind":"aborted",
    /// "reason":{"kind":"user"}}` against `{"kind":"completed"}` for a turn that
    /// finished on its own, which is also what makes
    /// [`crate::dsh_events::LiveView`] report the outcome as a failure rather
    /// than a success.
    fn interrupt_session(&self, session_id: &str) -> Result<(), String> {
        let id = Self::session_id_of(session_id).unwrap_or(session_id);
        if id.is_empty() {
            return Err("dsh interrupt: session_id is required".into());
        }
        self.with_client(|client| {
            client
                .call("session/cancel", json!({ "request": { "sessionId": id } }))
                .map(|_| ())
                .map_err(Into::into)
        })
    }

    /// dsh sessions have no Fleet-readable file: the transcript is a
    /// zstd-framed log the server owns. Nothing may hand out a path for it.
    fn resolve_file_path(&self, _path: &str) -> Option<PathBuf> {
        None
    }

    /// See [`crate::dsh_explain`].
    fn fork_ask(
        &self,
        spec: &crate::agent_source::ForkAskSpec,
        on_delta: &mut dyn FnMut(&str),
    ) -> Result<crate::agent_source::ForkAskOutcome, String> {
        crate::dsh_explain::dsh_fork_ask(self, spec, on_delta)
    }
}

/// dsh-native token breakdown for one session, shown in the desktop "Token" tab.
///
/// The other two sources parse a transcript file; dsh has none (see
/// [`AgentSource::resolve_file_path`] above), so this is assembled from the
/// projections dsh itself folds and hands over on `session/list`. Two distinct
/// things live here and must not be added together:
///
/// - **Billed, cumulative** (`tokenUsage`): the four buckets dsh meters over the
///   whole session. These sum to [`Self::total_tokens`].
/// - **Context, current** (`contextPressure` / `contextBreakdown`): how full the
///   window is *right now* and what is occupying it. A single re-read of a large
///   cached prefix adds to the cumulative buckets without moving these at all.
///
/// No cost figure: dsh routes through OpenRouter to an open model space, and
/// Fleet's price table only knows Claude and GPT tiers, so an unknown model
/// would silently price at the Opus fallback. A wrong number is worse than none.
/// No model id either — not because the roster lacks one (it has
/// `modelSelection`, read by [`roster_selection`]), but because this panel is
/// about tokens; the route belongs to `SessionInfo::model` and is already there.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DshTokenBreakdown {
    /// Input tokens that missed the cache and were billed at full price.
    pub uncached_input_tokens: u64,
    /// Input tokens served from the prompt cache, billed at the cache-read rate.
    pub cache_read_tokens: u64,
    /// Input tokens written into the prompt cache, billed at the cache-write rate.
    pub cache_write_tokens: u64,
    /// Output tokens.
    pub output_tokens: u64,
    /// The four buckets above, summed — the panel's total.
    pub total_tokens: u64,
    /// System prompt currently occupying the window.
    pub system_tokens: u64,
    /// Tool definitions currently occupying the window.
    pub tools_tokens: u64,
    /// Conversation messages currently occupying the window.
    pub message_tokens: u64,
    /// What the next request is projected to send, per dsh's own estimate.
    /// `None` until the session has run a turn (dsh reports `contextPressure`
    /// as an empty object on a blank session).
    pub projected_tokens: Option<u64>,
    /// The model's context window, when dsh knows it.
    pub context_window: Option<u64>,
    /// `projected_tokens / context_window`, `None` when either is missing.
    pub context_percent: Option<f64>,
}

/// Build a [`DshTokenBreakdown`] from one `session/list` item's projections.
///
/// Split out from the RPC so the mapping is unit-testable against a recorded
/// payload. A projections block missing a key yields zeros rather than an error:
/// a session that has not run a turn genuinely has no usage, and the panel
/// should show that rather than an error string.
fn dsh_token_breakdown_from_projections(projections: &Value) -> DshTokenBreakdown {
    let uncached_input_tokens = projection_u64(projections, "tokenUsage", "uncachedInputTokens");
    let cache_read_tokens = projection_u64(projections, "tokenUsage", "cacheReadTokens");
    let cache_write_tokens = projection_u64(projections, "tokenUsage", "cacheWriteTokens");
    let output_tokens = projection_u64(projections, "tokenUsage", "outputTokens");

    let opt = |key: &str, field: &str| -> Option<u64> {
        projections
            .get("values")
            .and_then(|v| v.get(key))
            .and_then(|v| v.get(field))
            .and_then(Value::as_u64)
    };
    let projected_tokens = opt("contextPressure", "projectedTokens");
    let context_window = opt("contextPressure", "contextWindow");
    let context_percent = match (projected_tokens, context_window) {
        (Some(used), Some(window)) if window > 0 => Some(used as f64 / window as f64),
        _ => None,
    };

    DshTokenBreakdown {
        uncached_input_tokens,
        cache_read_tokens,
        cache_write_tokens,
        output_tokens,
        total_tokens: uncached_input_tokens
            + cache_read_tokens
            + cache_write_tokens
            + output_tokens,
        system_tokens: projection_u64(projections, "contextBreakdown", "systemTokens"),
        tools_tokens: projection_u64(projections, "contextBreakdown", "toolsTokens"),
        message_tokens: projection_u64(projections, "contextBreakdown", "messageTokens"),
        projected_tokens,
        context_window,
        context_percent,
    }
}

/// Token breakdown for a `dsh://` session URI.
///
/// Reads the projections off `session/list` — the same call [`DshSource::scan_sessions`]
/// already makes — rather than `session.history`: both carry the same
/// projections block, but history additionally ships every event of the session
/// just to be thrown away here. Errors when the id is unknown to the server, so
/// a stale URI reports that instead of rendering a plausible all-zero panel.
pub fn dsh_token_breakdown(uri: &str) -> Result<DshTokenBreakdown, String> {
    let id = DshSource::session_id_of(uri).ok_or_else(|| format!("invalid dsh URI: {uri}"))?;
    let value = DshSource::new().with_client(|client| {
        client
            .call("session/list", json!({ "_request": {} }))
            .map_err(Into::into)
    })?;

    let item = value
        .get("items")
        .and_then(Value::as_array)
        .and_then(|items| {
            items
                .iter()
                .find(|it| it.get("sessionId").and_then(Value::as_str) == Some(id))
        })
        .ok_or_else(|| format!("dsh session not found: {id}"))?;

    let projections = item
        .get("projections")
        .cloned()
        .unwrap_or_else(|| json!({}));
    Ok(dsh_token_breakdown_from_projections(&projections))
}

/// The **raw**, un-normalised durable events of a `dsh://` session.
///
/// [`AgentSource::get_messages`] returns the same history translated into Claude
/// Code's message vocabulary, which is what every Fleet client reads — but that
/// translation drops the typed `source` metadata dsh hangs off each record.
/// [`crate::dsh_cost`] needs exactly that metadata (the provider's generation
/// id), so it reads the events themselves.
/// The read goes through the same paged walk [`AgentSource::get_messages`] uses.
/// It used to POST a standalone `session.history`, which 0.1.2 answers 404
/// twice over: endpoints are now `<service>/<method>` (a dotted name parses as
/// one segment), and the standalone history read was itself replaced by the
/// paged `session/page`. The walk's records *are* the durable events, so nothing
/// here has to re-derive them — and unlike a one-shot read it reaches the whole
/// history rather than whatever one page happened to hold.
pub fn session_events(uri: &str) -> Result<Vec<Value>, String> {
    session_events_within(uri, HISTORY_CURSOR_TIMEOUT)
}

/// [`session_events`] with an explicit history-cursor budget.
///
/// The background re-pricing walk passes [`SPEND_CURSOR_TIMEOUT`]: it runs
/// inside `scan_sessions`, so it must not sit on the interactive budget.
pub fn session_events_for_pricing(uri: &str) -> Result<Vec<Value>, String> {
    session_events_within(uri, SPEND_CURSOR_TIMEOUT)
}

fn session_events_within(uri: &str, cursor_budget: Duration) -> Result<Vec<Value>, String> {
    let id = DshSource::session_id_of(uri).ok_or_else(|| format!("invalid dsh URI: {uri}"))?;
    let source = DshSource::new();
    raw_history_with(|before, max| source.fetch_history_within(id, before, max, cursor_budget))
}

/// Walk `session/page` backwards and keep the **durable events themselves**.
///
/// Deliberately *not* [`history_with`]. That walk exists to serve transcripts,
/// so it folds every page through [`crate::dsh_messages::normalize`] and returns
/// Claude-Code-vocabulary messages — `{type: "user" | "assistant", message, …}`.
/// The typed metadata dsh hangs off each record (`data.message.source`, the
/// per-call `data.usage`, the event's own `seq` and `time`) does not survive that
/// translation, and it is exactly what [`crate::dsh_cost`] reads.
///
/// This is not hypothetical. `session_events` used to POST a standalone
/// `session.history`, which returned raw events; when 0.1.2 replaced that
/// endpoint the call was rewired onto `history_with`, whose *shape* nothing
/// checked. Measured against the live server on 2026-09-07: four real sessions
/// answered 220 / 19 / 371 / 176 records, all of them `user` or `assistant` and
/// none carrying a `source` — so `generation_refs` and `metered_calls` found
/// zero model calls in **every** session on the machine, and every dsh session
/// reported "no model calls in this session yet" instead of a price. Hence
/// [`crate::dsh_source::tests::raw_history_keeps_the_durable_event_shape`],
/// which pins the shape rather than trusting the walk to preserve it.
///
/// Order-preserving front to back, and deduplicated on `seq`: pages overlap at
/// their boundary, and a repeated event would be a repeated charge.
fn raw_history_with<F>(fetch: F) -> Result<Vec<Value>, String>
where
    F: Fn(Option<i64>, Option<usize>) -> Result<Value, String>,
{
    let mut all: Vec<Value> = Vec::new();
    let mut seen: std::collections::HashSet<i64> = std::collections::HashSet::new();
    let mut before: Option<i64> = None;
    loop {
        let page = fetch(before, Some(BACKFILL_MESSAGES))?;
        let events = history_events(&page);
        if events.is_empty() {
            break;
        }
        let oldest = min_seq(&events);
        let fresh: Vec<Value> = events
            .into_iter()
            .filter(|e| seq_of(e).is_none_or(|seq| seen.insert(seq)))
            .collect();
        // Pages arrive newest-first, so each one goes in front of what we have.
        all.splice(0..0, fresh);
        if !has_more(&page) {
            break;
        }
        // No page reached further back: nothing older exists, and asking again
        // would spin on the same request forever.
        let Some(oldest) = oldest else { break };
        if before == Some(oldest) {
            break;
        }
        before = Some(oldest);
    }
    Ok(all)
}

/// Pull the raw `SessionEvent`s out of a `session.history` answer.
///
/// Each entry pairs the durable event with an optional host-computed tool view;
/// only the event is durable, so that is what Fleet keeps.
/// How many trailing append-origin messages a live-tail refresh asks for.
///
/// The unit is dsh's, not Fleet's: one `maxMessages` is a whole append-origin
/// message *and every raw event it owns*, streaming chunks included. Measured on
/// a 130-step session, `maxMessages: 150` (what `get_messages_tail(…, 150)` used
/// to send verbatim) answered 13.3 MB / 63,534 events — of which 62,853 were
/// `assistant/chunk` that [`crate::dsh_messages::normalize`] drops on the floor.
/// A refresh only has to cover what changed since the last poll, so it asks for
/// a handful of trailing messages and [`history_with`] falls back to a rebuild
/// when that window turns out not to reach back far enough.
const TAIL_REFRESH_MESSAGES: usize = 4;

/// How many append-origin messages one backfill page asks for.
///
/// Backfill is the `beforeSeq` walk that reaches back until the caller's tail
/// length is covered. Bigger pages mean fewer round trips but more wire events
/// per trip; 60 covers a typical 150-record detail view in one or two pages.
const BACKFILL_MESSAGES: usize = 60;

/// How many sessions keep a normalized history in memory.
///
/// A cached transcript is the *normalized* form (463 KB for the 130-step session
/// above, against the 13.3 MB of wire events it came from), and only sessions
/// someone is actually reading get one.
const HISTORY_CACHE_CAP: usize = 8;

/// One session's normalized transcript and the `seq` span it covers.
///
/// dsh stamps every durable event with a monotonically increasing `seq`
/// (verified across a 63,534-event history: no gaps, no event without one), so
/// the span is what makes both folds — newer events onto the end, older pages
/// onto the front — idempotent.
#[derive(Default)]
struct CachedHistory {
    /// Lowest `seq` folded in, or `None` while the cache is empty.
    first_seq: Option<i64>,
    /// Highest `seq` folded in, or `None` while the cache is empty.
    last_seq: Option<i64>,
    /// True once a page came back with `hasMore: false` — the walk has reached
    /// the start of the session and no earlier page exists.
    reached_start: bool,
    messages: Vec<Value>,
    touched: Option<std::time::Instant>,
}

static HISTORY: OnceLock<Mutex<std::collections::HashMap<String, CachedHistory>>> = OnceLock::new();

fn history_slot() -> &'static Mutex<std::collections::HashMap<String, CachedHistory>> {
    HISTORY.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Drop this session's cached transcript, so the next read rebuilds it.
pub fn forget_history(session_id: &str) {
    lock(history_slot()).remove(session_id);
}

/// What one page of durable events says about how a session is configured:
/// its route, and the reasoning effort that route runs at.
///
/// The two resolve independently because they live in different places (see
/// [`latest_route`] and [`latest_effort`]), each carrying the `seq` of the
/// event that supplied it so a later backfill page of *older* events cannot
/// overwrite a newer reading.
#[derive(Debug, Default, PartialEq)]
struct Seen {
    route: Option<(i64, String)>,
    effort: Option<(i64, String)>,
}

/// Read both readings off one page.
fn seen_in(events: &[Value]) -> Seen {
    Seen {
        route: latest_route(events),
        effort: latest_effort(events),
    }
}

/// The reasoning effort one page records, latest wins.
///
/// Unlike the route, this rides **only** `request/header`
/// (`data.header.config.reasoningEffort`) — measured against a live server: a
/// long session's tail page held 7,877 events and zero headers, while a short
/// session's whole log carried one with `reasoningEffort: "high"`. dsh appends a
/// header at `initial` / `resume` / `change`, so the value shows up for short
/// sessions, for resumed ones, and for anyone who reads a transcript back to
/// its head — and stays unknown otherwise. `session.models` would answer
/// authoritatively for every session, but it **attaches an agent** to the
/// session it is asked about (measured: `host.describe.attachedSessions` 2 → 3)
/// and dsh publishes no detach call, so paying that for a chip is not on.
///
/// Absent is a legitimate answer, not a failure: a model with no reasoning
/// ladder (measured: `openrouter/anthropic/claude-haiku-4.5`) carries no
/// `reasoningEffort` at all.
fn latest_effort(events: &[Value]) -> Option<(i64, String)> {
    let mut best: Option<(i64, String)> = None;
    for event in events {
        if event.get("type").and_then(Value::as_str) != Some("request/header") {
            continue;
        }
        let effort = event
            .pointer("/data/header/config/reasoningEffort")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|e| !e.is_empty());
        if let Some(effort) = effort {
            let seq = seq_of(event).unwrap_or(i64::MIN);
            if best.as_ref().is_none_or(|(at, _)| seq >= *at) {
                best = Some((seq, effort.to_string()));
            }
        }
    }
    best
}

/// The `provider/model` route one page of durable events records, latest wins.
///
/// Three event types carry the route, all verbatim off a live `session.history`:
///
/// * `assistant/message` — `data.message.source` is
///   `{kind:"model", provider, model}` on every assembled model reply. This is
///   the one that exists per *step*, so it tracks a mid-session model switch.
/// * `request/context` — `{provider, model, contextWindow}`, appended only when
///   the route or the capacity changes.
/// * `request/header` — `data.header.config` carries `{provider, model,
///   reasoningEffort, …}`. Near the head of the log, so it is the only evidence
///   a session that has not finished a step yet can offer.
///
/// The composed string is deliberately dsh's *spec* form — the same
/// `provider/model` [`split_model`] parses back and [`SpawnSpec::model`]
/// carries — so what the UI shows is exactly what would relaunch the session on
/// the same route.
///
/// Not to be confused with [`crate::dsh_cost::metered_calls`], which walks the
/// same `assistant/message.source` for a different question: every *priceable*
/// call and its tokens, rather than the one route the session is on now.
///
/// Reasoning effort rides only `request/header`, so it resolves separately —
/// see [`Seen`].
///
/// [`SpawnSpec::model`]: crate::agent_source::SpawnSpec
fn latest_route(events: &[Value]) -> Option<(i64, String)> {
    /// The route one event names, if it is one of the three that carry one.
    fn route_of(event: &Value) -> Option<String> {
        fn spec(provider: Option<&Value>, model: Option<&Value>) -> Option<String> {
            let provider = provider?.as_str()?.trim();
            let model = model?.as_str()?.trim();
            (!provider.is_empty() && !model.is_empty()).then(|| format!("{provider}/{model}"))
        }
        let data = event.get("data")?;
        match event.get("type").and_then(Value::as_str)? {
            "assistant/message" => {
                let source = data
                    .get("message")
                    .and_then(|m| m.get("source"))
                    .filter(|s| s.get("kind").and_then(Value::as_str) == Some("model"))?;
                spec(source.get("provider"), source.get("model"))
            }
            "request/context" => spec(data.get("provider"), data.get("model")),
            "request/header" => {
                let config = data.get("header").and_then(|h| h.get("config"))?;
                spec(config.get("provider"), config.get("model"))
            }
            _ => None,
        }
    }

    // Ordered by `seq` rather than by position: `merge_page` hands over whole
    // pages, and a backfill page walking `beforeSeq` arrives newest-first.
    let mut best: Option<(i64, String)> = None;
    for event in events {
        if let Some(found) = route_of(event) {
            // `seq` is contiguous and monotonic across a session's whole log
            // (verified on a 63,534-event history), so it totally orders the
            // evidence. An event without one loses to anything that has one.
            let seq = seq_of(event).unwrap_or(i64::MIN);
            if best.as_ref().is_none_or(|(at, _)| seq >= *at) {
                best = Some((seq, found));
            }
        }
    }
    best
}

/// Every session's newest known [`Seen`], keyed by session id.
///
/// Separate from [`history_slot`] on purpose: a transcript is hundreds of KB
/// and gets evicted at [`HISTORY_CACHE_CAP`], while this is two short strings
/// per session and there is no reason to make the model chip flicker off just
/// because someone opened a ninth session. Bounded by the number of dsh
/// sessions read in one process lifetime — a few dozen strings.
static MODELS: OnceLock<Mutex<std::collections::HashMap<String, Seen>>> = OnceLock::new();

fn models_slot() -> &'static Mutex<std::collections::HashMap<String, Seen>> {
    MODELS.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Fold what a page showed into what is already known, for a later scan to read.
///
/// Older evidence loses, per field: history pages arrive in both directions (a
/// tail refresh, then `beforeSeq` backfill walking away from the present), so
/// last-write-wins would let a backfill page re-pin a session to the model it
/// started on. Per *field* because the two readings come from different events —
/// a page that names a route but no effort must not erase a known effort.
fn remember_seen(session_id: &str, seen: Seen) {
    fn newer(prev: &mut Option<(i64, String)>, found: Option<(i64, String)>) {
        let Some((seq, value)) = found else { return };
        match prev {
            Some((at, _)) if *at > seq => {}
            _ => *prev = Some((seq, value)),
        }
    }
    let mut map = lock(models_slot());
    let entry = map.entry(session_id.to_string()).or_default();
    newer(&mut entry.route, seen.route);
    newer(&mut entry.effort, seen.effort);
}

/// The route last seen for `session_id`, or `None` when Fleet has never read
/// this session's history in this process.
fn known_model(session_id: &str) -> Option<String> {
    lock(models_slot())
        .get(session_id)?
        .route
        .as_ref()
        .map(|(_, spec)| spec.clone())
}

/// The reasoning effort last seen for `session_id`. `None` both when nothing
/// has been read and when the log has no header in the pages that were.
fn known_effort(session_id: &str) -> Option<String> {
    lock(models_slot())
        .get(session_id)?
        .effort
        .as_ref()
        .map(|(_, effort)| effort.clone())
}

fn seq_of(event: &Value) -> Option<i64> {
    event.get("seq").and_then(Value::as_i64)
}

/// The highest `seq` in a page, if any event carries one.
fn max_seq(events: &[Value]) -> Option<i64> {
    events.iter().filter_map(seq_of).max()
}

/// The lowest `seq` in a page, if any event carries one.
fn min_seq(events: &[Value]) -> Option<i64> {
    events.iter().filter_map(seq_of).min()
}

/// Does this tail page reach back far enough to append onto a cache that ends at
/// `last_seq`?
///
/// It does when the page either overlaps the cache (some event at or below
/// `last_seq`) or starts exactly where the cache stopped. Anything else means
/// more messages landed between two polls than the refresh window covers, and
/// appending would silently skip the events in between — so the caller drops the
/// cache and reads again.
fn page_continues(last_seq: i64, page: &[Value]) -> bool {
    match min_seq(page) {
        Some(min) => min <= last_seq + 1,
        // A page with no sequenced event adds nothing; treating it as continuous
        // keeps the cache as it is rather than triggering a pointless refetch.
        None => true,
    }
}

/// The events of `page` a cache ending at `last_seq` has not folded in yet.
fn events_after(last_seq: i64, page: &[Value]) -> Vec<Value> {
    page.iter()
        .filter(|e| seq_of(e).is_some_and(|s| s > last_seq))
        .cloned()
        .collect()
}

/// The events of `page` older than a cache starting at `first_seq`.
fn events_before(first_seq: i64, page: &[Value]) -> Vec<Value> {
    page.iter()
        .filter(|e| seq_of(e).is_some_and(|s| s < first_seq))
        .cloned()
        .collect()
}

/// Fold one page into the cache, in both directions, and return the entry's
/// state afterwards as `(records, first_seq, reached_start)`.
///
/// Both folds key off the cached `seq` span rather than off what the caller
/// believed it was, which is what makes concurrent readers safe: whoever gets
/// the lock second sees the first one's events already in and skips them.
fn merge_page(session_id: &str, events: &[Value], has_more: bool) -> (usize, Option<i64>, bool) {
    // Every history read is also the one chance to learn how the session is
    // configured: the roster names neither route nor effort, and asking per
    // session would be a `session/list` sized cost on every scan. Recorded
    // before the fold so a page that turns out to be entirely already-cached
    // still teaches the scan something.
    remember_seen(session_id, seen_in(events));

    let mut map = lock(history_slot());
    evict_cold(&mut map, session_id);
    let entry = map.entry(session_id.to_string()).or_default();

    match (entry.first_seq, entry.last_seq) {
        (Some(first), Some(last)) => {
            let older = events_before(first, events);
            if !older.is_empty() {
                let mut folded = crate::dsh_messages::normalize(&older);
                folded.append(&mut entry.messages);
                entry.messages = folded;
                entry.first_seq = min_seq(&older).or(Some(first));
            }
            let newer = events_after(last, events);
            if !newer.is_empty() {
                entry
                    .messages
                    .extend(crate::dsh_messages::normalize(&newer));
                entry.last_seq = max_seq(&newer).or(Some(last));
            }
        }
        // Empty cache: the page is the whole of what is known so far.
        _ => {
            entry.messages = crate::dsh_messages::normalize(events);
            entry.first_seq = min_seq(events);
            entry.last_seq = max_seq(events);
        }
    }

    // `hasMore: false` means this page reached the start of the session — there
    // is no earlier page to walk back to. Only a page that actually extended the
    // front can settle that, so a tail refresh (which never does) leaves it be.
    if !has_more && entry.first_seq.is_some_and(|f| min_seq(events) == Some(f)) {
        entry.reached_start = true;
    }
    entry.touched = Some(std::time::Instant::now());
    (entry.messages.len(), entry.first_seq, entry.reached_start)
}

/// The cached `(records, last_seq, first_seq, reached_start)` for one session.
fn cache_state(session_id: &str) -> (usize, Option<i64>, Option<i64>, bool) {
    let mut map = lock(history_slot());
    match map.get_mut(session_id) {
        Some(entry) => {
            entry.touched = Some(std::time::Instant::now());
            (
                entry.messages.len(),
                entry.last_seq,
                entry.first_seq,
                entry.reached_start,
            )
        }
        None => (0, None, None, false),
    }
}

/// The tail of a cached transcript: the last `n` records, or all of them.
fn cached_tail(session_id: &str, n: Option<usize>) -> Vec<Value> {
    let map = lock(history_slot());
    let Some(entry) = map.get(session_id) else {
        return Vec::new();
    };
    match n {
        Some(n) if entry.messages.len() > n => entry.messages[entry.messages.len() - n..].to_vec(),
        _ => entry.messages.clone(),
    }
}

/// Read a session's transcript, folding a small tail refresh onto what is
/// already cached instead of re-reading the whole history every poll.
///
/// `fetch(before_seq, max_messages)` returns the raw `session.history` answer for
/// one page: `before_seq` walks backwards (`None` = the tail page), `max_messages`
/// is dsh's own unit. It is a parameter so the paging contract is testable
/// without a live server.
///
/// `n` is Fleet's tail length — a count of *normalized* records, which is not
/// dsh's `maxMessages` unit (see [`TAIL_REFRESH_MESSAGES`]) — or `None` for the
/// whole transcript.
fn history_with<F>(session_id: &str, n: Option<usize>, fetch: F) -> Result<Vec<Value>, String>
where
    F: Fn(Option<i64>, Option<usize>) -> Result<Value, String>,
{
    // Held for the whole read: the cache entry this walk is building must not be
    // evicted by another session's read while pages are still landing.
    let _reading = ReadGuard::enter(session_id);

    let (_, last_seq, _, _) = cache_state(session_id);

    // 1. The tail: a small refresh onto a warm cache, a first page onto a cold
    //    one. A refresh that does not reach back to where the cache stopped
    //    would skip the messages in between, so that cache is dropped instead.
    let want = match last_seq {
        Some(_) => TAIL_REFRESH_MESSAGES,
        None => BACKFILL_MESSAGES,
    };
    let page = fetch(None, Some(want))?;
    let events = history_events(&page);
    if let Some(last) = last_seq {
        if !page_continues(last, &events) {
            forget_history(session_id);
        }
    }
    let (mut records, mut first_seq, mut reached_start) =
        merge_page(session_id, &events, has_more(&page));

    // 2. Backfill: walk `beforeSeq` back until the caller's window is covered.
    //    A bare tail page is NOT the whole history — measured on a 63,534-event
    //    session it answered `hasMore: true` with only the last 26,510 — so this
    //    walk is what makes `get_messages` (n = None) actually complete.
    while !reached_start && needs_more(records, n) {
        let Some(before) = first_seq else { break };
        let page = fetch(Some(before), Some(BACKFILL_MESSAGES))?;
        let events = history_events(&page);
        if events.is_empty() {
            break;
        }
        let (r, f, done) = merge_page(session_id, &events, has_more(&page));
        // No page extended the front: nothing older is reachable, and looping
        // would spin on the same request forever.
        if f == first_seq {
            break;
        }
        (records, first_seq, reached_start) = (r, f, done);
    }

    Ok(cached_tail(session_id, n))
}

/// `hasMore` is dsh's "an earlier page exists" flag; a malformed answer is
/// treated as "more", which only costs one extra walk.
fn has_more(page: &Value) -> bool {
    page.get("hasMore").and_then(Value::as_bool).unwrap_or(true)
}

fn needs_more(records: usize, n: Option<usize>) -> bool {
    match n {
        Some(n) => records < n,
        None => true,
    }
}

/// Sessions with a read in flight, by id. Evicting one of these mid-backfill
/// would strand the walk: the next page would land in a fresh entry and be taken
/// for the whole transcript, so the reader would hand back a middle slice of the
/// history as if it were the tail.
static HISTORY_INFLIGHT: OnceLock<Mutex<std::collections::HashMap<String, usize>>> =
    OnceLock::new();

fn inflight_slot() -> &'static Mutex<std::collections::HashMap<String, usize>> {
    HISTORY_INFLIGHT.get_or_init(|| Mutex::new(std::collections::HashMap::new()))
}

/// Marks one session as being read for as long as it lives.
struct ReadGuard(String);

impl ReadGuard {
    fn enter(session_id: &str) -> Self {
        *lock(inflight_slot())
            .entry(session_id.to_string())
            .or_insert(0) += 1;
        Self(session_id.to_string())
    }
}

impl Drop for ReadGuard {
    fn drop(&mut self) {
        let mut map = lock(inflight_slot());
        if let Some(n) = map.get_mut(&self.0) {
            *n = n.saturating_sub(1);
            if *n == 0 {
                map.remove(&self.0);
            }
        }
    }
}

fn is_being_read(session_id: &str) -> bool {
    lock(inflight_slot()).contains_key(session_id)
}

/// Keep the cache at [`HISTORY_CACHE_CAP`] by dropping the least recently read
/// session — one nobody has open. The session being read, and any other with a
/// read in flight, are never candidates.
fn evict_cold(map: &mut std::collections::HashMap<String, CachedHistory>, keep: &str) {
    while map.len() >= HISTORY_CACHE_CAP {
        let Some(coldest) = map
            .iter()
            .filter(|(id, _)| id.as_str() != keep && !is_being_read(id))
            .min_by_key(|(_, c)| c.touched)
            .map(|(id, _)| id.clone())
        else {
            return;
        };
        map.remove(&coldest);
    }
}

fn history_events(value: &Value) -> Vec<Value> {
    value
        .get("records")
        .and_then(Value::as_array)
        .map(|entries| {
            entries
                .iter()
                .filter_map(|entry| entry.get("event").cloned())
                .collect()
        })
        .unwrap_or_default()
}

/// One reasoning-effort step a model accepts, as the catalogue names it.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DshEffort {
    /// The value to send as `reasoningEffort` (`"off"`, `"low"`, `"max"`, …).
    pub id: String,
    /// Display label (`"Off"`, `"Low"`, `"Max"`, …).
    pub name: String,
}

/// One selectable model inside a provider group.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DshModelEntry {
    /// The provider-scoped model id, exactly as dsh reports it. Not unique
    /// across groups and **not** what Fleet stores — see [`Self::spec`].
    pub id: String,
    /// Display label.
    pub name: String,
    /// Optional one-liner from the provider.
    pub description: Option<String>,
    /// The `provider/model` string to put in [`SpawnSpec::model`], i.e. what
    /// [`split_model`] parses back into dsh's two fields. Composed here rather
    /// than in the UI so the addressing convention lives next to its parser.
    ///
    /// [`SpawnSpec::model`]: crate::agent_source::SpawnSpec
    pub spec: String,
    /// The effort scale this model accepts, flattened out of the wire's
    /// optional `reasoning` object. **Empty means the model has no reasoning
    /// control at all** (most openrouter entries), which is a real state the UI
    /// must render as "no effort menu" — not as "the menu failed to load".
    pub efforts: Vec<DshEffort>,
    /// The effort dsh picks when the caller names none. `None` even for models
    /// that *do* have an effort scale (openrouter reports scales without a
    /// default), so the UI cannot assume one exists.
    pub default_effort: Option<String>,
}

/// One provider's slice of the catalogue.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DshModelGroup {
    /// The provider id — the first segment of every member's
    /// [`DshModelEntry::spec`] (`"deepseek-official"`, `"openrouter"`).
    pub id: String,
    /// Display label.
    pub name: String,
    pub models: Vec<DshModelEntry>,
}

/// A provider that could not be enumerated at all.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DshModelCatalogFailure {
    pub id: String,
    pub name: String,
    pub message: String,
}

/// dsh's session-independent model catalogue: what the launcher can offer.
///
/// Partial success is the normal case, not an error: `session/modelCatalog` answers `ok`
/// with the providers it *could* reach in `groups` and the ones it could not in
/// `failures`. A caller that treated a non-empty `failures` as a hard error
/// would blank a working DeepSeek list because some third-party route was
/// misconfigured, so both halves come back and the UI decides.
#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, Default, PartialEq)]
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[serde(rename_all = "camelCase")]
pub struct DshModelCatalog {
    pub groups: Vec<DshModelGroup>,
    pub failures: Vec<DshModelCatalogFailure>,
    /// What dsh runs when a caller names no model: its `agent-default-model`
    /// setting, as the same `provider/model` spec the entries carry. This is
    /// what lets a launcher show the *default* model's effort ladder while the
    /// model pill still says "default" — without it the effort menu was empty
    /// until a model was explicitly picked, so the dial looked missing. `None`
    /// when the catalogue names none (older dsh, or no default saved yet).
    #[serde(default)]
    pub default_spec: Option<String>,
    /// The effort that default selection carries, if any.
    #[serde(default)]
    pub default_effort: Option<String>,
}

/// Map an `session/modelCatalog` answer onto [`DshModelCatalog`].
///
/// Split from [`dsh_models`] so the mapping is unit-testable against a recorded
/// payload. Tolerant by construction — a group or model missing `id` is dropped
/// rather than failing the whole catalogue, because a single unparseable route
/// should not cost the user every other model on the machine.
fn parse_model_catalog(value: &Value) -> DshModelCatalog {
    /// A non-empty string field, or `None`.
    fn text(v: &Value, key: &str) -> Option<String> {
        v.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    }
    fn rows(v: &Value, key: &str) -> Vec<Value> {
        v.get(key)
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default()
    }

    let groups = rows(value, "groups")
        .iter()
        .filter_map(|g| {
            let id = text(g, "id")?;
            let models = rows(g, "models")
                .iter()
                .filter_map(|m| {
                    let model_id = text(m, "id")?;
                    // dsh's `reasoning` is optional, and so is the `defaultEffort`
                    // inside it — flattened here so the UI reads one shape.
                    let reasoning = m.get("reasoning");
                    let efforts = reasoning
                        .map(|r| rows(r, "efforts"))
                        .unwrap_or_default()
                        .iter()
                        .filter_map(|e| {
                            let id = text(e, "id")?;
                            let name = text(e, "name").unwrap_or_else(|| id.clone());
                            Some(DshEffort { id, name })
                        })
                        .collect();
                    Some(DshModelEntry {
                        spec: format!("{id}/{model_id}"),
                        name: text(m, "name").unwrap_or_else(|| model_id.clone()),
                        description: text(m, "description"),
                        id: model_id,
                        efforts,
                        default_effort: reasoning.and_then(|r| text(r, "defaultEffort")),
                    })
                })
                .collect();
            Some(DshModelGroup {
                name: text(g, "name").unwrap_or_else(|| id.clone()),
                id,
                models,
            })
        })
        .collect();

    let failures = rows(value, "failures")
        .iter()
        .filter_map(|f| {
            let id = text(f, "id")?;
            Some(DshModelCatalogFailure {
                name: text(f, "name").unwrap_or_else(|| id.clone()),
                id,
                message: text(f, "message").unwrap_or_default(),
            })
        })
        .collect();

    // `default` is dsh's `agent-default-model` selection — the model a session
    // mounts when the launcher names none. Re-spelled as `provider/model` so
    // the UI can look it up among the entries with the same key.
    let default = value.get("default");
    let default_spec = default.and_then(|d| {
        let provider = text(d, "provider")?;
        let model = text(d, "model")?;
        Some(format!("{provider}/{model}"))
    });
    let default_effort = default.and_then(|d| text(d, "reasoningEffort"));

    DshModelCatalog {
        groups,
        failures,
        default_spec,
        default_effort,
    }
}

/// dsh's model catalogue, for the launcher's model / effort menus.
///
/// Session-independent: `session/modelCatalog` takes an empty payload and describes the
/// machine's configured providers, so the answer is the same for every session
/// and needs no id. Reached through [`DshSource::with_client`] like every other
/// read, which starts `dsh web` if it is not already up.
// ── Credential surface (environment wizard) ─────────────────────────────────
//
// dsh is a bring-your-own-key harness: "login" is storing provider API keys.
// The protocol's own discovery rule (credentials.d.ts): there is no
// enumeration RPC — clients learn which credential references exist from the
// settings namespaces' `apiKeyEnv` fields, then drive `credentials/describe`
// (configured/source/writable, never values) and `credentials/set`.

/// Credential reference names learned from `settings/describe` (`apiKeyEnv`
/// fields anywhere in the redacted namespace values).
pub fn dsh_credential_refs() -> Result<Vec<String>, String> {
    let v = DshSource::new().with_client(|client| {
        client
            .call("settings/describe", json!({}))
            .map_err(Into::into)
    })?;
    let mut refs = Vec::new();
    collect_api_key_envs(&v, &mut refs);
    refs.sort();
    refs.dedup();
    Ok(refs)
}

fn collect_api_key_envs(v: &Value, out: &mut Vec<String>) {
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if k == "apiKeyEnv" {
                    if let Some(s) = val.as_str() {
                        if !s.is_empty() {
                            out.push(s.to_string());
                        }
                    }
                }
                collect_api_key_envs(val, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_api_key_envs(item, out);
            }
        }
        _ => {}
    }
}

/// `credentials/describe` for the given refs; returns the raw
/// `{credentials: {ref: {configured, source?, writable}}}` payload (values
/// never ride the wire by design).
pub fn dsh_credentials_describe(refs: Vec<String>) -> Result<Value, String> {
    DshSource::new().with_client(|client| {
        client
            .call("credentials/describe", json!({ "refs": refs }))
            .map_err(Into::into)
    })
}

/// Store one credential value in dsh's writable layer. A `credential-rejected`
/// error means a read-only layer (live environment variable) shadows the ref —
/// surfaced as-is so the wizard can tell the user which env var to clear.
pub fn dsh_credentials_set(reference: &str, value: &str) -> Result<(), String> {
    DshSource::new().with_client(|client| {
        client
            .call(
                "credentials/set",
                json!({ "ref": reference, "value": value }),
            )
            .map(|_| ())
            .map_err(Into::into)
    })
}

/// Remove one credential from the writable layer (idempotent on absent refs).
pub fn dsh_credentials_unset(reference: &str) -> Result<(), String> {
    DshSource::new().with_client(|client| {
        client
            .call("credentials/unset", json!({ "ref": reference }))
            .map(|_| ())
            .map_err(Into::into)
    })
}

pub fn dsh_models() -> Result<DshModelCatalog, String> {
    let value = DshSource::new().with_client(|client| {
        client
            .call("session/modelCatalog", json!({}))
            .map_err(Into::into)
    })?;
    Ok(parse_model_catalog(&value))
}

#[cfg(test)]
mod keep_last_good_tests {
    use super::*;
    use std::time::Instant;

    fn rows(ids: &[&str]) -> Vec<SessionInfo> {
        ids.iter()
            .map(|id| SessionInfo {
                id: id.to_string(),
                jsonl_path: format!("{DSH_URI_PREFIX}{id}"),
                agent_source: "dsh".into(),
                ..Default::default()
            })
            .collect()
    }

    fn ids(v: &[SessionInfo]) -> Vec<&str> {
        v.iter().map(|s| s.id.as_str()).collect()
    }

    #[test]
    fn a_failed_roster_serves_the_last_good_rows_unchanged() {
        let mut slot = None;
        let t0 = Instant::now();
        let first = keep_last_good(&mut slot, Ok(rows(&["a", "b"])), t0);
        let kept = keep_last_good(
            &mut slot,
            Err("stalled".into()),
            t0 + Duration::from_secs(30),
        );
        assert_eq!(ids(&kept), ["a", "b"]);
        // Byte-identical, so the desktop's fingerprint skip treats the outage
        // tick like a quiet one instead of committing it.
        assert_eq!(
            serde_json::to_vec(&first).unwrap(),
            serde_json::to_vec(&kept).unwrap()
        );
    }

    #[test]
    fn a_successful_roster_with_fewer_rows_is_believed() {
        let mut slot = None;
        let t0 = Instant::now();
        keep_last_good(&mut slot, Ok(rows(&["a", "b"])), t0);
        let fewer = keep_last_good(&mut slot, Ok(rows(&["a"])), t0 + Duration::from_secs(3));
        assert_eq!(ids(&fewer), ["a"]);
        let empty = keep_last_good(&mut slot, Ok(Vec::new()), t0 + Duration::from_secs(6));
        assert!(
            empty.is_empty(),
            "dsh reporting zero sessions is not an error"
        );
        let after = keep_last_good(&mut slot, Err("down".into()), t0 + Duration::from_secs(9));
        assert!(
            after.is_empty(),
            "an error keeps the last *answer*, even an empty one"
        );
    }

    #[test]
    fn the_grace_is_measured_from_the_last_success() {
        let mut slot = None;
        let t0 = Instant::now();
        keep_last_good(&mut slot, Ok(rows(&["a"])), t0);
        let just_inside = t0 + LAST_GOOD_SCAN_GRACE - Duration::from_secs(1);
        assert_eq!(
            ids(&keep_last_good(&mut slot, Err("x".into()), just_inside)),
            ["a"]
        );
        let past = t0 + LAST_GOOD_SCAN_GRACE;
        assert!(keep_last_good(&mut slot, Err("x".into()), past).is_empty());
        // Dropped for good: a later error does not resurrect them.
        assert!(
            keep_last_good(&mut slot, Err("x".into()), past + Duration::from_secs(3)).is_empty()
        );
        // A recovery serves and records the fresh roster again.
        let back = keep_last_good(
            &mut slot,
            Ok(rows(&["a", "c"])),
            past + Duration::from_secs(6),
        );
        assert_eq!(ids(&back), ["a", "c"]);
    }

    #[test]
    fn an_error_before_any_success_is_empty() {
        let mut slot = None;
        assert!(keep_last_good(&mut slot, Err("never up".into()), Instant::now()).is_empty());
    }
}

#[cfg(test)]
mod spend_refresh_tests {
    use super::*;
    use crate::dsh_cost::SessionSpend;
    use std::collections::BTreeMap;

    fn info(id: &str) -> SessionInfo {
        SessionInfo {
            id: id.to_string(),
            jsonl_path: format!("{DSH_URI_PREFIX}{id}"),
            agent_source: "dsh".into(),
            ..Default::default()
        }
    }

    fn none() -> std::collections::HashMap<String, (i64, u64)> {
        std::collections::HashMap::new()
    }

    fn spend(at: i64) -> SessionSpend {
        spend_at(at, 0)
    }

    fn spend_at(at: i64, output_tokens: u64) -> SessionSpend {
        SessionSpend {
            usd: Some(0.5),
            priced_calls: 1,
            unpriced_calls: 0,
            priced_at_updated_ms: at,
            priced_at_output_tokens: output_tokens,
        }
    }

    /// A session nobody has ever priced is stale, and one priced at its current
    /// `updatedAt` is not — that pair is the whole convergence rule.
    #[test]
    fn a_never_priced_session_is_stale_and_a_current_one_is_not() {
        let infos = [info("a"), info("b")];
        let updated = [100, 200];
        let mut cache = BTreeMap::new();
        cache.insert("b".to_string(), spend(200));
        assert_eq!(pick_stale_spend(&infos, &updated, &cache, &none()), Some(0));

        cache.insert("a".to_string(), spend(100));
        assert_eq!(
            pick_stale_spend(&infos, &updated, &cache, &none()),
            None,
            "nothing to do once every session is priced at its current updatedAt"
        );
    }

    /// A session that ran again since it was priced comes back into the queue,
    /// and the most recently persisted stale session goes first — so the session
    /// a user is most likely looking at converges soonest.
    #[test]
    fn the_most_recently_persisted_stale_session_goes_first() {
        let infos = [info("old"), info("new")];
        let updated = [100, 300];
        let cache = BTreeMap::from([
            ("old".to_string(), spend(50)),
            ("new".to_string(), spend(200)),
        ]);
        assert_eq!(pick_stale_spend(&infos, &updated, &cache, &none()), Some(1));
    }

    /// The staleness clock must be the roster's `updatedAt`, not the overlaid
    /// activity clock. A running session's activity ticks every event, so keying
    /// on it would re-walk that session's whole history on every 3-second poll —
    /// which is precisely the cost the recorded total exists to avoid.
    #[test]
    fn a_mid_turn_activity_bump_does_not_make_a_priced_session_stale() {
        let mut running = info("live");
        // What `overlay_activity` does during a turn: the activity clock runs far
        // ahead of the last persist.
        running.last_activity_ms = 999_999;
        let infos = [running];
        let updated = [200];
        let cache = BTreeMap::from([("live".to_string(), spend(200))]);
        assert_eq!(pick_stale_spend(&infos, &updated, &cache, &none()), None);
    }

    /// Tokens generated *inside* a turn make a priced session stale again.
    ///
    /// This is the bug the cost readout hit. `updatedAt` is stamped when the
    /// prompt goes in and not touched again until the turn settles, so the
    /// roster's first sight of a new turn is also the moment it re-prices — at
    /// which point the turn has produced nothing. On `updatedAt` alone that
    /// empty answer stays "current" for the whole turn: measured 2026-09-13,
    /// two live sessions sat at `usd: null, pricedCalls: 0` while a direct
    /// re-price of the same ids answered $0.154 over 36 calls and $0.593 over
    /// 85 — so the card read $0.00 and the cost-rate readout, which differences
    /// that total, could only ever read $0.00/min.
    #[test]
    fn a_session_that_generated_more_since_it_was_priced_is_stale() {
        let mut running = info("live");
        running.total_output_tokens = 2_743;
        let infos = [running];
        let updated = [200];

        // Priced at the top of the turn, across zero calls.
        let empty = BTreeMap::from([("live".to_string(), spend_at(200, 0))]);
        assert_eq!(
            pick_stale_spend(&infos, &updated, &empty, &none()),
            Some(0),
            "the turn has generated 2743 tokens since that price was recorded",
        );

        // Priced again after those tokens landed: nothing left to do.
        let caught_up = BTreeMap::from([("live".to_string(), spend_at(200, 2_743))]);
        assert_eq!(
            pick_stale_spend(&infos, &updated, &caught_up, &none()),
            None
        );
    }

    /// A session that cannot be priced must not be retried forever.
    ///
    /// A failed refresh writes no cache entry, so `spend_is_current` stays false
    /// and — before the failure map — the same session was picked again on the
    /// very next poll. Measured on 2026-09-10: one session that never published
    /// a history cursor was retried 14472 times across 36 hours, each attempt
    /// burning the whole cursor budget inside `scan_sessions`.
    #[test]
    fn a_session_that_failed_to_price_is_not_picked_again_at_the_same_updated_at() {
        let infos = [info("broken"), info("ok")];
        let updated = [300, 100];
        // Neither is priced, so both are stale; "broken" would win on recency.
        let cache = BTreeMap::from([("ok".to_string(), spend(50))]);
        assert_eq!(pick_stale_spend(&infos, &updated, &cache, &none()), Some(0));

        let failed = std::collections::HashMap::from([("broken".to_string(), (300, 0))]);
        assert_eq!(
            pick_stale_spend(&infos, &updated, &cache, &failed),
            Some(1),
            "the poll must move on to the next stale session, not re-pick the \
             one it just failed on",
        );
    }

    /// The skip is scoped to the `updatedAt` it failed at, not to the session:
    /// one more turn means genuinely new history, which is worth another try.
    #[test]
    fn a_failed_session_is_retried_once_it_runs_again() {
        let infos = [info("broken")];
        let cache = BTreeMap::new();
        let failed = std::collections::HashMap::from([("broken".to_string(), (300, 0))]);

        assert_eq!(pick_stale_spend(&infos, &[300], &cache, &failed), None);
        assert_eq!(
            pick_stale_spend(&infos, &[400], &cache, &failed),
            Some(0),
            "a new updatedAt means new history — the old failure must not \
             blacklist the session permanently",
        );
    }

    /// Re-pricing runs off the poll tick and nobody is looking at its result, so
    /// it must not wait on the budget that exists for a transcript someone
    /// opened. Every second it waits stalls the whole `scan_sessions` call.
    #[test]
    fn the_pricing_cursor_budget_is_well_under_the_interactive_one() {
        assert!(
            SPEND_CURSOR_TIMEOUT * 4 <= HISTORY_CURSOR_TIMEOUT,
            "background re-pricing ({SPEND_CURSOR_TIMEOUT:?}) must stay far \
             below the interactive read budget ({HISTORY_CURSOR_TIMEOUT:?})",
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_new_session_dir_moves_the_tree_stamp() {
        let root = tempfile::tempdir().unwrap();
        let cwd = root.path().join("--Users-me-proj--");
        std::fs::create_dir(&cwd).unwrap();
        let before = tree_stamp(root.path()).expect("readable root");
        // Filesystem mtimes can be coarse; make the change observable.
        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::create_dir(cwd.join("session-new")).unwrap();
        let after = tree_stamp(root.path()).expect("readable root");
        assert!(after > before, "a session dir in an existing cwd must count");

        std::thread::sleep(std::time::Duration::from_millis(1100));
        std::fs::write(cwd.join("session-new").join("log.jsonl"), b"x").unwrap();
        assert_eq!(
            tree_stamp(root.path()),
            Some(after),
            "writes inside a session must not count as a roster change"
        );
        assert_eq!(tree_stamp(&root.path().join("missing")), None);
    }

    #[test]
    fn only_a_stall_streak_restarts_dsh() {
        assert!(!stall_streak_warrants_restart(1), "one stall is a busy machine");
        assert!(!stall_streak_warrants_restart(2));
        assert!(stall_streak_warrants_restart(3));
        assert!(stall_streak_warrants_restart(7));
    }

    use super::*;

    /// The refusal string as `DshRpcError` renders it, verbatim from a live
    /// cross-server probe on 2026-10-30.
    #[test]
    fn writer_held_is_recognised_from_the_rendered_rpc_error() {
        let e: String = crate::dsh_client::DshRpcError::Rpc {
            code: "session/writer-held".into(),
            message: "session \"session-1\" is already owned by an active write handle".into(),
        }
        .into();
        assert!(is_writer_held(&e), "{e}");
        assert!(!is_writer_held("dsh rpc gateway/internal: boom"));
    }

    #[test]
    fn start_backoff_holds_off_only_inside_the_window() {
        assert_eq!(start_backoff_message(None), None);

        let recent = (std::time::Instant::now(), "lock timed out".to_string());
        let msg = start_backoff_message(Some(&recent)).expect("recent failure backs off");
        assert!(msg.contains("lock timed out"), "{msg}");

        let Some(old_at) =
            std::time::Instant::now().checked_sub(START_FAILURE_BACKOFF + Duration::from_secs(1))
        else {
            return; // monotonic clock too young to rewind that far
        };
        let old = (old_at, "lock timed out".to_string());
        assert_eq!(start_backoff_message(Some(&old)), None);
    }

    #[test]
    fn stall_backoff_holds_off_only_inside_the_window() {
        assert_eq!(stall_backoff_message(None), None);

        let recent = (
            std::time::Instant::now(),
            "session/list timed out".to_string(),
        );
        let msg = stall_backoff_message(Some(&recent)).expect("recent stall backs off");
        assert!(msg.contains("session/list timed out"), "{msg}");

        let Some(old_at) =
            std::time::Instant::now().checked_sub(ROSTER_STALL_BACKOFF + Duration::from_secs(1))
        else {
            return; // monotonic clock too young to rewind that far
        };
        assert_eq!(
            stall_backoff_message(Some(&(old_at, "x".to_string()))),
            None
        );
    }

    #[test]
    fn roster_answers_at_once_while_a_wedge_restart_is_in_flight() {
        assert_eq!(restart_in_flight_message(false), None);
        let msg = restart_in_flight_message(true).expect("an in-flight restart fails the roster fast");
        assert!(msg.contains("restarting"), "{msg}");
    }

    #[test]
    fn wedge_restart_happens_at_most_once_per_interval() {
        assert!(wedge_restart_due(None), "first stall restarts");
        assert!(
            !wedge_restart_due(Some(std::time::Instant::now())),
            "repeat stall backs off"
        );
        let Some(old) =
            std::time::Instant::now().checked_sub(WEDGE_RESTART_INTERVAL + Duration::from_secs(1))
        else {
            return;
        };
        assert!(
            wedge_restart_due(Some(old)),
            "a stall after the interval restarts again"
        );
    }

    #[test]
    fn collect_api_key_envs_walks_namespace_values() {
        // Shape mirrors a live settings/describe: namespaces[].value carries
        // providers.<id>.apiKeyEnv (this machine's real settings.yaml layout).
        let v = json!({
            "writable": true,
            "hasDocument": true,
            "namespaces": [
                { "ns": "llm-pi-ai",
                  "value": { "providers": { "openrouter": { "apiKeyEnv": "OPENROUTER_API_KEY" } } } },
                { "ns": "llm-deepseek",
                  "value": { "apiKeyEnv": "DEEPSEEK_API_KEY" } },
                { "ns": "ui-onboarding", "value": { "welcomeNoticeVersion": "x" } },
                { "ns": "dup", "value": { "nested": [ { "apiKeyEnv": "OPENROUTER_API_KEY" }, { "apiKeyEnv": "" } ] } }
            ]
        });
        let mut refs = Vec::new();
        collect_api_key_envs(&v, &mut refs);
        refs.sort();
        refs.dedup();
        assert_eq!(refs, vec!["DEEPSEEK_API_KEY", "OPENROUTER_API_KEY"]);
    }

    /// Manual smoke against the live dsh server: set → describe(configured)
    /// → unset a throwaway ref. Run with
    /// `cargo test -p claw-fleet-core --lib dsh_credentials_smoke -- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dsh_credentials_smoke_roundtrip() {
        let test_ref = "FLEET_WIZARD_SMOKE_KEY";
        dsh_credentials_set(test_ref, "smoke-value").unwrap();
        let desc = dsh_credentials_describe(vec![test_ref.to_string()]).unwrap();
        println!("describe: {desc}");
        let configured = desc["credentials"][test_ref]["configured"].as_bool();
        dsh_credentials_unset(test_ref).unwrap();
        assert_eq!(configured, Some(true));
        let desc = dsh_credentials_describe(vec![test_ref.to_string()]).unwrap();
        assert_eq!(
            desc["credentials"][test_ref]["configured"].as_bool(),
            Some(false)
        );
    }

    /// Verbatim shape of one `session/list` item observed live.
    fn live_list_item() -> Value {
        json!({
            "sessionId": "session-f8d1103c-db06-45c9-9902-6dc522f0f0ee",
            "updatedAt": 1786739335270u64,
            "running": false,
            "blank": false,
            "cwd": "/tmp",
            "agentPreset": "standard",
            "projections": {
                "asOfSeq": 15,
                "values": {
                    "title": "say hi",
                    "sessionStats": { "turns": 1, "steps": 1 },
                    "tokenUsage": {
                        "uncachedInputTokens": 100,
                        "outputTokens": 20,
                        "cacheReadTokens": 5,
                        "cacheWriteTokens": 2
                    },
                    "contextPressure": { "contextWindow": 1000000 }
                }
            }
        })
    }

    /// A dsh session Fleet spawned must read back as a Fleet-owned task, or the
    /// desktop's "New session" dialog spins forever.
    ///
    /// The Tasks list is `sessions.filter(isFleetOwnedTask)` =
    /// `!isSubagent && isFleetOwnedEntrypoint(entrypoint) && fleetSpawned`, and
    /// the dialog waits for the id it just spawned to appear in *that* list
    /// before swapping the spinner for the session view. dsh sessions came back
    /// `entrypoint: None, fleet_spawned: false` (measured on the installed
    /// build), so the id could never arrive and the spinner never stopped —
    /// while `dsh web` was healthy and the session existed, which is what made
    /// it look like a hang rather than a mismatch.
    #[test]
    fn a_transient_last_turn_failure_reads_as_server_errored() {
        use crate::session_probe::TailVerdict as V;
        assert_eq!(roster_status(false, Some(&V::ServerError)), SessionStatus::ServerErrored);
        // A running session is whatever its live turn is, whatever the log said.
        assert_eq!(roster_status(true, Some(&V::ServerError)), SessionStatus::Active);
        // Permanent failures must never reach the retry: they would fail again.
        for v in [
            V::Fatal("AUTH: invalid api key".into()),
            V::Fatal("ACCOUNT_QUOTA: balance exhausted".into()),
            V::RateLimited,
            V::Ended,
            V::Interrupted,
            V::InFlight,
        ] {
            assert_eq!(roster_status(false, Some(&v)), SessionStatus::Idle, "{v:?}");
        }
        // No log read (not Fleet's session): the roster's plain reading.
        assert_eq!(roster_status(false, None), SessionStatus::Idle);
    }

    #[test]
    fn a_permanent_last_turn_failure_replaces_the_card_preview() {
        use crate::session_probe::TailVerdict as V;
        // Verbatim turn/end from session 46f6d3d5 (OpenRouter 402).
        let line: Value = serde_json::from_str(
            r#"{"type":"turn/end","seq":1402,"time":1792908183416,"data":{"turn":3,"reason":{"kind":"error","error":{"message":"402: {\"message\":\"This request would exceed your available credits given your current in-flight requests. Retry after in-flight requests settle, or add credits.\",\"code\":402,\"metadata\":{\"reason\":\"in_flight_budget_exhausted\",\"limit_source\":\"openrouter_in_flight_budget\",\"headers\":{\"Retry-After\":\"120\"},\"provider_name\":null}}","code":"PI_AI_ERROR"}}}}"#,
        )
        .unwrap();
        let verdict = crate::session_probe::dsh_tail_verdict(&[line]);
        let preview = failure_preview(&verdict).expect("a 402 turn end gets a preview");
        assert!(preview.starts_with("OpenRouter 在飞预算耗尽（402）"), "{preview}");

        assert_eq!(
            failure_preview(&V::Fatal("AUTH: invalid api key".into())).as_deref(),
            Some("API 错误：AUTH: invalid api key")
        );
        // Anything that is not a permanent failure keeps the agent's last words.
        for v in [V::ServerError, V::RateLimited, V::Ended, V::Interrupted, V::InFlight] {
            assert_eq!(failure_preview(&v), None, "{v:?}");
        }
    }

    #[test]
    fn a_fleet_spawned_session_reads_back_as_a_fleet_owned_task() {
        let _lock = crate::session::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        let item = live_list_item();
        let id = item
            .get("sessionId")
            .and_then(Value::as_str)
            .unwrap()
            .to_string();

        // Not spawned by Fleet (a session the user started in dsh's own UI):
        // it belongs in the sessions list, never in the Tasks list.
        let foreign = session_info_from_list_item(&item).expect("mapped");
        assert!(
            !foreign.fleet_spawned,
            "an unrecorded session is not Fleet's"
        );
        assert_eq!(foreign.entrypoint, None);

        // Spawned by Fleet: the spawn path records the marker, and the mapping
        // has to reflect it.
        crate::launch_spec::record_with_entrypoint(
            &id,
            None,
            None,
            Some(crate::session_launch::NEW_SESSION_ENTRYPOINT),
        );
        let owned = session_info_from_list_item(&item).expect("mapped");
        assert!(
            owned.fleet_spawned,
            "a recorded spawn must set fleet_spawned, or isFleetOwnedTask() is false"
        );
        assert_eq!(
            owned.entrypoint.as_deref(),
            Some(crate::session_launch::NEW_SESSION_ENTRYPOINT),
            "entrypoint must be one isFleetOwnedEntrypoint() accepts"
        );
        assert!(
            !owned.is_subagent,
            "a spawned dsh session is a main session"
        );

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
    }

    #[test]
    fn maps_a_live_list_item() {
        let info = session_info_from_list_item(&live_list_item()).expect("mapped");
        assert_eq!(info.id, "session-f8d1103c-db06-45c9-9902-6dc522f0f0ee");
        assert_eq!(info.workspace_path, "/tmp");
        assert_eq!(info.ai_title.as_deref(), Some("say hi"));
        assert_eq!(info.agent_source, "dsh");
        assert_eq!(
            info.jsonl_path,
            "dsh://session-f8d1103c-db06-45c9-9902-6dc522f0f0ee"
        );
        assert_eq!(info.last_activity_ms, 1786739335270);
    }

    /// `session/list`'s `updatedAt` is *not* a last-activity clock: measured
    /// against a live 0.1.2 server on 2026-09-07, a session whose `asOfSeq`
    /// climbed 62587 → 62874 over 40s kept `updatedAt` frozen at the moment its
    /// turn was submitted, 18 minutes earlier. So the mux's event clock has to
    /// win whenever it is newer, or the card reads "18 minutes ago" mid-turn.
    #[test]
    fn a_live_event_clock_overrides_a_stale_updated_at() {
        let mut info = session_info_from_list_item(&live_list_item()).expect("mapped");
        overlay_activity(&mut info, Some(1786739999999));
        assert_eq!(info.last_activity_ms, 1786739999999);
        assert_eq!(info.agent_last_activity_ms, 1786739999999);
        // `created_at_ms` is a different question and stays on the poll.
        assert_eq!(info.created_at_ms, 1786739335270);
    }

    /// Between turns the sockets go quiet, so the last event can be older than
    /// the poll's own timestamp (which the server bumps when it persists the
    /// session). Taking the max rather than the overlay keeps the newer of the
    /// two, and a session nobody has followed keeps the poll untouched.
    #[test]
    fn the_poll_wins_when_the_event_clock_is_older_or_absent() {
        let mut info = session_info_from_list_item(&live_list_item()).expect("mapped");
        overlay_activity(&mut info, Some(1));
        assert_eq!(info.last_activity_ms, 1786739335270);

        overlay_activity(&mut info, None);
        assert_eq!(info.last_activity_ms, 1786739335270);
        assert_eq!(info.agent_last_activity_ms, 1786739335270);
    }

    #[test]
    fn sums_every_input_bucket_into_total_input() {
        let info = session_info_from_list_item(&live_list_item()).expect("mapped");
        // uncached 100 + cacheRead 5 + cacheWrite 2 — cache re-reads included,
        // matching what the other sources report as "tokens sent".
        assert_eq!(info.total_input_tokens, 107);
        assert_eq!(info.total_output_tokens, 20);
    }

    #[test]
    fn running_flag_maps_to_active() {
        let mut item = live_list_item();
        item["running"] = json!(true);
        let info = session_info_from_list_item(&item).expect("mapped");
        assert!(matches!(info.status, SessionStatus::Active));
    }

    #[test]
    fn tolerates_a_session_with_no_projections() {
        // A blank session that never ran carries no projections block.
        let item = json!({
            "sessionId": "session-blank",
            "updatedAt": 1u64,
            "running": false,
            "cwd": "/tmp"
        });
        let info = session_info_from_list_item(&item).expect("mapped");
        assert_eq!(info.ai_title, None);
        assert_eq!(info.total_input_tokens, 0);
    }

    #[test]
    fn rejects_an_item_without_a_session_id() {
        assert!(session_info_from_list_item(&json!({ "cwd": "/tmp" })).is_none());
    }

    /// Shape measured off a live `session/list` on 2026-09-19, after a
    /// `dsh --profile headless` run delegated one read to a subagent.
    fn subagent_list_item() -> Value {
        json!({
            "sessionId": "7d2a072f-443c-478e-be9b-5a9d671ed5ee",
            "updatedAt": 1789794784703u64,
            "running": false,
            "blank": false,
            "parentSessionId": "session-9ba2e49d-36d8-49d1-90bd-500d81a9a433",
            "origin": "subagent",
            "cwd": "/tmp",
            "projections": { "values": {
                "title": "Read secret.txt token",
                "subagent": { "mode": "one-shot", "label": "Read secret.txt token", "seq": 5 }
            }}
        })
    }

    #[test]
    fn the_last_turns_response_becomes_the_card_preview() {
        let mut item = live_list_item();
        item["projections"]["values"]["turnOutline"] = json!([
            { "turn": 1, "seq": 3, "prompt": "first", "response": "an older answer" },
            { "turn": 2, "seq": 9, "prompt": "second", "response": "stdout: `done` — exit code 0…" },
        ]);
        let info = session_info_from_list_item(&item).expect("mapped");
        assert_eq!(
            info.last_message_preview.as_deref(),
            Some("stdout: `done` — exit code 0…")
        );
    }

    /// A session dsh killed mid-turn, and one that has not answered yet, carry
    /// no outline. The card shows nothing rather than an empty quote.
    #[test]
    fn a_session_that_never_answered_has_no_preview() {
        let info = session_info_from_list_item(&live_list_item()).expect("mapped");
        assert_eq!(info.last_message_preview, None);

        let mut empty = live_list_item();
        empty["projections"]["values"]["turnOutline"] =
            json!([{ "turn": 1, "seq": 3, "prompt": "asked", "response": "   " }]);
        let info = session_info_from_list_item(&empty).expect("mapped");
        assert_eq!(info.last_message_preview, None);
    }

    #[test]
    fn a_delegated_session_maps_to_a_subagent() {
        let info = session_info_from_list_item(&subagent_list_item()).expect("mapped");
        assert!(info.is_subagent);
        assert_eq!(
            info.parent_session_id.as_deref(),
            Some("session-9ba2e49d-36d8-49d1-90bd-500d81a9a433")
        );
        assert_eq!(info.agent_type.as_deref(), Some("one-shot"));
        assert_eq!(
            info.agent_description.as_deref(),
            Some("Read secret.txt token")
        );
    }

    /// dsh 0.2 refuses a subagent's follow/page under a plain session address,
    /// so scanning one must leave behind the parent address its reads use.
    #[test]
    fn a_scanned_subagent_is_read_under_its_parent_address() {
        session_info_from_list_item(&subagent_list_item()).expect("mapped");
        assert_eq!(
            crate::dsh_events::session_address("7d2a072f-443c-478e-be9b-5a9d671ed5ee"),
            json!({
                "kind": "subagent",
                "parentSessionId": "session-9ba2e49d-36d8-49d1-90bd-500d81a9a433",
                "childSessionId": "7d2a072f-443c-478e-be9b-5a9d671ed5ee",
                "mode": "one-shot",
            })
        );
    }

    #[test]
    fn an_ordinary_session_stays_a_main_session() {
        let info = session_info_from_list_item(&live_list_item()).expect("mapped");
        assert!(!info.is_subagent);
        assert_eq!(info.parent_session_id, None);
        assert_eq!(info.agent_type, None);
    }

    /// `origin` is the discriminator, not the mere presence of a parent: an
    /// origin dsh may add later that also carries a `parentSessionId` (a fork,
    /// a branch) must not be mistaken for delegated work.
    #[test]
    fn a_parent_link_alone_is_not_a_subagent() {
        let mut item = subagent_list_item();
        item["origin"] = json!("fork");
        let info = session_info_from_list_item(&item).expect("mapped");
        assert!(!info.is_subagent);
        assert_eq!(info.parent_session_id, None);
    }

    /// dsh writes the descriptor one event after the session opens, so a
    /// subagent scanned in that window has `origin` but no `subagent` block.
    /// It is still a subagent — the type and label just are not known yet.
    #[test]
    fn a_subagent_without_its_descriptor_yet_still_maps() {
        let mut item = subagent_list_item();
        item["projections"]["values"]["subagent"] = Value::Null;
        let info = session_info_from_list_item(&item).expect("mapped");
        assert!(info.is_subagent);
        assert_eq!(info.agent_type, None);
        assert_eq!(info.agent_description, None);
        assert_eq!(
            info.parent_session_id.as_deref(),
            Some("session-9ba2e49d-36d8-49d1-90bd-500d81a9a433")
        );
    }

    // ── What the roster itself publishes ─────────────────────────────────────
    //
    // Fixtures verbatim off a live 0.1.5-rc.1 `session/list` (335 sessions,
    // 2026-09-13). Both blocks below sit in `projections.values` alongside the
    // token buckets this file already read.

    fn projections_with(values: Value) -> Value {
        json!({ "values": values })
    }

    /// The route the *last request* used, not the one configured for the next
    /// turn: the card reports what this session is, and for a running session
    /// that is the model generating right now.
    #[test]
    fn the_roster_names_the_route_the_last_request_used() {
        let p = projections_with(json!({
            "modelSelection": {
                "lastUsed": { "provider": "deepseek-official", "model": "deepseek-v4-pro",
                              "reasoningEffort": "high" },
                "next": { "provider": "openrouter", "model": "anthropic/claude-haiku-4.5",
                          "reasoningEffort": "low" }
            }
        }));
        let sel = roster_selection(&p).expect("a selection");
        assert_eq!(
            sel.route.as_deref(),
            Some("deepseek-official/deepseek-v4-pro")
        );
        assert_eq!(sel.effort.as_deref(), Some("high"));
    }

    /// A session that has never taken a turn has no `lastUsed`. `next` is then
    /// the only honest answer — it is what will run the moment it does.
    #[test]
    fn a_session_that_never_ran_falls_back_to_its_configured_route() {
        let p = projections_with(json!({
            "modelSelection": {
                "lastUsed": null,
                "next": { "provider": "deepseek-official", "model": "deepseek-flash" }
            }
        }));
        let sel = roster_selection(&p).expect("a selection");
        assert_eq!(
            sel.route.as_deref(),
            Some("deepseek-official/deepseek-flash")
        );
        assert_eq!(sel.effort, None);
    }

    /// Half a route is not a route: `SessionInfo::model` feeds a price lookup
    /// and a model chip, both of which need `provider/model` whole.
    #[test]
    fn a_selection_missing_half_its_route_yields_no_route() {
        let p = projections_with(json!({
            "modelSelection": { "lastUsed": { "provider": "deepseek-official",
                                              "reasoningEffort": "high" } }
        }));
        let sel = roster_selection(&p).expect("a selection");
        assert_eq!(sel.route, None);
        assert_eq!(sel.effort.as_deref(), Some("high"));
    }

    #[test]
    fn a_roster_item_with_no_model_selection_names_nothing() {
        assert_eq!(roster_selection(&projections_with(json!({}))), None);
    }

    /// Occupancy is `pressureTokens / contextWindow`, the window taken from dsh
    /// rather than guessed from Fleet's model table.
    #[test]
    fn context_pressure_becomes_the_occupancy_fraction() {
        let p = projections_with(json!({
            "contextPressure": { "pressureTokens": 35182, "projectedTokens": 38928,
                                 "contextWindow": 1000000 }
        }));
        let pct = roster_context_percent(&p).expect("a fraction");
        assert!((pct - 0.035182).abs() < 1e-9, "fraction was {pct}");
    }

    /// The fixture roster item carries a `contextPressure` with no
    /// `pressureTokens` — a session that has not yet been measured. No chip is
    /// better than a chip reading 0%.
    #[test]
    fn an_unmeasured_context_reports_no_percentage() {
        let info = session_info_from_list_item(&live_list_item()).expect("mapped");
        assert_eq!(info.context_percent, None);
    }

    /// A zero window would divide by zero; a full one must not exceed 100%.
    #[test]
    fn occupancy_is_clamped_and_a_zero_window_is_refused() {
        let zero = projections_with(json!({
            "contextPressure": { "pressureTokens": 10, "contextWindow": 0 }
        }));
        assert_eq!(roster_context_percent(&zero), None);

        let over = projections_with(json!({
            "contextPressure": { "pressureTokens": 300, "contextWindow": 200 }
        }));
        assert_eq!(roster_context_percent(&over), Some(1.0));
    }

    /// The roster's route beats what reading history taught this process: it is
    /// there on the very first scan, before anything has opened the session.
    #[test]
    fn the_roster_route_reaches_session_info() {
        let mut item = live_list_item();
        item["projections"]["values"]["modelSelection"] = json!({
            "lastUsed": { "provider": "deepseek-official", "model": "deepseek-v4-pro",
                          "reasoningEffort": "high" }
        });
        let info = session_info_from_list_item(&item).expect("mapped");
        assert_eq!(
            info.model.as_deref(),
            Some("deepseek-official/deepseek-v4-pro")
        );
        assert_eq!(info.effort.as_deref(), Some("high"));
    }

    // ── Which model a session runs on ────────────────────────────────────────
    //
    // Before `modelSelection` was noticed in the roster (2026-09-13), the
    // durable log was the only evidence, and it stays the fallback for a roster
    // that names none. It records the route in three places; these fixtures are
    // verbatim events off `session.history`.

    /// [`latest_route`] without its `seq`, which only `remember_model` needs.
    fn model_from_events(events: &[Value]) -> Option<String> {
        latest_route(events).map(|(_, spec)| spec)
    }

    fn header_event() -> Value {
        json!({
            "type": "request/header",
            "seq": 11,
            "time": 1787168057902i64,
            "data": {
                "header": {
                    "config": {
                        "provider": "deepseek-official",
                        "model": "deepseek-v4-flash",
                        "reasoningEffort": "high",
                        "maxTokens": 256000
                    },
                    "adapterDefaults": { "maxTokens": true },
                    "system": "…",
                    "tools": []
                },
                "reason": "initial"
            }
        })
    }

    fn context_event() -> Value {
        json!({
            "type": "request/context",
            "seq": 12,
            "time": 1787168057903i64,
            "data": {
                "provider": "deepseek-official",
                "model": "deepseek-v4-flash",
                "contextWindow": 1000000
            }
        })
    }

    fn reply_event(seq: i64, provider: &str, model: &str) -> Value {
        json!({
            "type": "assistant/message",
            "seq": seq,
            "time": 1787168059480i64,
            "data": {
                "turn": 1,
                "step": 1,
                "message": {
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "嗨，老板！" }],
                    "source": { "kind": "model", "provider": provider, "model": model },
                    "id": "bbb00ec3"
                },
                "usage": { "inputTokens": 14184, "outputTokens": 66 }
            }
        })
    }

    #[test]
    fn reads_the_route_off_an_assistant_reply() {
        let events = vec![reply_event(86, "deepseek-official", "deepseek-v4-pro")];
        assert_eq!(
            model_from_events(&events).as_deref(),
            Some("deepseek-official/deepseek-v4-pro")
        );
    }

    #[test]
    fn a_session_that_has_not_replied_yet_still_names_its_route() {
        // The header lands before the first request goes out, so a session
        // caught mid-first-step has evidence while it has no reply.
        assert_eq!(
            model_from_events(&[header_event()]).as_deref(),
            Some("deepseek-official/deepseek-v4-flash")
        );
        assert_eq!(
            model_from_events(&[context_event()]).as_deref(),
            Some("deepseek-official/deepseek-v4-flash")
        );
    }

    #[test]
    fn the_latest_route_wins_when_the_model_changed_mid_session() {
        // dsh lets a session switch model between turns; the chip must name the
        // one it is on now, not the one it started on.
        let events = vec![
            header_event(),
            context_event(),
            reply_event(86, "deepseek-official", "deepseek-v4-flash"),
            reply_event(140, "openrouter", "anthropic/claude-opus-5"),
        ];
        assert_eq!(
            model_from_events(&events).as_deref(),
            Some("openrouter/anthropic/claude-opus-5"),
            "a page must resolve to its newest route"
        );
    }

    #[test]
    fn a_page_with_no_route_evidence_claims_none() {
        // Chunks, tool traffic and bookkeeping carry no route — and a guess
        // would be shown to the user as fact.
        let events = vec![json!({
            "type": "assistant/chunk",
            "seq": 20,
            "data": { "turn": 1, "step": 1, "chunk": { "type": "text-delta" } }
        })];
        assert_eq!(model_from_events(&events), None);
    }

    #[test]
    fn a_session_whose_history_was_read_reports_its_model() {
        // The roster names no route, so the mapping can only carry one once the
        // session's own events have been through Fleet — which is exactly what
        // opening it in the desktop does.
        let item = live_list_item();
        let id = item.get("sessionId").and_then(Value::as_str).unwrap();
        remember_seen(
            id,
            Seen {
                route: Some((86, "deepseek-official/deepseek-v4-pro".into())),
                effort: None,
            },
        );
        let info = session_info_from_list_item(&item).expect("mapped");
        assert_eq!(
            info.model.as_deref(),
            Some("deepseek-official/deepseek-v4-pro"),
            "the detail header's model chip reads SessionInfo::model"
        );
    }

    // ── Reasoning effort ─────────────────────────────────────────────────────

    #[test]
    fn reads_the_effort_off_a_request_header() {
        assert_eq!(
            latest_effort(&[header_event()]),
            Some((11, "high".to_string()))
        );
    }

    #[test]
    fn the_latest_header_wins_when_the_effort_changed() {
        // dsh appends a fresh header at `change`, so a session that switched
        // effort mid-run has two — the newer one is the one in force.
        let mut changed = header_event();
        changed["seq"] = json!(400);
        changed["data"]["header"]["config"]["reasoningEffort"] = json!("max");
        changed["data"]["reason"] = json!("change");
        assert_eq!(
            latest_effort(&[header_event(), changed.clone()]).map(|(_, e)| e),
            Some("max".to_string())
        );
        // …and the same in the order a `beforeSeq` backfill delivers them.
        assert_eq!(
            latest_effort(&[changed, header_event()]).map(|(_, e)| e),
            Some("max".to_string())
        );
    }

    #[test]
    fn a_model_with_no_reasoning_ladder_reports_no_effort() {
        // Measured: `openrouter/anthropic/claude-haiku-4.5` carries no
        // `reasoningEffort` at all. Absent must stay absent, not become "".
        let mut no_ladder = header_event();
        no_ladder["data"]["header"]["config"]
            .as_object_mut()
            .unwrap()
            .remove("reasoningEffort");
        assert_eq!(latest_effort(&[no_ladder]), None);
        // Nor does a reply or a context event carry one.
        assert_eq!(
            latest_effort(&[context_event(), reply_event(86, "p", "m")]),
            None
        );
    }

    #[test]
    fn folding_a_history_page_records_the_effort_too() {
        let id = "session-effort-fold";
        merge_page(id, &[header_event()], false);
        assert_eq!(
            known_effort(id).as_deref(),
            Some("high"),
            "the effort chip needs the same free ride as the model chip"
        );
        // A later page that names a route but no effort must not erase it.
        merge_page(
            id,
            &[reply_event(900, "deepseek-official", "deepseek-v4-pro")],
            false,
        );
        assert_eq!(known_effort(id).as_deref(), Some("high"));
        forget_history(id);
    }

    #[test]
    fn the_effort_reaches_the_session_info() {
        let item = live_list_item();
        let id = item.get("sessionId").and_then(Value::as_str).unwrap();
        remember_seen(
            id,
            Seen {
                route: None,
                effort: Some((11, "high".into())),
            },
        );
        let info = session_info_from_list_item(&item).expect("mapped");
        assert_eq!(
            info.effort.as_deref(),
            Some("high"),
            "the header's effort chip reads SessionInfo::effort"
        );
    }

    /// For a session Fleet spawned with an explicit `--effort`, the launch spec
    /// already knows — no transcript read needed. It only fills in what the log
    /// has not shown: the header wins when both are known, because it is the
    /// effort a real request went out with.
    #[test]
    fn a_fleet_spawned_session_falls_back_to_its_launch_spec_effort() {
        let _lock = crate::session::fleet_home_lock();
        let tmp = tempfile::tempdir().unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", tmp.path());

        let mut item = live_list_item();
        let id = format!("session-effort-spec-{}", uuid::Uuid::new_v4());
        item["sessionId"] = json!(id);
        crate::launch_spec::record(&id, Some("deepseek-official/deepseek-v4-pro"), Some("max"));

        let info = session_info_from_list_item(&item).expect("mapped");
        assert_eq!(
            info.effort.as_deref(),
            Some("max"),
            "a spawn Fleet recorded needs no transcript read to name its effort"
        );

        // The log's own header outranks the spawn record.
        remember_seen(
            &id,
            Seen {
                route: None,
                effort: Some((400, "high".into())),
            },
        );
        let info = session_info_from_list_item(&item).expect("mapped");
        assert_eq!(info.effort.as_deref(), Some("high"));

        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
    }

    #[test]
    fn folding_a_history_page_records_its_route() {
        let id = "session-model-fold";
        merge_page(
            id,
            &[
                header_event(),
                reply_event(86, "deepseek-official", "deepseek-v4-pro"),
            ],
            false,
        );
        assert_eq!(
            known_model(id).as_deref(),
            Some("deepseek-official/deepseek-v4-pro"),
            "every history read must leave the route behind for the next scan"
        );
        forget_history(id);
    }

    /// Verbatim projections of a session that has run four turns, copied off a
    /// live `session/list` (server started with `dsh web --port 0`).
    fn live_projections() -> Value {
        json!({
            "asOfSeq": 175,
            "values": {
                "sessionStats": { "turns": 4, "steps": 8 },
                "title": "Fleet P4 Probe Echo Command",
                "tokenUsage": {
                    "uncachedInputTokens": 36,
                    "outputTokens": 509,
                    "cacheReadTokens": 60325,
                    "cacheWriteTokens": 10306
                },
                "contextPressure": {
                    "pressureTokens": 9178,
                    "projectedTokens": 9215,
                    "contextWindow": 200000
                },
                "contextBreakdown": {
                    "systemTokens": 1506,
                    "toolsTokens": 6376,
                    "messageTokens": 574
                }
            }
        })
    }

    #[test]
    fn token_breakdown_keeps_the_four_billed_buckets_separate() {
        let b = dsh_token_breakdown_from_projections(&live_projections());
        assert_eq!(b.uncached_input_tokens, 36);
        assert_eq!(b.cache_read_tokens, 60325);
        assert_eq!(b.cache_write_tokens, 10306);
        assert_eq!(b.output_tokens, 509);
        // The rows must sum to the total or the panel's percentages lie.
        assert_eq!(b.total_tokens, 36 + 60325 + 10306 + 509);
        assert_eq!(
            b.uncached_input_tokens + b.cache_read_tokens + b.cache_write_tokens + b.output_tokens,
            b.total_tokens
        );
    }

    #[test]
    fn token_breakdown_reports_context_separately_from_billing() {
        let b = dsh_token_breakdown_from_projections(&live_projections());
        // Context occupancy is a snapshot of the current window, not a running
        // total: 9215 projected against 200k, while 71k tokens were billed.
        assert_eq!(b.projected_tokens, Some(9215));
        assert_eq!(b.context_window, Some(200000));
        let pct = b.context_percent.expect("percent");
        assert!((pct - 9215.0 / 200000.0).abs() < 1e-9, "got {pct}");
        assert!(pct < 0.05, "must not be confused with the 71k billed");
        assert_eq!(b.system_tokens, 1506);
        assert_eq!(b.tools_tokens, 6376);
        assert_eq!(b.message_tokens, 574);
    }

    #[test]
    fn token_breakdown_on_a_blank_session_is_zeroed_not_an_error() {
        // Live shape of a session that never ran: `contextPressure` is `{}`.
        let projections = json!({
            "asOfSeq": 6,
            "values": {
                "tokenUsage": {
                    "uncachedInputTokens": 0,
                    "outputTokens": 0,
                    "cacheReadTokens": 0,
                    "cacheWriteTokens": 0
                },
                "contextPressure": {},
                "contextBreakdown": { "systemTokens": 0, "toolsTokens": 0, "messageTokens": 0 }
            }
        });
        let b = dsh_token_breakdown_from_projections(&projections);
        assert_eq!(b.total_tokens, 0);
        // No window known yet — the panel must show "—", not 0%.
        assert_eq!(b.projected_tokens, None);
        assert_eq!(b.context_percent, None);
    }

    #[test]
    fn token_breakdown_tolerates_a_missing_projections_block() {
        assert_eq!(
            dsh_token_breakdown_from_projections(&json!({})),
            DshTokenBreakdown::default()
        );
    }

    #[test]
    fn token_breakdown_rejects_a_uri_without_a_session_id() {
        // Guards the URI parse without reaching a server: a bare scheme has no
        // id, so this must fail before `with_client` tries to start one.
        let err = dsh_token_breakdown("dsh://").expect_err("no id");
        assert!(err.contains("invalid dsh URI"), "got {err}");
    }

    // ── History cache ─────────────────────────────────────────────────────

    /// A fake `session.history` face that pages the way dsh documents: pages are
    /// cut on append-origin message boundaries, `beforeSeq` walks backwards, and
    /// `maxMessages` counts whole messages — every raw event they own, streaming
    /// chunks included, rides along.
    struct FakeHistory {
        /// `(message index, event)`, in seq order.
        events: Mutex<Vec<(usize, Value)>>,
        calls: Mutex<Vec<(Option<i64>, Option<usize>)>>,
    }

    impl FakeHistory {
        /// A session of `messages` messages, each one a `user/message` followed
        /// by `chunks` streaming chunks — the ratio that makes a full re-read
        /// expensive (62,853 of 63,534 events on the session that motivated the
        /// cache were chunks).
        fn with_messages(messages: usize, chunks: usize) -> Self {
            let mut events = Vec::new();
            let mut seq = 0i64;
            for m in 0..messages {
                events.push((m, wire_user_event(seq, &format!("msg{m}"))));
                seq += 1;
                for _ in 0..chunks {
                    events.push((m, wire_chunk_event(seq)));
                    seq += 1;
                }
            }
            Self {
                events: Mutex::new(events),
                calls: Mutex::new(Vec::new()),
            }
        }

        /// Append one more message, as a live session would between two polls.
        fn append_message(&self, label: &str, chunks: usize) {
            let mut events = self.events.lock().unwrap();
            let mut seq = events
                .last()
                .map_or(0, |(_, e)| e["event"]["seq"].as_i64().unwrap() + 1);
            let m = events.last().map_or(0, |(m, _)| m + 1);
            events.push((m, wire_user_event(seq, label)));
            seq += 1;
            for _ in 0..chunks {
                events.push((m, wire_chunk_event(seq)));
                seq += 1;
            }
        }

        fn fetch(&self, before_seq: Option<i64>, max: Option<usize>) -> Result<Value, String> {
            self.calls.lock().unwrap().push((before_seq, max));
            let events = self.events.lock().unwrap();
            let visible: Vec<&(usize, Value)> = events
                .iter()
                .filter(|(_, e)| match before_seq {
                    Some(before) => e["event"]["seq"].as_i64().unwrap() < before,
                    None => true,
                })
                .collect();
            let mut ids: Vec<usize> = visible.iter().map(|(m, _)| *m).collect();
            ids.dedup();
            let keep: std::collections::HashSet<usize> = match max {
                Some(n) if ids.len() > n => ids[ids.len() - n..].iter().copied().collect(),
                _ => ids.iter().copied().collect(),
            };
            let page: Vec<Value> = visible
                .iter()
                .filter(|(m, _)| keep.contains(m))
                .map(|(_, e)| e.clone())
                .collect();
            let has_more = keep.len() < ids.len();
            Ok(json!({ "records": page, "hasMore": has_more }))
        }

        fn calls(&self) -> Vec<(Option<i64>, Option<usize>)> {
            self.calls.lock().unwrap().clone()
        }
    }

    /// One durable `user/message` event, wrapped the way `session.history`
    /// entries are (`{event, view?}`).
    fn wire_user_event(seq: i64, text: &str) -> Value {
        json!({
            "event": {
                "type": "user/message",
                "seq": seq,
                "time": 1787109640994u64,
                "data": {
                    "source": { "kind": "user" },
                    "content": [{ "type": "text", "text": text }],
                },
            }
        })
    }

    /// A streaming chunk: carried by every page, dropped by `normalize`.
    fn wire_chunk_event(seq: i64) -> Value {
        json!({ "event": { "type": "assistant/chunk", "seq": seq, "data": { "delta": "…" } } })
    }

    fn text_of(record: &Value) -> String {
        record["message"]["content"][0]["text"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    /// The regression this cache exists for: a live-tail poll used to re-request
    /// the caller's tail length as dsh `maxMessages`, and dsh answers that with
    /// every raw event those messages own — 13.3 MB per poll on the session that
    /// motivated this, 99% of it chunks `normalize` throws away. The second read
    /// must ask only for the small refresh window.
    #[test]
    fn a_second_read_refreshes_only_the_tail_window() {
        let id = "session-cache-tail-window";
        forget_history(id);
        let fake = FakeHistory::with_messages(5, 20);

        let first = history_with(id, Some(3), |b, m| fake.fetch(b, m)).unwrap();
        assert_eq!(first.len(), 3, "the tail the caller asked for");
        assert_eq!(text_of(&first[2]), "msg4");

        fake.append_message("msg5", 20);
        let second = history_with(id, Some(3), |b, m| fake.fetch(b, m)).unwrap();

        assert_eq!(
            fake.calls(),
            vec![
                (None, Some(BACKFILL_MESSAGES)),
                (None, Some(TAIL_REFRESH_MESSAGES))
            ],
            "one page cold, then only the refresh window"
        );
        assert_eq!(text_of(&second[2]), "msg5", "the new message is in");
        assert_eq!(second.len(), 3);
    }

    /// A bare tail page is NOT the whole history: measured live on a
    /// 63,534-event session, `session.history` with no `maxMessages` answered
    /// `hasMore: true` carrying only the last 26,510 events. So a full read has
    /// to walk `beforeSeq` back until a page says `hasMore: false` — returning
    /// the first page would silently drop the front of the transcript.
    #[test]
    fn a_full_read_walks_back_until_the_history_is_complete() {
        let id = "session-cache-full";
        forget_history(id);
        // 150 messages against a 60-message page: no single page can hold it.
        let fake = FakeHistory::with_messages(150, 2);

        let all = history_with(id, None, |b, m| fake.fetch(b, m)).unwrap();

        assert_eq!(all.len(), 150, "every message, not just the last page");
        assert_eq!(text_of(&all[0]), "msg0");
        assert_eq!(text_of(&all[149]), "msg149");
        let calls = fake.calls();
        assert!(calls.len() > 1, "one page cannot be the whole history");
        assert!(
            calls[1..].iter().all(|(before, _)| before.is_some()),
            "every page after the tail walks beforeSeq: {calls:?}"
        );
    }

    /// A tail longer than one page pulls earlier pages in, and stops as soon as
    /// it is covered rather than reading the whole session.
    #[test]
    fn a_tail_wider_than_one_page_backfills_but_stops_when_covered() {
        let id = "session-cache-backfill";
        forget_history(id);
        let fake = FakeHistory::with_messages(300, 1);

        let tail = history_with(id, Some(100), |b, m| fake.fetch(b, m)).unwrap();

        assert_eq!(tail.len(), 100);
        assert_eq!(text_of(&tail[99]), "msg299", "anchored at the end");
        assert_eq!(text_of(&tail[0]), "msg200");
        assert!(
            fake.calls().len() < 5,
            "covered in a couple of pages, not by reading all 300: {:?}",
            fake.calls()
        );
    }

    /// A refresh window that does not reach back to where the cache stopped
    /// means messages landed in between. Folding it on would skip them, so the
    /// cache is dropped and the read starts over.
    #[test]
    fn a_gapped_refresh_drops_the_cache_instead_of_skipping_messages() {
        let id = "session-cache-gap";
        forget_history(id);
        let fake = FakeHistory::with_messages(3, 1);
        history_with(id, Some(3), |b, m| fake.fetch(b, m)).unwrap();

        // More new messages than the refresh window covers.
        for i in 0..TAIL_REFRESH_MESSAGES + 3 {
            fake.append_message(&format!("late{i}"), 1);
        }
        let after = history_with(id, Some(20), |b, m| fake.fetch(b, m)).unwrap();

        assert_eq!(
            after.len(),
            3 + TAIL_REFRESH_MESSAGES + 3,
            "nothing skipped: {after:?}"
        );
        assert_eq!(text_of(&after[0]), "msg0");
    }

    /// A poll that finds nothing new must not grow the transcript.
    #[test]
    fn a_refresh_with_no_new_events_changes_nothing() {
        let id = "session-cache-idle";
        forget_history(id);
        let fake = FakeHistory::with_messages(4, 3);

        let first = history_with(id, Some(10), |b, m| fake.fetch(b, m)).unwrap();
        let second = history_with(id, Some(10), |b, m| fake.fetch(b, m)).unwrap();
        assert_eq!(first, second);
        assert_eq!(first.len(), 4);
    }

    /// `n` counts normalized records — the tail Fleet's UI asked for — and is
    /// applied after the fold, not passed to dsh as `maxMessages`.
    #[test]
    fn the_tail_length_trims_normalized_records() {
        let id = "session-cache-trim";
        forget_history(id);
        let fake = FakeHistory::with_messages(6, 5);

        let tail = history_with(id, Some(2), |b, m| fake.fetch(b, m)).unwrap();
        assert_eq!(tail.len(), 2);
        assert_eq!(text_of(&tail[0]), "msg4");
        assert_eq!(text_of(&tail[1]), "msg5");
    }

    /// The cache holds a bounded number of sessions; the one being read is never
    /// the one evicted.
    #[test]
    fn the_cache_is_bounded_and_never_evicts_the_session_being_read() {
        for i in 0..HISTORY_CACHE_CAP + 4 {
            let id = format!("session-cache-cap-{i}");
            let fake = FakeHistory::with_messages(2, 1);
            let out = history_with(&id, Some(2), |b, m| fake.fetch(b, m)).unwrap();
            assert_eq!(out.len(), 2, "{id} read back its own transcript");
        }
        assert!(lock(history_slot()).len() <= HISTORY_CACHE_CAP);
    }

    #[test]
    fn continuity_is_overlap_or_the_very_next_seq() {
        let events = history_events(&json!({
            "records": [wire_user_event(10, "x"), wire_user_event(11, "y")],
        }));
        assert!(page_continues(10, &events), "overlapping page");
        assert!(page_continues(9, &events), "starts exactly after the cache");
        assert!(!page_continues(8, &events), "seq 9 would be skipped");
        assert!(page_continues(5, &[]), "an empty page adds nothing");
    }

    #[test]
    fn folds_key_off_the_cached_seq_span() {
        let events = history_events(&json!({
            "records": [
                wire_user_event(1, "old"),
                wire_user_event(2, "mid"),
                wire_user_event(3, "new"),
            ],
        }));
        assert_eq!(events_after(2, &events).len(), 1);
        assert_eq!(events_before(2, &events).len(), 1);
        assert_eq!(min_seq(&events), Some(1));
        assert_eq!(max_seq(&events), Some(3));
    }

    /// The cost module's input must be the **durable events**, not the
    /// transcript's normalized messages.
    ///
    /// This is the regression that made every dsh session report "no model calls
    /// in this session yet": `session_events` was rewired onto the transcript
    /// walk, which folds each page through `dsh_messages::normalize`, and the
    /// typed `source` / `usage` / `seq` / `time` that pricing reads do not
    /// survive that. Nothing checked the shape, so it failed silently for every
    /// session on the machine.
    #[test]
    fn raw_history_keeps_the_durable_event_shape() {
        let page = |before: Option<i64>, _max: Option<usize>| {
            Ok(match before {
                None => json!({
                    "records": [
                        { "event": { "type": "assistant/message", "seq": 20, "time": 5,
                                     "data": { "usage": { "inputTokens": 7 },
                                               "message": { "source": { "kind": "model",
                                                                        "provider": "deepseek-official",
                                                                        "model": "deepseek-v4-flash" } } } } },
                    ],
                    "hasMore": true
                }),
                Some(20) => json!({
                    "records": [
                        { "event": { "type": "user/message", "seq": 10, "time": 1 } },
                        // Pages overlap at the boundary; the repeat must not be
                        // kept, or the session is charged for it twice.
                        { "event": { "type": "assistant/message", "seq": 20, "time": 5 } },
                    ],
                    "hasMore": false
                }),
                other => panic!("unexpected beforeSeq {other:?}"),
            })
        };
        let events = raw_history_with(page).expect("walk");
        assert_eq!(
            events.len(),
            2,
            "the boundary repeat is dropped: {events:?}"
        );
        assert_eq!(events[0]["seq"], 10, "oldest first");
        assert_eq!(events[1]["type"], "assistant/message");
        assert_eq!(
            events[1].pointer("/data/message/source/provider"),
            Some(&json!("deepseek-official")),
            "the typed source must survive — it is the whole reason this walk exists"
        );
        // …and the cost module must actually find the call in it.
        assert_eq!(crate::dsh_cost::metered_calls(&events).len(), 1);
    }

    #[test]
    fn history_events_keeps_the_durable_event_only() {
        // Entries pair the durable event with a transient host-computed view.
        let value = json!({
            "records": [
                { "event": { "type": "user/message", "seq": 7 }, "view": { "for": "call" } },
                { "event": { "type": "turn/end", "seq": 8 } }
            ],
            "hasMore": false
        });
        let events = history_events(&value);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0]["type"], "user/message");
        assert!(events[0].get("view").is_none(), "the view is not durable");
    }

    #[test]
    fn history_events_on_an_empty_answer() {
        assert!(history_events(&json!({})).is_empty());
    }

    #[test]
    fn owns_only_its_own_scheme() {
        let source = DshSource::new();
        assert!(source.owns_path("dsh://session-abc"));
        assert!(!source.owns_path("codex://rollout-abc"));
        assert!(!source.owns_path("/Users/me/.claude/projects/x/y.jsonl"));
    }

    #[test]
    fn session_id_needs_a_non_empty_tail() {
        assert_eq!(
            DshSource::session_id_of("dsh://session-abc"),
            Some("session-abc")
        );
        assert_eq!(DshSource::session_id_of("dsh://"), None);
        assert_eq!(DshSource::session_id_of("session-abc"), None);
    }

    /// Fleet carries one model string; dsh wants provider and model separately.
    #[test]
    fn splits_a_model_string_at_its_first_slash() {
        assert_eq!(
            split_model("openrouter/anthropic/claude-haiku-4.5"),
            Some(("openrouter", "anthropic/claude-haiku-4.5")),
            "the provider is the first segment; the rest is the model verbatim"
        );
        assert_eq!(
            split_model("deepseek/deepseek-chat"),
            Some(("deepseek", "deepseek-chat"))
        );
    }

    /// A model with no provider cannot be selected, and guessing one would point
    /// the session at a provider the user never configured — leave it on the
    /// harness default instead.
    #[test]
    fn a_model_without_a_provider_selects_nothing() {
        assert_eq!(split_model("claude-haiku-4.5"), None);
        assert_eq!(split_model(""), None);
        assert_eq!(split_model("/model"), None);
        assert_eq!(split_model("provider/"), None);
    }

    #[test]
    fn session_ids_take_dsh_shape() {
        assert_eq!(
            normalize_session_id(Some("session-abc")),
            "session-abc",
            "an id that is already dsh-shaped passes through"
        );
        assert_eq!(
            normalize_session_id(Some("abc")),
            "session-abc",
            "a bare id (Claude's shape) gets the prefix"
        );
        let minted = normalize_session_id(None);
        assert!(minted.starts_with("session-"));
        assert_ne!(minted, normalize_session_id(None), "each mint is unique");
    }

    #[test]
    fn blank_session_ids_are_minted_not_prefixed() {
        assert_ne!(normalize_session_id(Some("   ")), "session-   ");
        assert!(normalize_session_id(Some("   ")).len() > "session-".len());
    }

    /// The spawn path refuses to guess a workspace: `session/create`'s `cwd`
    /// decides where the agent's tools run.
    #[test]
    fn spawn_requires_a_workspace() {
        let err = DshSource::new()
            .spawn(&crate::agent_source::SpawnSpec::default())
            .unwrap_err();
        assert!(err.contains("workspace_path"), "unexpected error: {err}");
    }

    /// The chat preset orchestration, end to end against a scripted `call`: an
    /// ordinary workspace asks dsh nothing, and the chat workspace walks
    /// `agentPresets/list` → `agentPresets/read` → author, then names the preset.
    ///
    /// Repoints both homes, so it holds the shared home lock.
    #[test]
    fn only_a_chat_workspace_resolves_a_preset_and_it_walks_both_rpcs() {
        let _guard = crate::session::fleet_home_lock();
        let base =
            std::env::temp_dir().join(format!("fleet-dsh-preset-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("dsh-home")).unwrap();
        let prev_dsh = std::env::var_os("DSH_HOME");
        let prev_fleet = std::env::var_os("FLEET_HOME");
        std::env::set_var("DSH_HOME", base.join("dsh-home"));
        std::env::set_var("FLEET_HOME", &base);

        let calls = std::cell::RefCell::new(Vec::<String>::new());
        // dsh registers the declaration only after its patch watcher fires, so
        // the roster lists `fleet-chat` from the second read on.
        let lists = std::cell::Cell::new(0usize);
        let call = |method: &str, _payload: Value| -> Result<Value, String> {
            calls.borrow_mut().push(method.to_string());
            if method == "agentPresets/list" {
                lists.set(lists.get() + 1);
            }
            let lists_so_far = lists.get();
            Ok(match method {
                "agentPresets/list" if lists_so_far == 1 => json!({
                    "presets": [{ "id": "standard", "isDefault": true }],
                }),
                "agentPresets/list" => json!({
                    "presets": [
                        { "id": "standard", "isDefault": true },
                        { "id": crate::dsh_chat_preset::CHAT_PRESET_ID, "isDefault": false },
                    ],
                }),
                "agentPresets/read" => json!({
                    "agentPreset": "standard",
                    "trust": "system",
                    "content": "- id: agent-instructions\n  name: 'x'\n  config:\n    maxBytes: 65536\n",
                }),
                other => panic!("unexpected rpc {other}"),
            })
        };

        // An ordinary workspace must not even ask.
        assert_eq!(resolve_chat_preset("/Users/foo/my-project", &call), None);
        assert!(calls.borrow().is_empty(), "no RPC for a normal workspace");

        let chat = base.join(".fleet/chat");
        std::fs::create_dir_all(&chat).unwrap();
        // A pre-0.2 preset directory is a leftover Fleet owns.
        let legacy = base
            .join("dsh-home/.agent-presets")
            .join(crate::dsh_chat_preset::CHAT_PRESET_ID);
        std::fs::create_dir_all(&legacy).unwrap();

        let got = resolve_chat_preset(&chat.to_string_lossy(), &call);
        assert_eq!(got.as_deref(), Some(crate::dsh_chat_preset::CHAT_PRESET_ID));
        assert_eq!(
            *calls.borrow(),
            vec!["agentPresets/list", "agentPresets/read", "agentPresets/list"],
            "the default is read, never hardcoded, and the preset is named only once listed",
        );
        assert!(!legacy.exists(), "the dead 0.1.x preset directory is cleaned up");

        // The declaration lands in the watched patch file and redirects the
        // instruction plugin away from the real $DSH_HOME, which is the whole point.
        let patch = std::fs::read_to_string(base.join("dsh-home/cordis.patch.yml")).unwrap();
        assert!(patch.contains("'@deepseek-ai/dsh-agent-preset'"), "{patch}");
        assert!(patch.contains("dshHome:"), "{patch}");
        assert!(patch.contains("dsh-chat-home"), "{patch}");
        assert!(
            !base.join("dsh-chat-home/AGENTS.md").exists(),
            "the stand-in home must stay empty or the doctrine comes back",
        );

        // An unchanged declaration already on the roster costs no extra list.
        calls.borrow_mut().clear();
        let got = resolve_chat_preset(&chat.to_string_lossy(), &call);
        assert_eq!(got.as_deref(), Some(crate::dsh_chat_preset::CHAT_PRESET_ID));
        assert_eq!(*calls.borrow(), vec!["agentPresets/list", "agentPresets/read"]);

        // A declaration dsh never registers must not be named: naming it fails
        // `session/create` outright, so the spawn falls back to the default.
        std::fs::remove_file(base.join("dsh-home/cordis.patch.yml")).unwrap();
        let never_listed = |method: &str, _: Value| -> Result<Value, String> {
            Ok(match method {
                "agentPresets/list" => json!({ "presets": [{ "id": "standard", "isDefault": true }] }),
                "agentPresets/read" => json!({
                    "content": "- id: agent-instructions\n  name: 'x'\n",
                }),
                other => panic!("unexpected rpc {other}"),
            })
        };
        assert_eq!(
            resolve_chat_preset_within(
                &chat.to_string_lossy(),
                never_listed,
                std::time::Duration::ZERO
            ),
            None
        );

        // A transport failure degrades to "no preset" rather than failing a spawn.
        let failing = |_: &str, _: Value| -> Result<Value, String> { Err("refused".into()) };
        assert_eq!(resolve_chat_preset(&chat.to_string_lossy(), failing), None);

        match prev_dsh {
            Some(v) => std::env::set_var("DSH_HOME", v),
            None => std::env::remove_var("DSH_HOME"),
        }
        match prev_fleet {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn dsh_sessions_expose_no_file_path() {
        // The transcript is a zstd-framed log the server owns; handing out a
        // path would invite a reader that cannot parse it.
        assert_eq!(
            DshSource::new().resolve_file_path("dsh://session-abc"),
            None
        );
    }

    /// Verbatim `session/modelCatalog` value observed live (dsh 0.1.0-rc.7), trimmed to
    /// one model per interesting shape. The three openrouter rows are the whole
    /// reason this mapping is not a one-liner: a model may carry no `reasoning`
    /// object at all, or carry `efforts` with no `defaultEffort`.
    fn live_models_value() -> Value {
        json!({
            "default": {
                "provider": "deepseek-official",
                "model": "deepseek-v4-pro",
                "reasoningEffort": "high"
            },
            "routableProviders": ["deepseek-official", "openrouter"],
            "groups": [
                {
                    "id": "deepseek-official",
                    "name": "DeepSeek",
                    "models": [{
                        "id": "deepseek-v4-pro",
                        "name": "DeepSeek-V4-Pro",
                        "reasoning": {
                            "efforts": [
                                { "id": "off", "name": "Off" },
                                { "id": "low", "name": "Low" },
                                { "id": "high", "name": "High" },
                                { "id": "max", "name": "Max" }
                            ],
                            "defaultEffort": "high"
                        }
                    }]
                },
                {
                    "id": "openrouter",
                    "name": "openrouter",
                    "models": [
                        { "id": "ai21/jamba-large-1.7", "name": "AI21: Jamba Large 1.7" },
                        {
                            "id": "aion-labs/aion-2.0",
                            "name": "AionLabs: Aion-2.0",
                            "reasoning": {
                                "efforts": [
                                    { "id": "off", "name": "Off" },
                                    { "id": "minimal", "name": "Minimal" }
                                ]
                            }
                        },
                        {
                            "id": "anthropic/claude-haiku-4.5",
                            "name": "Anthropic: Claude Haiku 4.5",
                            "description": "Fast and cheap."
                        }
                    ]
                }
            ],
            "failures": []
        })
    }

    #[test]
    /// The catalogue's whole job is to hand the launcher strings that survive
    /// the round trip back into dsh's two fields, so every mapped model's
    /// `spec` must re-split into exactly the provider + model it came from.
    fn the_catalogue_maps_every_group_and_round_trips_each_spec() {
        let cat = parse_model_catalog(&live_models_value());

        assert_eq!(cat.groups.len(), 2, "both providers must survive mapping");
        assert!(cat.failures.is_empty());

        let deepseek = &cat.groups[0];
        assert_eq!(deepseek.id, "deepseek-official");
        assert_eq!(deepseek.name, "DeepSeek");
        assert_eq!(deepseek.models.len(), 1);
        assert_eq!(cat.groups[1].models.len(), 3);

        for group in &cat.groups {
            for model in &group.models {
                assert_eq!(
                    split_model(&model.spec),
                    Some((group.id.as_str(), model.id.as_str())),
                    "{} must address {}/{}",
                    model.spec,
                    group.id,
                    model.id
                );
            }
        }
        // openrouter ids carry their own slash, so the spec is three segments —
        // the case that makes `split_model`'s split-on-*first*-slash load-bearing.
        assert_eq!(
            cat.groups[1].models[2].spec,
            "openrouter/anthropic/claude-haiku-4.5"
        );
    }

    #[test]
    /// dsh publishes a per-model effort scale, which is why Fleet cannot reuse
    /// Claude's or codex's fixed ladder here. The three states a model can be
    /// in — full scale with a default, scale without a default, and no
    /// reasoning control at all — must all come through distinguishable.
    fn effort_scales_come_through_per_model() {
        let cat = parse_model_catalog(&live_models_value());

        let pro = &cat.groups[0].models[0];
        assert_eq!(
            pro.efforts
                .iter()
                .map(|e| e.id.as_str())
                .collect::<Vec<_>>(),
            ["off", "low", "high", "max"]
        );
        assert_eq!(pro.efforts[3].name, "Max");
        assert_eq!(pro.default_effort.as_deref(), Some("high"));

        // No `reasoning` object: an empty scale, not a missing one. The UI hides
        // the effort menu rather than showing a stale ladder from another model.
        let jamba = &cat.groups[1].models[0];
        assert!(jamba.efforts.is_empty());
        assert_eq!(jamba.default_effort, None);

        // A scale with no default — dsh decides, so Fleet must not invent one.
        let aion = &cat.groups[1].models[1];
        assert_eq!(aion.efforts.len(), 2);
        assert_eq!(aion.default_effort, None);

        assert_eq!(
            cat.groups[1].models[2].description.as_deref(),
            Some("Fast and cheap.")
        );
        assert_eq!(cat.groups[0].models[0].description, None);
    }

    #[test]
    /// The catalogue's `default` is what dsh mounts when the launcher leaves
    /// the model on "default", so the launcher needs it to show *that* model's
    /// effort ladder — the dial was invisible until a model was picked by
    /// hand. It comes through as the same `provider/model` spec the entries use,
    /// so the UI can look it up like any pick.
    fn the_catalogue_names_dsh_s_default_selection() {
        let cat = parse_model_catalog(&live_models_value());
        assert_eq!(
            cat.default_spec.as_deref(),
            Some("deepseek-official/deepseek-v4-pro")
        );
        assert_eq!(cat.default_effort.as_deref(), Some("high"));

        // An older dsh (or one with no default saved yet) names none: both
        // absent, not an error and not an invented value.
        let mut without = live_models_value();
        without.as_object_mut().unwrap().remove("default");
        let cat = parse_model_catalog(&without);
        assert_eq!(cat.default_spec, None);
        assert_eq!(cat.default_effort, None);

        // A default with no effort is still a usable model.
        let mut bare = live_models_value();
        bare["default"] =
            json!({ "provider": "openrouter", "model": "anthropic/claude-haiku-4.5" });
        let cat = parse_model_catalog(&bare);
        assert_eq!(
            cat.default_spec.as_deref(),
            Some("openrouter/anthropic/claude-haiku-4.5")
        );
        assert_eq!(cat.default_effort, None);
    }

    /// `session/selectModel` needs a model, so an effort named on its own used
    /// to be dropped silently: `fleet … --effort max` on a dsh session ran at
    /// dsh's default. The effort-only branch must complete itself from the
    /// model the session is on.
    #[test]
    fn an_effort_named_alone_is_applied_to_the_current_model() {
        let current = || Some("deepseek-official/deepseek-v4-pro".to_string());

        // Effort only: resolved against the current model.
        assert_eq!(
            resolve_selection(None, Some("max"), current),
            Some((
                "deepseek-official/deepseek-v4-pro".to_string(),
                Some("max".to_string())
            ))
        );
        // The launchers send "" for "inherit"; that is absent, not a model.
        assert_eq!(
            resolve_selection(Some(""), Some(" low "), current),
            Some((
                "deepseek-official/deepseek-v4-pro".to_string(),
                Some("low".to_string())
            ))
        );

        // A named model wins over the current one, effort or not.
        assert_eq!(
            resolve_selection(Some("openrouter/x/y"), Some("low"), current),
            Some(("openrouter/x/y".to_string(), Some("low".to_string())))
        );
        assert_eq!(
            resolve_selection(Some("openrouter/x/y"), None, current),
            Some(("openrouter/x/y".to_string(), None))
        );

        // Nothing named: no RPC at all, and `current` is never consulted.
        assert_eq!(
            resolve_selection(None, None, || panic!(
                "must not resolve a model for nothing"
            )),
            None
        );
        assert_eq!(
            resolve_selection(Some(""), Some(""), || unreachable!()),
            None
        );

        // Effort only, but no model can be found: drop the effort rather than
        // guess — the old behaviour, now the explicit last resort.
        assert_eq!(resolve_selection(None, Some("max"), || None), None);
    }

    #[test]
    /// `failures` is an **array** of per-provider errors, not a count, and it
    /// arrives alongside a populated `groups` — a route Fleet cannot reach must
    /// not blank the routes it can. (Also the guard against an earlier reading
    /// of this field as a number, which would have parsed to nothing.)
    fn a_failed_provider_does_not_cost_the_working_ones() {
        let mut value = live_models_value();
        value["failures"] = json!([{
            "id": "moonshot",
            "name": "Moonshot",
            "message": "missing credential"
        }]);

        let cat = parse_model_catalog(&value);
        assert_eq!(cat.groups.len(), 2, "the reachable providers still list");
        assert_eq!(cat.failures.len(), 1);
        assert_eq!(cat.failures[0].id, "moonshot");
        assert_eq!(cat.failures[0].message, "missing credential");
    }

    #[test]
    /// An unusable row is dropped, never mapped to a spec that would silently
    /// no-op at `session/selectModel`: `split_model` ignores a string without a
    /// provider prefix, so an id-less model offered in the menu would look
    /// selectable and change nothing.
    fn rows_without_an_id_are_dropped_rather_than_offered() {
        let value = json!({
            "groups": [
                { "name": "no id here", "models": [{ "id": "m", "name": "M" }] },
                {
                    "id": "ok",
                    "name": "OK",
                    "models": [
                        { "name": "nameless" },
                        { "id": "", "name": "blank" },
                        { "id": "good", "name": "Good" }
                    ]
                }
            ],
            "failures": []
        });

        let cat = parse_model_catalog(&value);
        assert_eq!(cat.groups.len(), 1, "the id-less group is dropped");
        assert_eq!(cat.groups[0].id, "ok");
        assert_eq!(cat.groups[0].models.len(), 1);
        assert_eq!(cat.groups[0].models[0].spec, "ok/good");

        // A shape with nothing recognisable is an empty catalogue, not a panic.
        assert_eq!(parse_model_catalog(&json!({})), DshModelCatalog::default());
    }
}

#[cfg(test)]
mod live_probe {
    /// Ad-hoc probe: dump this machine's real dsh model catalog, including each
    /// model's published effort ladder. `-- --ignored --nocapture`.
    #[test]
    #[ignore]
    fn dump_dsh_models() {
        match super::dsh_models() {
            Ok(c) => {
                for g in &c.groups {
                    for m in &g.models {
                        let efforts: Vec<&str> = m.efforts.iter().map(|e| e.id.as_str()).collect();
                        println!(
                            "PROBE\t{}\t{}\tdefault={:?}\tefforts={:?}",
                            g.id, m.spec, m.default_effort, efforts
                        );
                    }
                }
                println!("PROBE-FAILURES {:?}", c.failures);
            }
            Err(e) => println!("PROBE-ERR {e}"),
        }
    }
}
