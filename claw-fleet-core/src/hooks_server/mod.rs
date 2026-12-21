//! Shared lib backing the `fleet serve` and `fleet-hooks-server` binaries.
//!
//! Phase 4 P1 extracted the 3000-line `cmd_serve` body that used to live in
//! `fleet-cli/src/main.rs` into this module so both binaries can call the
//! same `serve()` function instead of trampolining through `execvp`.

pub mod auth;
pub mod cors;
pub mod origin_guard;
pub mod multipart;
pub mod public_files;
pub mod sse;

pub use sse::{handle_sse_upgrade, SseBroadcaster, SseClient};

/// When a decision panel last asked what was outstanding (ms since epoch, 0 =
/// never).
///
/// A second, independent proof that a head is attached, and the sturdier of the
/// two. SSE presence is `client_count() > 0`, which really means "the last
/// write to that socket did not fail" — and a socket can stay writable long
/// after the page behind it is gone or asleep, especially with a tunnel or a
/// buffering proxy in the middle. This one cannot be faked by a live socket:
/// only a mounted decision panel polls `/decisions/pending`, and it does so
/// every 10s for as long as it is watching.
static LAST_DECISION_POLL_MS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// How stale a poll may be and still count as a head being attached. Three
/// missed 10s polls — enough slack for a throttled background tab or a slow
/// round trip, short enough that an agent is not left blocking on a card
/// nobody can see.
const DECISION_POLL_PRESENCE_WINDOW_MS: u64 = 30_000;

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Called by the `/decisions/pending` handler.
pub(crate) fn note_decision_poll() {
    LAST_DECISION_POLL_MS.store(now_ms(), std::sync::atomic::Ordering::Relaxed);
}

/// Whether a decision panel has polled recently enough to count as watching.
fn decision_panel_polling() -> bool {
    poll_is_fresh(
        LAST_DECISION_POLL_MS.load(std::sync::atomic::Ordering::Relaxed),
        now_ms(),
    )
}

/// `last == 0` is the "never polled" sentinel, not a poll at the epoch — which
/// would otherwise be judged as stale-by-56-years and happen to give the same
/// answer, right up until someone widens the window.
fn poll_is_fresh(last: u64, now: u64) -> bool {
    last != 0 && now.saturating_sub(last) <= DECISION_POLL_PRESENCE_WINDOW_MS
}

mod routes_artifacts;
mod routes_audit;
mod routes_core;
mod routes_daily_report;
mod routes_decision;
mod routes_elicitation;
mod routes_explain;
mod routes_explorer;
mod routes_guard;
mod routes_hooks;
mod routes_interaction;
mod routes_library;
mod routes_llm;
mod routes_memory;
mod routes_mobile;
mod routes_notes;
mod routes_plan_approval;
mod routes_proc;
mod routes_resource;
mod routes_schedule;
mod routes_session_state;
mod routes_settings;
mod routes_skills;
mod routes_spawn;
mod routes_wiki;
use routes_artifacts::*;
use routes_audit::*;
use routes_core::*;
use routes_daily_report::*;
use routes_decision::*;
use routes_elicitation::*;
use routes_explain::*;
use routes_explorer::*;
use routes_guard::*;
use routes_hooks::*;
use routes_interaction::*;
use routes_library::*;
use routes_llm::*;
use routes_memory::*;
use routes_mobile::*;
use routes_notes::*;
use routes_plan_approval::*;
use routes_proc::*;
use routes_resource::*;
use routes_schedule::*;
use routes_session_state::*;
use routes_settings::*;
use routes_skills::*;
use routes_spawn::*;
use routes_wiki::*;

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::agent_source::{self, build_sources, find_source_for_path};
use crate::audit;
use crate::claude_analyze;
use crate::daily_report::{
    append_lesson_to_claude_md, generate_lessons_routed,
    generate_report_from_sessions, scan_sessions_for_date, Lesson, ReportStore,
};
use crate::elicitation;
use crate::guard;
use crate::hooks;
use crate::interaction_mode;
use crate::llm_provider::{self, LlmConfig};
use crate::memory;
use crate::plan_approval;
use crate::plugins;
use crate::prd_discipline;
use crate::search_index::SearchIndex;
use crate::session::{get_claude_dir, scan_all_sources, SessionInfo, SessionStatus};
use crate::skills;
use percent_encoding::percent_decode_str;

/// Shared, long-lived serve() state threaded into every route handler.
/// All fields are read-only references (the Arc<Mutex<_>> ones are locked
/// internally); handlers rebind what they need from here.
pub(crate) struct ServeCtx<'a> {
    pub(crate) sources: &'a [Box<dyn crate::agent_source::AgentSource>],
    pub(crate) report_store: &'a std::sync::Arc<std::sync::Mutex<crate::daily_report::ReportStore>>,
    pub(crate) llm_config: &'a std::sync::Arc<std::sync::Mutex<crate::llm_provider::LlmConfig>>,
    pub(crate) audit_history: &'a std::sync::Arc<std::sync::Mutex<crate::audit::AuditHistory>>,
    pub(crate) search_index: &'a crate::search_index::SearchIndex,
    /// The background-refreshed session list. Scan-bearing routes read this
    /// instead of calling `scan_all_sources` on the request; the exceptions
    /// (the `/v1` surface, which must see a just-created session) are called out
    /// where they scan.
    pub(crate) snapshot: &'a std::sync::Arc<crate::session_snapshot::SessionSnapshot>,
}

/// Everything `serve` needs to start.
///
/// One struct rather than a growing argument list, because both entry points
/// build it: the CLI from flags/env, and the desktop app from its own Tauri
/// asset bundle. That is what makes "the app's web UI" and "the cloud
/// container's web UI" literally the same server rather than two lookalikes.
pub struct ServeOptions {
    pub port: u16,
    /// Admin token. May be empty when `no_auth` is set — there is nothing to
    /// present then.
    pub token: String,
    /// Write the actually-bound port here once listening (for `--port 0`).
    pub port_file: Option<std::path::PathBuf>,
    /// Skip the token tiering: the deployment fronts this port with its own
    /// auth gateway. Set by `fleet webui`; never by `fleet serve`.
    pub no_auth: bool,
    /// Web UI bundle. `fleet webui` resolves `--web-root` / `FLEET_WEB_ROOT`
    /// to a directory source; `fleet serve` leaves it unset and stays a pure
    /// API port.
    pub web_assets: Option<crate::web_assets::AssetSource>,
    /// Bind address. `None` keeps the historical behaviour: `FLEET_SERVE_HOST`
    /// if set, loopback otherwise.
    pub host: Option<String>,
    /// Called once the listener is up, with the bind host and the port that was
    /// *actually* bound. Exists because `--port 0` means the caller cannot know
    /// the port it should print until after the bind, and `serve` never returns.
    pub on_listen: Option<Box<dyn FnOnce(&str, u16) + Send>>,
}

impl Default for ServeOptions {
    fn default() -> Self {
        Self {
            port: 7007,
            token: String::new(),
            port_file: None,
            no_auth: false,
            web_assets: None,
            host: None,
            on_listen: None,
        }
    }
}

pub fn serve(opts: ServeOptions) {
    let ServeOptions {
        port,
        token,
        port_file,
        no_auth,
        web_assets: supplied_assets,
        host: requested_host,
        on_listen,
    } = opts;

    // Sweep `~/.fleet/` directories left behind by removed features. Also done
    // on desktop startup; a headless-only install never runs that path, and the
    // data is just as dead there.
    if let Err(e) = crate::launchd::remove_retired_state_dirs() {
        eprintln!("[fleet serve] remove_retired_state_dirs failed: {e}");
    }

    // Reclaim finished turns' live-thinking sidecars. The desktop does the
    // same; a headless-only install would otherwise never sweep them.
    crate::live_thinking::spawn_prune_loop();

    // Remove only legacy token-less dsh servers. Current authenticated records
    // are retained for DshSource to adopt without interrupting an active turn.
    let reaped = crate::dsh_server::reap_orphans();
    if reaped > 0 {
        eprintln!("[fleet serve] reaped {reaped} orphaned dsh web process(es)");
    }

    // A `serve` started as a background job (`fleet serve &` from a script, or
    // under `nohup`) inherits SIGINT — and with nohup SIGHUP — as SIG_IGN, and
    // ctrlc refuses to install a handler when any of the three signals it manages
    // is not SIG_DFL. That failure is silent apart from the log line below, and it
    // takes the whole exit path with it: the `dsh web` this process started is
    // left reparented to init, still holding its port. Twelve such orphans had piled up on one machine. Fleet owns these
    // signals in its own process, so an inherited ignore is cleared first.
    let cleared = crate::process_util::clear_inherited_signal_ignores();
    if !cleared.is_empty() {
        eprintln!(
            "[fleet serve] cleared inherited SIG_IGN for {} so the exit path can install",
            cleared.join(", ")
        );
    }

    if let Err(e) = ctrlc::try_set_handler(move || {
        // The authenticated dsh service is machine-level and must survive a
        // `fleet serve` restart while a turn is still running.
        std::process::exit(0);
    }) {
        eprintln!("[fleet serve] ctrlc handler install failed: {e}");
    }

    let sources = Arc::new(build_sources());

    // The session list every scan-bearing route reads. Refreshed by its own
    // ticker while anyone is reading, so a route costs a clone instead of an
    // RPC to every agent source — see session_snapshot for the staleness
    // contract and for which callers must still scan directly.
    let snapshot = crate::session_snapshot::SessionSnapshot::new(sources.clone());
    snapshot.start_ticker();

    // Open the daily report store.
    let report_store = Arc::new(Mutex::new(ReportStore::open().expect("report store open")));

    // LLM provider config — shared with the desktop app on this host.
    let llm_config: Arc<Mutex<LlmConfig>> = Arc::new(Mutex::new(LlmConfig::load()));
    crate::llm_provider::set_shared_config(llm_config.lock().unwrap().clone());

    // Load the persistent audit history.
    let audit_history = Arc::new(Mutex::new(crate::audit::AuditHistory::load()));

    // Open the full-text search index (stored on the remote host). This handle
    // exists to run the create-or-repair pass exactly once; the request workers
    // below each open their own connection onto the same file (a rusqlite
    // `Connection` is Send but not Sync, so it cannot be shared by reference).
    let search_db_path = crate::session::real_home_dir()
        .expect("cannot determine home dir")
        .join(".fleet")
        .join("fleet-search.db");
    let search_index = SearchIndex::open_at(&search_db_path).unwrap_or_else(|e| {
        eprintln!("[fleet serve] search index open failed, retrying fresh: {e}");
        let _ = std::fs::remove_file(&search_db_path);
        SearchIndex::open_at(&search_db_path).expect("search index open failed twice")
    });

    let sse = SseBroadcaster::new();
    let _ = SESSIONS_SSE.set(sse.clone());

    // Bind host defaults to loopback so a local `fleet serve` is never exposed
    // by accident. The Fleet Cloud lean container overrides it to `0.0.0.0`
    // (env FLEET_SERVE_HOST) so the scoped-token API is reachable from outside
    // the container. The scoped-token whitelist above is what makes binding a
    // wider interface safe for external callers.
    let host = requested_host
        .or_else(|| std::env::var("FLEET_SERVE_HOST").ok())
        .unwrap_or_else(|| "127.0.0.1".to_string());
    let addr = format!("{}:{}", host, port);
    let server = tiny_http::Server::http(&addr).unwrap_or_else(|e| {
        eprintln!("Error: cannot bind to {}: {}", addr, e);
        std::process::exit(1);
    });
    let actual_port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .unwrap_or(port);
    if let Some(pf) = port_file.as_ref() {
        if let Err(e) = std::fs::write(pf, actual_port.to_string()) {
            eprintln!(
                "[fleet serve] failed to write port-file {}: {}",
                pf.display(),
                e
            );
        }
    }
    // Always write the canonical port + token files under ~/.fleet/ so
    // `fleet session status` (called from inside a managed Claude session) can
    // discover the supervisor regardless of how fleet serve was started.
    if let (Some(pp), Some(tp)) = (
        crate::launchd::port_file_path(),
        crate::launchd::token_file_path(),
    ) {
        if let Some(dir) = pp.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let _ = std::fs::write(&pp, actual_port.to_string());
        let _ = std::fs::write(&tp, &token);
    }
    // The relay `http` tunnel replays requests against this very server.
    crate::relay_http::register_loopback_target(&host, actual_port, &token, no_auth);
    {
        use std::io::Write as _;
        println!("FLEET_PROBE_PORT={}", actual_port);
        let _ = std::io::stdout().flush();
    }
    eprintln!(
        "[fleet serve] listening on {}:{} (version {})",
        host,
        actual_port,
        env!("CARGO_PKG_VERSION")
    );

    // ── Usage occupancy sampler ─────────────────────────────────────────────
    // Sample the Claude usage API every 10 minutes so the 24h occupancy chart
    // has continuous coverage even when no desktop UI is actively polling. This
    // is the always-on host for remote setups (the probe machine's usage) and
    // for local users who run `fleet serve`. Idempotent (once-per-process) and
    // self-healing — offline / not-logged-in errors are swallowed and retried.
    crate::account::start_background_sampler(std::time::Duration::from_secs(600));
    // Codex parallel sampler — self-gates on codex being installed each tick.
    crate::codex_source::start_codex_background_sampler(std::time::Duration::from_secs(600));
    // Delete job/proc records that ended more than a week ago, off-thread.
    crate::proc_runner::start_retention_sweeper();

    // Bring up the mobile relay channel if it's configured — on a probe-only
    // machine (no desktop app) this serve process is the agent-side publisher
    // for the mobile web (see the broadcast loop below).
    //
    // Hand the relay this process's warm session list first. Its read-only
    // projections (`today_usage`, polled by the phone every 20s) would otherwise
    // scan every agent source per request, which is the very cost `snapshot`
    // exists to keep off the request path — see `session_snapshot`.
    {
        let snapshot_for_relay = snapshot.clone();
        crate::mobile_relay::set_sessions_provider(move || Some(snapshot_for_relay.sessions()));
    }
    crate::mobile_relay::ensure_ws_client();

    // ── Headless control-plane ticker ──────────────────────────────────────
    // The desktop LocalBackend runs a 30s ticker for auto-resume of
    // rate-limited/errored sessions, delivery of queued follow-up messages,
    // and interruption of hung Codex turns. A headless host (this serve
    // process — the sole control plane in the Fleet Cloud lean container) has
    // no desktop backend, so it must drive that reconciliation itself. The
    // ticker builds its own source set (`AgentSource` is Send+Sync, so this is
    // about not borrowing serve()'s set from a thread that outlives the call
    // frame — the same reason the SSE thread below builds its own) and scans via
    // the same scan_all_sources path the request handlers use. Runs for the life of the process — serve() never
    // returns — so the running flag stays true.
    {
        std::thread::spawn(move || {
            let sources_ticker = build_sources();
            let running = Arc::new(std::sync::atomic::AtomicBool::new(true));
            crate::headless_runtime::run(move || scan_all_sources(&sources_ticker), running);
        });
    }

    // Library uploads interrupted by the last shutdown pick up where they
    // stopped. A desktop running beside this serve may resume them too; the
    // per-batch worker lock lets only one of them run each batch.
    std::thread::spawn(crate::library_ingest::resume_interrupted);
    // Library search index upkeep and background summaries. Running beside a
    // desktop is safe: rows are claimed per item and the hourly budget is
    // shared through the index DB.
    crate::library_summary::spawn_worker();

    // ── Background SSE broadcaster thread ──────────────────────────────────
    // Polls for session changes, waiting alerts, guard/elicitation requests
    // and pushes them to connected SSE clients.
    {
        let sse_bg = sse.clone();
        let snapshot_bg = snapshot.clone();
        std::thread::spawn(move || {
            let mut prev_mobile_clients: usize = 0;
            let mut prev_sessions_seq: u64 = 0;
            // Last keepalive comment written to the SSE clients. See
            // `SseBroadcaster::ping` for why an idle stream still needs bytes:
            // nginx's default `proxy_read_timeout` is 60s, and this loop only
            // writes when something changed, so a quiet minute looks like a hung
            // upstream and the stream gets reaped under the page's feet.
            // 15s leaves a wide margin under that default without being chatty.
            let mut last_ping = std::time::Instant::now();
            const SSE_PING_EVERY: std::time::Duration = std::time::Duration::from_secs(15);
            let mut prev_alert_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut prev_guard_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut prev_elicit_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut prev_plan_approval_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut prev_fleet_ask_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut prev_a2ui_render_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut prev_permission_prompt_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            // Ids already announced as parked (across all channels — request
            // ids are uuids), so the flip is broadcast once instead of on
            // every tick for as long as the card sits there.
            let mut announced_parked: std::collections::HashSet<String> =
                std::collections::HashSet::new();

            loop {
                std::thread::sleep(std::time::Duration::from_secs(2));

                // Mobile relay clients count as consumers too: with no SSE
                // desktop attached but a phone online, the loop must keep
                // scanning so decisions still reach the mobile web. So does a
                // decision panel that is polling `/decisions/pending` — a page
                // whose SSE the deployment's proxy will not pass still sees
                // every card on that poll, and refusing to call it a consumer
                // would have `fleet__ask` reject the question outright.
                if sse_bg.client_count() == 0
                    && !crate::mobile_relay::is_connected()
                    && !decision_panel_polling()
                {
                    continue;
                }

                // Keepalive. Also prunes readers that have gone away, which is
                // what keeps `client_count` (and the consumer heartbeat below)
                // from counting a departed page until the next real broadcast.
                if last_ping.elapsed() >= SSE_PING_EVERY {
                    sse_bg.ping();
                    last_ping = std::time::Instant::now();
                }

                // Something is attached — an SSE client, a phone on the relay, or
                // a decision panel on its poll — so mark this serve as a live
                // consumer and let `fleet guard` / `fleet elicitation` /
                // `fleet__ask` know the head is reachable.
                //
                // Written as `Server`, which is what keeps the claim honest: the
                // loop `continue`s above when nothing is attached, so this line
                // only runs while a head really is, and the reader must not
                // rescue a stale timestamp by noticing this daemon's pid is
                // still alive. Under systemd it always is.
                crate::consumer_heartbeat::write_heartbeat_as(
                    crate::consumer_heartbeat::WriterKind::Server,
                );

                // Reads the same snapshot the routes read rather than scanning
                // again: this loop and a `/sessions` poll used to each pay their
                // own RPC to every source, and its 2s cadence matches the
                // snapshot's refresh interval, so what a client is told still
                // changes as fast as it did.
                //
                // `sessions_if_scanned`, not `sessions`, because the blocking
                // variant put one cold scan in front of every decision card this
                // loop had to deliver — 2.9s alone on Boss's Mac, 7.3s with three
                // serves scanning at once. The roster and the waiting alerts do
                // need a real scan (`[]` there would read as "you have no
                // sessions"), so they sit out the cold tick; the decision
                // sections below only use the list to fill in a card's workspace
                // name and title, and a card that arrives with an unfilled title
                // beats a card that arrives seven seconds late.
                let scanned = snapshot_bg.sessions_if_scanned();
                if let Some(sessions) = scanned.as_ref() {
                    // Pushed as a `sessions-frame`: the rows that changed since
                    // the last frame rather than the whole list (~1.7MB on a
                    // busy box). The frame is broadcast while the tracker lock
                    // is held so frames leave in seq order relative to the
                    // snapshot route.
                    let rows = sessions_as_rows(sessions);
                    // Compared by seq rather than by whether this tick framed:
                    // the snapshot route frames too, and a change it caught
                    // first must still reach the phone.
                    let seq = frame_sessions(&rows);
                    let sessions_changed = seq != prev_sessions_seq;
                    prev_sessions_seq = seq;
                    // Publish to mobile on change, and also when a new mobile
                    // client just came online (it needs an initial snapshot even
                    // if nothing changed since the last one). The relay diffs
                    // its own slimmed snapshot.
                    let mobile_clients = crate::mobile_relay::client_count();
                    if sessions_changed || mobile_clients > prev_mobile_clients {
                        crate::mobile_relay::publish_sessions(&serde_json::Value::Array(rows));
                    }
                    prev_mobile_clients = mobile_clients;

                    // Broadcast waiting alerts (simple detection from session status)
                    let waiting_ids: std::collections::HashSet<String> = sessions
                        .iter()
                        .filter(|s| {
                            !s.is_subagent
                                && s.status == crate::session::SessionStatus::WaitingInput
                                // A live process at WaitingInput is parked on a
                                // decision card / permission prompt, which
                                // notifies on its own — same reading of
                                // `proc_alive` as `maybe_raise` below.
                                && !s.proc_alive
                        })
                        .map(|s| s.id.clone())
                        .collect();
                    for sess in sessions {
                        if waiting_ids.contains(&sess.id) && !prev_alert_ids.contains(&sess.id) {
                            let alert = crate::ui_types::WaitingAlert {
                                session_id: sess.id.clone(),
                                workspace_name: sess.workspace_name.clone(),
                                summary: sess.last_message_preview.clone().unwrap_or_default(),
                                detected_at_ms: std::time::SystemTime::now()
                                    .duration_since(std::time::UNIX_EPOCH)
                                    .unwrap_or_default()
                                    .as_millis()
                                    as u64,
                                jsonl_path: sess.jsonl_path.clone(),
                                source: sess.agent_source.clone(),
                            };
                            if let Ok(json) = serde_json::to_string(&alert) {
                                sse_bg.broadcast("waiting-alert", &json);
                            }
                        }
                    }
                    prev_alert_ids = waiting_ids;
                }
                // Card decoration below. Empty on a cold tick, which
                // `resolve_pending_display`'s "only fill what is missing" rule
                // turns into "fill nothing" rather than "overwrite with blanks".
                let sessions: &[crate::session::SessionInfo] = scanned.as_deref().unwrap_or(&[]);

                // Broadcast new guard requests
                let guard_ids: std::collections::HashSet<String> =
                    guard::list_pending_requests().into_iter().collect();
                for id in &guard_ids {
                    if prev_guard_ids.insert(id.clone()) {
                        if let Some(mut req) = guard::read_request(id) {
                            crate::pending_decisions::decorate(&mut req, sessions);
                            if let Ok(json) = serde_json::to_string(&req) {
                                sse_bg.broadcast("guard-request", &json);
                            }
                            if let Ok(v) = serde_json::to_value(&req) {
                                crate::mobile_relay::publish_decision_created(
                                    "guard",
                                    v,
                                    &format!(
                                        "{} · 命令待审批",
                                        crate::mobile_relay::notify_workspace(&req.workspace_name)
                                    ),
                                    &crate::mobile_relay::notify_preview(&req.command_summary),
                                );
                            }
                        }
                    }
                }
                // Broadcast dismissed guard requests (answered / cleaned up)
                for id in prev_guard_ids.difference(&guard_ids) {
                    if let Ok(json) = serde_json::to_string(id) {
                        sse_bg.broadcast("guard-dismissed", &json);
                    }
                    crate::mobile_relay::publish_decision_resolved("guard", id);
                }
                prev_guard_ids.retain(|id| guard_ids.contains(id));

                // Broadcast new elicitation requests
                let mut elicit_ids: std::collections::HashSet<String> =
                    elicitation::list_pending_requests().into_iter().collect();
                broadcast_parked(
                    &sse_bg,
                    crate::parked::fold_into_pending(
                        &crate::parked::ids_of(crate::parked::ParkedKind::Elicitation),
                        &mut elicit_ids,
                        &prev_elicit_ids,
                        &mut announced_parked,
                    ),
                );
                for id in &elicit_ids {
                    if prev_elicit_ids.insert(id.clone()) {
                        if let Some(mut req) = elicitation::read_request(id).or_else(|| {
                            crate::parked::request_of::<elicitation::ElicitationRequest>(id)
                        }) {
                            crate::pending_decisions::decorate(&mut req, sessions);
                            if let Ok(json) = serde_json::to_string(&req) {
                                sse_bg.broadcast("elicitation-request", &json);
                            }
                            if let Ok(v) = serde_json::to_value(&req) {
                                crate::mobile_relay::publish_decision_created(
                                    "elicitation",
                                    v,
                                    &format!(
                                        "{} · 有问题请示",
                                        crate::mobile_relay::notify_workspace(&req.workspace_name)
                                    ),
                                    &crate::mobile_relay::notify_preview(
                                        req.questions
                                            .first()
                                            .map(|q| q.question.as_str())
                                            .unwrap_or(""),
                                    ),
                                );
                            }
                        }
                    }
                }
                // Broadcast dismissed elicitation requests (answered / cleaned up)
                for id in prev_elicit_ids.difference(&elicit_ids) {
                    if let Ok(json) = serde_json::to_string(id) {
                        sse_bg.broadcast("elicitation-dismissed", &json);
                    }
                    crate::mobile_relay::publish_decision_resolved("elicitation", id);
                    announced_parked.remove(id);
                }
                prev_elicit_ids.retain(|id| elicit_ids.contains(id));

                // Broadcast new plan-approval requests
                let mut plan_approval_ids: std::collections::HashSet<String> =
                    plan_approval::list_pending_requests().into_iter().collect();
                broadcast_parked(
                    &sse_bg,
                    crate::parked::fold_into_pending(
                        &crate::parked::ids_of(crate::parked::ParkedKind::PlanApproval),
                        &mut plan_approval_ids,
                        &prev_plan_approval_ids,
                        &mut announced_parked,
                    ),
                );
                for id in &plan_approval_ids {
                    if prev_plan_approval_ids.insert(id.clone()) {
                        if let Some(mut req) = plan_approval::read_request(id).or_else(|| {
                            crate::parked::request_of::<plan_approval::PlanApprovalRequest>(id)
                        }) {
                            crate::pending_decisions::decorate(&mut req, sessions);
                            if let Ok(json) = serde_json::to_string(&req) {
                                sse_bg.broadcast("plan-approval-request", &json);
                            }
                            if let Ok(v) = serde_json::to_value(&req) {
                                crate::mobile_relay::publish_decision_created(
                                    "plan-approval",
                                    v,
                                    &format!(
                                        "{} · 计划待审批",
                                        crate::mobile_relay::notify_workspace(&req.workspace_name)
                                    ),
                                    &crate::mobile_relay::notify_preview(
                                        req.ai_title.as_deref().unwrap_or("ExitPlanMode 计划审批"),
                                    ),
                                );
                            }
                        }
                    }
                }
                // Broadcast dismissed plan-approval requests (answered / cleaned up)
                for id in prev_plan_approval_ids.difference(&plan_approval_ids) {
                    if let Ok(json) = serde_json::to_string(id) {
                        sse_bg.broadcast("plan-approval-dismissed", &json);
                    }
                    crate::mobile_relay::publish_decision_resolved("plan-approval", id);
                    announced_parked.remove(id);
                }
                prev_plan_approval_ids.retain(|id| plan_approval_ids.contains(id));

                // Broadcast new fleet__ask requests (MCP tool bridge)
                let mut fleet_ask_ids: std::collections::HashSet<String> =
                    crate::mcp_ipc::list_pending_requests()
                        .into_iter()
                        .collect();
                broadcast_parked(
                    &sse_bg,
                    crate::parked::fold_into_pending(
                        &crate::parked::ids_of(crate::parked::ParkedKind::FleetAsk),
                        &mut fleet_ask_ids,
                        &prev_fleet_ask_ids,
                        &mut announced_parked,
                    ),
                );
                for id in &fleet_ask_ids {
                    if prev_fleet_ask_ids.insert(id.clone()) {
                        if let Some(mut req) = crate::mcp_ipc::read_request(id).or_else(|| {
                            crate::parked::request_of::<crate::mcp_ipc::FleetAskRequest>(id)
                        }) {
                            crate::pending_decisions::decorate(&mut req, sessions);
                            if let Ok(json) = serde_json::to_string(&req) {
                                sse_bg.broadcast("fleet-ask-request", &json);
                            }
                            if let Ok(v) = serde_json::to_value(&req) {
                                crate::mobile_relay::publish_decision_created(
                                    "fleet-ask",
                                    v,
                                    &format!(
                                        "{} · 决策卡待处理",
                                        crate::mobile_relay::notify_workspace(&req.workspace_name)
                                    ),
                                    &crate::mobile_relay::notify_preview(
                                        req.ai_title.as_deref().unwrap_or_else(|| {
                                            req.questions
                                                .first()
                                                .map(|q| q.question.as_str())
                                                .unwrap_or("")
                                        }),
                                    ),
                                );
                            }
                        }
                    }
                }
                for id in prev_fleet_ask_ids.difference(&fleet_ask_ids) {
                    if let Ok(json) = serde_json::to_string(id) {
                        sse_bg.broadcast("fleet-ask-dismissed", &json);
                    }
                    crate::mobile_relay::publish_decision_resolved("fleet-ask", id);
                    announced_parked.remove(id);
                }
                prev_fleet_ask_ids.retain(|id| fleet_ask_ids.contains(id));

                // Broadcast new fleet__render_a2ui requests (parallel MCP tool)
                let mut a2ui_render_ids: std::collections::HashSet<String> =
                    crate::mcp_a2ui_ipc::list_pending_requests()
                        .into_iter()
                        .collect();
                broadcast_parked(
                    &sse_bg,
                    crate::parked::fold_into_pending(
                        &crate::parked::ids_of(crate::parked::ParkedKind::A2uiRender),
                        &mut a2ui_render_ids,
                        &prev_a2ui_render_ids,
                        &mut announced_parked,
                    ),
                );
                for id in &a2ui_render_ids {
                    if prev_a2ui_render_ids.insert(id.clone()) {
                        if let Some(mut req) = crate::mcp_a2ui_ipc::read_request(id).or_else(|| {
                            crate::parked::request_of::<crate::mcp_a2ui_ipc::A2uiRenderRequest>(id)
                        }) {
                            crate::pending_decisions::decorate(&mut req, sessions);
                            if let Ok(json) = serde_json::to_string(&req) {
                                sse_bg.broadcast("a2ui-render-request", &json);
                            }
                        }
                    }
                }
                for id in prev_a2ui_render_ids.difference(&a2ui_render_ids) {
                    if let Ok(json) = serde_json::to_string(id) {
                        sse_bg.broadcast("a2ui-render-dismissed", &json);
                    }
                    announced_parked.remove(id);
                }
                prev_a2ui_render_ids.retain(|id| a2ui_render_ids.contains(id));

                // Broadcast new fleet__permission_prompt requests (headless
                // native-permission bridge via --permission-prompt-tool)
                let permission_prompt_ids: std::collections::HashSet<String> =
                    crate::permission_prompt_ipc::list_pending_requests()
                        .into_iter()
                        .collect();
                for id in &permission_prompt_ids {
                    if prev_permission_prompt_ids.insert(id.clone()) {
                        if let Some(mut req) = crate::permission_prompt_ipc::read_request(id) {
                            crate::pending_decisions::decorate(&mut req, sessions);
                            if let Ok(json) = serde_json::to_string(&req) {
                                sse_bg.broadcast("permission-prompt-request", &json);
                            }
                            if let Ok(v) = serde_json::to_value(&req) {
                                crate::mobile_relay::publish_decision_created(
                                    "permission-prompt",
                                    v,
                                    &format!(
                                        "{} · 权限请求",
                                        crate::mobile_relay::notify_workspace(&req.workspace_name)
                                    ),
                                    &crate::mobile_relay::notify_preview(&req.tool_name),
                                );
                            }
                        }
                    }
                }
                for id in prev_permission_prompt_ids.difference(&permission_prompt_ids) {
                    if let Ok(json) = serde_json::to_string(id) {
                        sse_bg.broadcast("permission-prompt-dismissed", &json);
                    }
                    crate::mobile_relay::publish_decision_resolved("permission-prompt", id);
                }
                prev_permission_prompt_ids.retain(|id| permission_prompt_ids.contains(id));
            }
        });
    }

    // Fleet Cloud lean: an optional per-customer **scoped** token. When set, a
    // caller presenting it reaches ONLY the public whitelist (routes::is_public);
    // the admin `token` above keeps full access. Empty/unset disables the tier.
    // Read once at startup — the deployment sets it via compose env.
    let public_token = std::env::var("FLEET_PUBLIC_TOKEN")
        .ok()
        .filter(|s| !s.is_empty());
    if public_token.is_some() {
        eprintln!("[fleet serve] scoped public token enabled (FLEET_PUBLIC_TOKEN); external callers limited to the public API surface");
    }

    // Deployments that put their own auth gateway in front of this port can
    // switch the token tiering off entirely — re-checking here would only be a
    // second scheme to keep in sync. Off unless asked for, so nothing changes
    // for callers that rely on the token.
    // Comes from the caller only — `fleet webui` sets it, `fleet serve` never
    // does. Deliberately not env-readable: the two subcommands are separate
    // deployments with opposite defaults, and an env var in the environment
    // would let one silently become the other.
    let auth_disabled = no_auth;
    if auth_disabled {
        eprintln!("[fleet serve] auth disabled — every request is treated as admin; put an auth gateway in front of this port");
    }

    // Directory holding the web UI's `vite build` output. When set, paths that
    // match no data route are served from it, so the same process answers both
    // the API and the browser UI.
    // Caller-supplied only, for the same reason as `auth_disabled`: resolving
    // FLEET_WEB_ROOT here would let a stray env turn the API port into a web
    // server. `fleet webui` reads that env itself.
    let web_assets = supplied_assets;

    // ── Request worker pool ────────────────────────────────────────────────
    // Every request used to be served from one `for request in
    // server.incoming_requests()` loop on this thread, which made the whole
    // HTTP surface a single queue: a route that scans every agent source
    // (`/sessions`, `/today_usage`, `/guard_pending`, …) is only as fast as the
    // slowest source's RPC, and everything queued behind it inherited that
    // latency — with a 5s dsh, `/health` (one const string) measured 4.25s and,
    // before dsh's own single-flight fix, 26–29s. See
    // fleet-cli/tests/serve_request_concurrency.rs.
    //
    // tiny_http's `Server` is a `Mutex`+`Condvar` queue internally and its
    // `Request` is Send, so N threads can each call `recv()` and be handed a
    // different request. What each worker cannot share is a `rusqlite`
    // `Connection` (Send, not Sync), so every worker opens its own
    // `SearchIndex` handle onto the same WAL database; the pre-flight open
    // above already did the schema/repair pass, so these are plain opens.
    //
    // The main thread runs one worker inline rather than parking, which keeps
    // serve()'s "never returns" contract and the ctrlc handler's ownership of
    // process exit unchanged.
    drop(search_index);

    // ── ACP listener ───────────────────────────────────────────────────────
    // Its own port, not a route here: tiny_http's upgraded stream cannot be
    // split into concurrent halves, and ACP needs the reader parked on the
    // socket while the turn thread streams `session/update`. See
    // `crate::acp::ws` for the full reasoning. Same process, same `authorize`
    // decision — only the socket is separate. A bind failure is logged and
    // skipped: no ACP, but the rest of the server still comes up.
    if let Some(addr) = crate::acp::ws::listen_addr() {
        let acp_auth: crate::acp::ws::Authorizer = {
            let admin = token.clone();
            let public = public_token.clone();
            std::sync::Arc::new(move |presented: Option<&str>| {
                auth::authorize(
                    crate::routes::ACP,
                    presented,
                    &admin,
                    public.as_deref(),
                    auth_disabled,
                )
                .is_allowed()
            })
        };
        match crate::acp::ws::spawn_listener(&addr, sources.clone(), acp_auth) {
            Ok(bound) => eprintln!("[fleet serve] ACP listening on ws://{bound}"),
            // A taken port usually means another Fleet process already owns the
            // ACP surface — normal with several instances on one machine, not a
            // misconfiguration. Say which it is, so nobody goes hunting.
            Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => eprintln!(
                "[fleet serve] ACP not started: {addr} is already in use \
                 (another Fleet instance likely owns it; set FLEET_ACP_PORT to change, \
                 or 0 to disable)"
            ),
            Err(e) => eprintln!("[fleet serve] ACP listener disabled ({addr}: {e})"),
        }
    }

    let workers = worker_count();
    eprintln!("[fleet serve] {workers} request worker(s)");
    // Last thing before the accept loop, i.e. after every other startup line:
    // `fleet webui --lan` prints a QR code here, and a QR code that has been
    // scrolled halfway off the top of the terminal cannot be scanned.
    if let Some(cb) = on_listen {
        cb(&host, actual_port);
    }
    let server = Arc::new(server);
    for _ in 1..workers {
        let server = server.clone();
        let sources = sources.clone();
        let report_store = report_store.clone();
        let llm_config = llm_config.clone();
        let audit_history = audit_history.clone();
        let db_path = search_db_path.clone();
        let token = token.clone();
        let public_token = public_token.clone();
        let web_assets = web_assets.clone();
        let sse = sse.clone();
        let snapshot = snapshot.clone();
        std::thread::spawn(move || {
            run_request_worker(
                server,
                sources,
                report_store,
                llm_config,
                audit_history,
                db_path,
                token,
                public_token,
                auth_disabled,
                web_assets,
                sse,
                snapshot,
            )
        });
    }
    run_request_worker(
        server,
        sources,
        report_store,
        llm_config,
        audit_history,
        search_db_path,
        token,
        public_token,
        auth_disabled,
        web_assets,
        sse,
        snapshot,
    );
}

/// Tell the browser clients that these cards just timed out and were parked.
///
/// One event name for all four channels (the payload is the request id, which
/// is unique across them) — same shape the desktop emits as a Tauri event, so
/// the frontend's `useDecisionEvents` handles both without a branch.
/// Frames the session list for the SSE `sessions-frame` event. Shared by the
/// broadcaster loop and [`routes_core::route_sessions_snapshot`]; both frame
/// through [`frame_sessions`] so every seq they consume is broadcast and the
/// delta chain a client follows has no holes. One per process: a process runs
/// one `serve`.
pub(crate) static SESSIONS_TRACKER: std::sync::Mutex<crate::session_delta::DeltaTracker> =
    std::sync::Mutex::new(crate::session_delta::DeltaTracker::new());

/// The broadcaster [`frame_sessions`] pushes through, set once by `serve`.
static SESSIONS_SSE: std::sync::OnceLock<SseBroadcaster> = std::sync::OnceLock::new();

/// Frame `rows` and, if they changed, broadcast the frame as
/// `sessions-frame`. Returns the tracker's seq afterwards. Broadcasts while
/// holding the tracker lock, so frames leave in seq order.
pub(crate) fn frame_sessions(rows: &[serde_json::Value]) -> u64 {
    let mut tracker = SESSIONS_TRACKER.lock().unwrap();
    if let Some(frame) = tracker.frame(rows) {
        if let (Some(sse), Ok(json)) = (SESSIONS_SSE.get(), serde_json::to_string(&frame)) {
            sse.broadcast("sessions-frame", &json);
        }
    }
    tracker.snapshot().seq()
}

/// The session list as JSON rows, the shape [`SESSIONS_TRACKER`] diffs.
pub(crate) fn sessions_as_rows(sessions: &[crate::session::SessionInfo]) -> Vec<serde_json::Value> {
    sessions
        .iter()
        .filter_map(|s| serde_json::to_value(s).ok())
        .collect()
}

fn broadcast_parked(sse: &sse::SseBroadcaster, ids: Vec<String>) {
    for id in ids {
        if let Ok(json) = serde_json::to_string(&id) {
            sse.broadcast("decision-parked", &json);
        }
    }
}

/// How many threads serve requests.
///
/// Sized to the machine but bounded: the work is mostly waiting on agent-source
/// RPCs and file reads, so a handful is plenty, and each worker costs one
/// SQLite connection plus its share of concurrent scans. `FLEET_SERVE_WORKERS`
/// overrides it (0 or unparseable is ignored) — mainly so a test can pin the
/// pool to one thread and reproduce the serial behaviour on purpose.
fn worker_count() -> usize {
    if let Some(n) = std::env::var("FLEET_SERVE_WORKERS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|n| *n > 0)
    {
        return n;
    }
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(4, 8))
        .unwrap_or(4)
}

/// One request worker: owns the per-thread state a `ServeCtx` borrows, then
/// serves requests until the server shuts down.
#[allow(clippy::too_many_arguments)]
fn run_request_worker(
    server: Arc<tiny_http::Server>,
    sources: Arc<Vec<Box<dyn crate::agent_source::AgentSource>>>,
    report_store: Arc<Mutex<ReportStore>>,
    llm_config: Arc<Mutex<LlmConfig>>,
    audit_history: Arc<Mutex<crate::audit::AuditHistory>>,
    search_db_path: std::path::PathBuf,
    token: String,
    public_token: Option<String>,
    auth_disabled: bool,
    web_assets: Option<crate::web_assets::AssetSource>,
    sse: SseBroadcaster,
    snapshot: Arc<crate::session_snapshot::SessionSnapshot>,
) {
    let search_index = match SearchIndex::open_at(&search_db_path) {
        Ok(idx) => idx,
        Err(e) => {
            // The pre-flight open in serve() already created and repaired this
            // database, so a failure here is not the "stale schema" case and
            // must not re-run the wipe-and-retry (the other workers are using
            // the file). Serving search routes from a worker with no index
            // would answer "no results" instead of failing, so the worker
            // stands down and the rest of the pool carries the load.
            eprintln!("[fleet serve] worker search index open failed, worker not started: {e}");
            return;
        }
    };
    let ctx = &ServeCtx {
        sources: &sources,
        report_store: &report_store,
        llm_config: &llm_config,
        audit_history: &audit_history,
        search_index: &search_index,
        snapshot: &snapshot,
    };
    loop {
        match server.recv() {
            Ok(request) => handle_request(
                ctx,
                request,
                &token,
                public_token.as_deref(),
                auth_disabled,
                web_assets.as_ref(),
                &sse,
            ),
            Err(e) => {
                eprintln!("[fleet serve] recv failed, worker stopping: {e}");
                return;
            }
        }
    }
}

/// Start a loopback-only request server inside a process that runs no
/// `serve` — the desktop app — for the relay `http` tunnel to replay against.
///
/// Only the request workers: none of `serve`'s process-level duties (ctrlc
/// exit handler, port/token discovery files, SSE broadcaster loop, headless
/// ticker, relay client, ACP, library workers). The desktop already owns those
/// roles, and running them twice would duplicate auto-resume and relay
/// publishing. Binds `127.0.0.1:0` with a random admin token that is only ever
/// handed to [`crate::relay_http`], so nothing else on the machine can use it.
pub fn spawn_embedded_loopback() -> Result<crate::relay_http::LoopbackTarget, String> {
    let server = tiny_http::Server::http("127.0.0.1:0").map_err(|e| e.to_string())?;
    let port = server
        .server_addr()
        .to_ip()
        .map(|a| a.port())
        .ok_or("embedded loopback server has no IP address")?;
    let token = format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    );

    let sources = Arc::new(build_sources());
    let snapshot = crate::session_snapshot::SessionSnapshot::new(sources.clone());
    snapshot.start_ticker();
    let report_store = Arc::new(Mutex::new(ReportStore::open()?));
    let llm_config: Arc<Mutex<LlmConfig>> = Arc::new(Mutex::new(LlmConfig::load()));
    let audit_history = Arc::new(Mutex::new(crate::audit::AuditHistory::load()));
    let search_db_path = crate::session::real_home_dir()
        .ok_or("cannot determine home dir")?
        .join(".fleet")
        .join("fleet-search.db");
    // Schema create/repair once, as serve() does, before the workers' plain opens.
    drop(SearchIndex::open_at(&search_db_path).map_err(|e| e.to_string())?);
    let sse = SseBroadcaster::new();

    let server = Arc::new(server);
    for _ in 0..2 {
        let server = server.clone();
        let sources = sources.clone();
        let report_store = report_store.clone();
        let llm_config = llm_config.clone();
        let audit_history = audit_history.clone();
        let db_path = search_db_path.clone();
        let token = token.clone();
        let sse = sse.clone();
        let snapshot = snapshot.clone();
        std::thread::spawn(move || {
            run_request_worker(
                server,
                sources,
                report_store,
                llm_config,
                audit_history,
                db_path,
                token,
                None,
                false,
                None,
                sse,
                snapshot,
            )
        });
    }
    eprintln!("[relay http] embedded loopback server on 127.0.0.1:{port}");
    Ok(crate::relay_http::LoopbackTarget {
        host: "127.0.0.1".to_string(),
        port,
        token: Some(token),
    })
}

/// Serve one request: authorize, then dispatch to its route handler.
#[allow(clippy::too_many_arguments)]
fn handle_request(
    ctx: &ServeCtx,
    request: tiny_http::Request,
    token: &str,
    public_token: Option<&str>,
    auth_disabled: bool,
    web_assets: Option<&crate::web_assets::AssetSource>,
    sse: &SseBroadcaster,
) {
    {
        let url = request.url().to_string();
        let (path, query_str) = match url.split_once('?') {
            Some((p, q)) => (p, q),
            None => (url.as_str(), ""),
        };

        let query = parse_query(query_str);

        // CORS preflight must run before auth: the browser sends OPTIONS **without**
        // the `Authorization` header (that's what it's asking about). After auth,
        // preflight gets 401, and the actual request never goes out — the symptom
        // is just "cross-origin request failed", hiding that preflight died at the gate.
        // See cors.rs for details: enabled only for phone's two data routes,
        // and only when a token gate exists.
        if cors::is_preflight(request.method(), path, auth_disabled) {
            let _ = request.respond(cors::preflight_response());
            return;
        }

        // Auth check — support both the `Authorization: Bearer <t>` header and
        // the `?token=<t>` query param (the latter for SSE EventSource, which
        // cannot set headers). The bare token is compared; see auth::authorize
        // for the admin-vs-scoped tiering.
        let presented: Option<String> = request
            .headers()
            .iter()
            .find(|h| h.field.equiv("authorization"))
            .map(|h| {
                let v = h.value.as_str();
                v.strip_prefix("Bearer ").unwrap_or(v).to_string()
            })
            .or_else(|| query.get("token").cloned());

        let outcome = auth::authorize(
            path,
            presented.as_deref(),
            &token,
            public_token.as_deref(),
            auth_disabled,
        );
        if !outcome.is_allowed() {
            // 401 when nothing was presented, 403 when a token was presented but
            // is wrong or a scoped token reached a non-public path.
            let status = if presented.is_some() { 403 } else { 401 };
            // Rejection must include CORS headers — otherwise the phone **cannot see the status code**:
            // browsers hide missing-CORS responses from JS as a generic network error. Testing shows:
            // with a wrong token, the phone sees "cannot reach this host or it disallows cross-origin",
            // but the real message should be "this host rejected the token" — two very different fixes.
            // Giving the page 401/403 leaks nothing: the response body is empty, and "this port requires
            // a token" is already public knowledge for any request.
            let mut res = tiny_http::Response::empty(status);
            for h in cors::headers(auth_disabled, path) {
                res.add_header(h);
            }
            let _ = request.respond(res);
            return;
        }

        // Cross-origin state-changing requests from browsers (a scripted
        // `/share/` page, or any other site) never reach a handler — see
        // origin_guard.rs for what it lets through and why.
        {
            let hv = |name: &'static str| {
                request
                    .headers()
                    .iter()
                    .find(|h| h.field.equiv(name))
                    .map(|h| h.value.as_str().to_string())
            };
            let (origin, sfs, host, fwd) = (
                hv("Origin"),
                hv("Sec-Fetch-Site"),
                hv("Host"),
                hv("X-Forwarded-Host"),
            );
            let method = request.method().to_string();
            let facts = origin_guard::RequestFacts {
                method: &method,
                path,
                origin: origin.as_deref(),
                sec_fetch_site: sfs.as_deref(),
                host: host.as_deref(),
                forwarded_host: fwd.as_deref(),
                has_authorization: hv("Authorization").is_some(),
            };
            if let origin_guard::Verdict::Reject(why) =
                origin_guard::verdict(&facts, cors::cors_enabled(auth_disabled))
            {
                eprintln!("[fleet serve] refused cross-origin {method} {path}: {why}");
                let _ = request.respond(tiny_http::Response::empty(403));
                return;
            }
        }

        // Side-effect routes take POST only, so a cross-site GET (which
        // origin_guard lets through) cannot trigger them — see routes::POST_ONLY.
        if let Some(res) = method_gate(request.method(), path) {
            let _ = request.respond(res);
            return;
        }

        // Handle SSE endpoint — takes over the connection. Cheap: it upgrades
        // and hands the stream to the broadcaster, so it does not pin a worker.
        if path == "/events" {
            // ACAO used to be sent unconditionally. Multi-device scenarios make cross-origin a real use case,
            // but the auth model must be consistent: an unauthenticated port should not stream decision cards
            // to arbitrary pages. So here too, CORS headers are gated by the token.
            handle_sse_upgrade(request, sse, cors::headers(auth_disabled, path));
            return;
        }

        let json_header: tiny_http::Header = "Content-Type: application/json".parse().unwrap();

        match path {
            crate::routes::HEALTH => route_health(ctx, request, &query, json_header, path),

            crate::routes::FLEET_SKILL => route_fleet_skill(request),

            crate::routes::SESSIONS => route_sessions(ctx, request, &query, json_header, path),
            crate::routes::SESSIONS_SNAPSHOT => {
                routes_core::route_sessions_snapshot(ctx, request, &query, json_header)
            }

            crate::routes::INTERRUPT => route_interrupt(ctx, request, &query, json_header, path),

            crate::routes::INTERRUPT_AGENT_SESSION => {
                route_interrupt_agent_session(request, &query, json_header)
            }

            crate::routes::STOP => route_stop(ctx, request, &query, json_header, path),

            // ── Host settings the Settings panel reads and writes ────────────
            // GET returns the current config, POST saves it (side effects
            // included) and answers with the stored value. The desktop reads
            // the local files directly; these exist for the browser build,
            // which has no host of its own: without them `fleet webui` would
            // paint a toggle that reads as the host's state and saves nowhere.
            // `/resume_session` was re-added separately (POST, with follow-up
            // prompt) for the history panel — see the handler further down.
            crate::routes::AUTO_RESUME_CONFIG => {
                route_auto_resume_config(ctx, request, &query, json_header, path)
            }

            crate::routes::PLAN_REVIVE_CONFIG => {
                route_plan_revive_config(ctx, request, &query, json_header, path)
            }

            crate::routes::RESUME_TRIGGERS_CONFIG => {
                route_resume_triggers_config(ctx, request, &query, json_header, path)
            }

            crate::routes::DECISION_PANEL_CONFIG => {
                route_decision_panel_config(ctx, request, &query, json_header, path)
            }

            // ── OpenAI Responses-compatible public API (Fleet Cloud v2) ──
            // The external customer surface. Internally calls spawn/tail/
            // decision and projects to clean `response` objects.
            _ if path.starts_with("/v1/") => {
                public_files::dispatch(ctx, request, &query, json_header, path)
            }

            // ── Unified /sources/{name}/account and /sources/{name}/usage ──
            _ if path.starts_with(crate::routes::SOURCES_PREFIX) => {
                route_sources_prefix(ctx, request, &query, json_header, path)
            }

            // ── /wiki_asset/<slug>/<version>/<rel…> — path form of WIKI_FILE,
            // so a published index.html's relative assets resolve in a tab.
            _ if path.starts_with(crate::routes::WIKI_ASSET_PREFIX) => {
                route_wiki_asset_prefix(ctx, request, &query, json_header, path)
            }

            // ── /decision_asset/<id>/<qidx>/<rel…> — path form of
            // DECISION_ASSET, so a card's <img src="chart.png"> resolves.
            _ if path.starts_with(crate::routes::DECISION_ASSET_PREFIX) => {
                route_decision_asset_prefix(ctx, request, &query, json_header, path)
            }

            // ── /share/<token> — a public share link's artifact bytes. Reached
            // without a token (routes::is_tokenless); 404 for every failure.
            _ if path.starts_with(crate::routes::SHARE_PREFIX) => {
                route_share(ctx, request, &query, json_header, path)
            }

            crate::routes::SETUP_STATUS => {
                route_setup_status(ctx, request, &query, json_header, path)
            }

            crate::routes::HARNESS_STATUSES => {
                route_harness_statuses(ctx, request, &query, json_header, path)
            }

            // The environment panel's *actions*. POST-only: each one spawns a
            // subprocess on this host, so a GET (which a browser will issue on
            // its own — prefetch, history restore) must not trigger one.
            crate::routes::HARNESS_INSTALL if request.method() == &tiny_http::Method::Post => {
                route_harness_install(ctx, request, json_header)
            }
            crate::routes::HARNESS_UPDATE if request.method() == &tiny_http::Method::Post => {
                route_harness_update(ctx, request, json_header)
            }
            crate::routes::HARNESS_INSTALL_NODE if request.method() == &tiny_http::Method::Post => {
                route_harness_install_node(ctx, request, json_header)
            }

            crate::routes::USAGE_SUMMARIES => {
                route_usage_summaries(ctx, request, &query, json_header, path)
            }

            crate::routes::TODAY_USAGE => {
                route_today_usage(ctx, request, &query, json_header, path)
            }

            crate::routes::CLOUD_USAGE => {
                route_cloud_usage(ctx, request, &query, json_header, path)
            }

            crate::routes::TODAY_USAGE_BREAKDOWN => {
                route_today_usage_breakdown(ctx, request, &query, json_header, path)
            }

            crate::routes::USAGE_RANGE_BREAKDOWN => {
                route_usage_range_breakdown(ctx, request, &query, json_header, path)
            }

            crate::routes::SESSION_DECISIONS => {
                route_session_decisions(ctx, request, &query, json_header, path)
            }

            crate::routes::SESSION_NOTES => route_session_notes(request, &query, json_header),

            crate::routes::SESSION_NOTE => route_session_note(request, &query, json_header),

            crate::routes::SESSION_NOTES_SEARCH => {
                route_session_notes_search(request, &query, json_header)
            }

            crate::routes::SESSION_EXPLAIN => route_session_explain(request, &query, json_header),

            crate::routes::SESSION_EXPLAINS => route_session_explains(request, &query, json_header),

            crate::routes::SESSION_EXPLAIN_DISMISS => {
                route_session_explain_dismiss(request, json_header)
            }

            crate::routes::MESSAGES => route_messages(ctx, request, &query, json_header, path),

            crate::routes::TOOL_RESULT => {
                route_tool_result(ctx, request, &query, json_header, path)
            }

            crate::routes::FILE_SIZE => route_file_size(ctx, request, &query, json_header, path),

            crate::routes::TAIL => route_tail(ctx, request, &query, json_header, path),

            crate::routes::MEMORIES => route_memories(ctx, request, &query, json_header, path),

            crate::routes::LOOPS => route_loops(ctx, request, &query, json_header, path),

            crate::routes::SCHEDULES => route_schedules(ctx, request, &query, json_header, path),

            crate::routes::ROUTINES => route_routine_create(ctx, request, &query, json_header, path),

            crate::routes::PROJECTS => route_projects(ctx, request, &query, json_header, path),

            crate::routes::PROJECTS_ARCHIVE => {
                route_project_archive(ctx, request, &query, json_header, path)
            }

            crate::routes::LOOP_CANCEL => {
                route_loop_cancel(ctx, request, &query, json_header, path)
            }

            crate::routes::SCHEDULE_CANCEL => {
                route_schedule_cancel(ctx, request, &query, json_header, path)
            }

            crate::routes::SCHEDULE_UPDATE => {
                route_schedule_update(ctx, request, &query, json_header, path)
            }

            crate::routes::LOOP_UPDATE => {
                route_loop_update(ctx, request, &query, json_header, path)
            }

            crate::routes::LIVE_THINKING => {
                route_live_thinking(ctx, request, &query, json_header, path)
            }

            crate::routes::MEMORY_CONTENT => {
                route_memory_content(ctx, request, &query, json_header, path)
            }

            crate::routes::MEMORY_HISTORY => {
                route_memory_history(ctx, request, &query, json_header, path)
            }

            crate::routes::HANDOFF_CHAIN => {
                route_handoff_chain(ctx, request, &query, json_header, path)
            }

            // ── Artifact store ────────────────────────────────────────
            crate::routes::ARTIFACTS => route_artifacts(ctx, request, &query, json_header, path),

            crate::routes::ARTIFACT => route_artifact(ctx, request, &query, json_header, path),

            crate::routes::ARTIFACT_USAGE => {
                route_artifact_usage(ctx, request, &query, json_header, path)
            }

            // The one bytes-answering route that honours `Range`/`206`.
            crate::routes::ARTIFACT_BLOB => {
                route_artifact_blob(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_ADD if request.method() == &tiny_http::Method::Post => {
                route_artifact_add(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_UPDATE if request.method() == &tiny_http::Method::Post => {
                route_artifact_update(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_DELETE if request.method() == &tiny_http::Method::Post => {
                route_artifact_delete(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_ROLLBACK if request.method() == &tiny_http::Method::Post => {
                route_artifact_rollback(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_FOLDER_ZIP_PLAN => {
                route_artifact_folder_zip_plan(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_FOLDER_ZIP => {
                route_artifact_folder_zip(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_FOLDERS => {
                route_artifact_folders(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_FOLDER_CREATE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_artifact_folder_create(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_FOLDER_DELETE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_artifact_folder_delete(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_FOLDER_RENAME
                if request.method() == &tiny_http::Method::Post =>
            {
                route_artifact_folder_rename(ctx, request, &query, json_header, path)
            }

            // Share-link management (admin-only; the public read is the
            // `/share/` prefix arm above).
            crate::routes::ARTIFACT_SHARES => {
                route_artifact_shares(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_SHARE_CREATE if request.method() == &tiny_http::Method::Post => {
                route_artifact_share_create(ctx, request, &query, json_header, path)
            }

            crate::routes::ARTIFACT_SHARE_REVOKE if request.method() == &tiny_http::Method::Post => {
                route_artifact_share_revoke(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_TREE => route_library_tree(ctx, request, &query, json_header, path),
            crate::routes::LIBRARY_FOLDER_ITEMS => {
                route_library_folder_items(ctx, request, &query, json_header, path)
            }
            crate::routes::LIBRARY_EXPORT => route_library_export(ctx, request, &query, json_header, path),
            crate::routes::LIBRARY_SEARCH => {
                route_library_search(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_FOLDER_CREATE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_folder_create(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_FOLDER_DESCRIBE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_folder_describe(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_FOLDER_ACCEPT
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_folder_accept(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_FOLDER_DELETE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_folder_delete(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_FOLDER_RENAME
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_folder_rename(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_MOVE if request.method() == &tiny_http::Method::Post => {
                route_library_move(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_CREATE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_ingest_create(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_UPLOAD
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_ingest_upload(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_START
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_ingest_start(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_BATCHES => {
                route_library_ingest_batches(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_BATCH => {
                route_library_ingest_batch(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_UNDO if request.method() == &tiny_http::Method::Post => {
                route_library_ingest_undo(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_MOVE if request.method() == &tiny_http::Method::Post => {
                route_library_ingest_move(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_INGEST_DISMISS
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_ingest_dismiss(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_BACKFILL_STATUS => {
                route_library_backfill_status(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_BACKFILL_START
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_backfill_start(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_BACKFILL_STOP
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_backfill_stop(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_REFILE_PLAN => {
                route_library_refile_plan(ctx, request, &query, json_header, path)
            }

            crate::routes::LIBRARY_REFILE_START
                if request.method() == &tiny_http::Method::Post =>
            {
                route_library_refile_start(ctx, request, &query, json_header, path)
            }

            crate::routes::WIKI_DOCS => route_wiki_docs(ctx, request, &query, json_header, path),

            crate::routes::WIKI_DOC => route_wiki_doc(ctx, request, &query, json_header, path),

            crate::routes::WIKI_FILE => route_wiki_file(ctx, request, &query, json_header, path),

            crate::routes::DECISION_ASSET => {
                route_decision_asset(ctx, request, &query, json_header, path)
            }
            crate::routes::SESSION_IMAGES => {
                route_session_images(ctx, request, &query, json_header, path)
            }
            crate::routes::SESSION_IMAGE => {
                route_session_image(ctx, request, &query, json_header, path)
            }

            crate::routes::WIKI_SEARCH => {
                route_wiki_search(ctx, request, &query, json_header, path)
            }

            crate::routes::WIKI_EXPORT => {
                route_wiki_export(ctx, request, &query, json_header, path)
            }

            crate::routes::WIKI_DELETE if request.method() == &tiny_http::Method::Post => {
                route_wiki_delete(ctx, request, &query, json_header, path)
            }

            crate::routes::WIKI_MOVE if request.method() == &tiny_http::Method::Post => {
                route_wiki_move(ctx, request, &query, json_header, path)
            }

            // Folder ops. `to: ""` dissolves the folder into the tree root.
            crate::routes::WIKI_MOVE_FOLDER if request.method() == &tiny_http::Method::Post => {
                route_wiki_move_folder(ctx, request, &query, json_header, path)
            }

            crate::routes::WIKI_DELETE_FOLDER if request.method() == &tiny_http::Method::Post => {
                route_wiki_delete_folder(ctx, request, &query, json_header, path)
            }

            // Publish from text rather than a path: the desktop reader has the
            // markdown in hand, and on a remote workspace there is no local file
            // for the server to read anyway.
            crate::routes::WIKI_PUBLISH_TEXT if request.method() == &tiny_http::Method::Post => {
                route_wiki_publish_text(ctx, request, &query, json_header, path)
            }

            crate::routes::TASK_PLANS => route_task_plans(ctx, request, &query, json_header, path),
            crate::routes::PLAN_FOREST => {
                route_plan_forest(ctx, request, &query, json_header, path)
            }

            crate::routes::SKILLS => route_skills(ctx, request, &query, json_header, path),

            crate::routes::SKILL_SYNC => route_skill_sync(ctx, request, &query, json_header, path),

            crate::routes::SKILL_AUTOSYNC => {
                route_skill_autosync(ctx, request, &query, json_header, path)
            }

            crate::routes::PLUGINS => route_plugins(ctx, request, &query, json_header, path),

            crate::routes::PLUGINS_SET_ENABLED if request.method() == &tiny_http::Method::Post => {
                route_plugins_set_enabled(ctx, request, &query, json_header, path)
            }

            crate::routes::PLUGINS_MARKETPLACES if request.method() == &tiny_http::Method::Get => {
                route_plugins_marketplaces(ctx, request, &query, json_header, path)
            }

            crate::routes::PLUGINS_MARKETPLACES_ADD
                if request.method() == &tiny_http::Method::Post =>
            {
                route_plugins_marketplaces_add(ctx, request, &query, json_header, path)
            }

            crate::routes::PLUGINS_MARKETPLACES_REMOVE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_plugins_marketplaces_remove(ctx, request, &query, json_header, path)
            }

            crate::routes::PLUGINS_INSTALL | crate::routes::PLUGINS_UNINSTALL
                if request.method() == &tiny_http::Method::Post =>
            {
                route_plugins_install(ctx, request, &query, json_header, path)
            }

            // Resume a scanned session with an optional follow-up prompt
            // (history panel's "Resume session" in the browser build). Detached
            // `claude --resume <sid> -p <prompt>`; the resumed turn appears
            // via the scanner as the JSONL grows.
            crate::routes::RESUME_SESSION if request.method() == &tiny_http::Method::Post => {
                route_resume_session(ctx, request, &query, json_header, path)
            }

            // Queue a follow-up message for a session still mid-turn; the
            // desktop tick delivers it via `claude --resume` when the turn ends.
            crate::routes::ENQUEUE_MESSAGE if request.method() == &tiny_http::Method::Post => {
                route_enqueue_message(ctx, request, &query, json_header, path)
            }

            // Cancel one queued follow-up by chip position for a session still
            // mid-turn; the queue file is rewritten (or removed if now empty).
            crate::routes::CANCEL_PENDING_MESSAGE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_cancel_pending_message(ctx, request, &query, json_header, path)
            }

            // Absolute path of this host's pure-chat workspace, created on
            // demand. The remote desktop pins it in its launcher but cannot
            // derive it — the path is under *this* host's home.
            crate::routes::CHAT_WORKSPACE if request.method() == &tiny_http::Method::Get => {
                route_chat_workspace(ctx, request, &query, json_header, path)
            }

            // Directory picker for the remote desktop's launcher. Same reason
            // /chat_workspace exists: the directory the user is choosing lives on
            // *this* host, and the desktop's native OS dialog can only browse its
            // own disk. `path` absent = this host's home.
            //
            // Not gated on known session workspaces — picking a directory that has
            // never had a session is the entire point. `workspace_browse` carries
            // its own boundary (home + off-home known workspaces, canonical).
            crate::routes::BROWSE_DIR if request.method() == &tiny_http::Method::Get => {
                route_browse_dir(ctx, request, &query, json_header, path)
            }

            // The same picker, one ssh hop further out: an rca executor host.
            // The ssh originates here because this is where sessions spawn.
            crate::routes::REMOTE_BROWSE_DIR if request.method() == &tiny_http::Method::Get => {
                route_remote_browse_dir(request, &query, json_header)
            }
            crate::routes::REMOTE_HOST_HEALTH if request.method() == &tiny_http::Method::Get => {
                route_remote_host_health(request, &query, json_header)
            }
            crate::routes::REMOTE_CREATE_DIR if request.method() == &tiny_http::Method::Post => {
                route_remote_create_dir(request, json_header)
            }

            // ...and the one write that picker needs: make a directory to pick.
            // Same boundary as the listing above — `workspace_browse` refuses a
            // parent outside the roots and a name that is anything but one plain
            // component.
            crate::routes::CREATE_DIR if request.method() == &tiny_http::Method::Post => {
                route_create_dir(ctx, request, &query, json_header, path)
            }

            // Spawn a brand-new headless Claude Code session (sessions page's
            // "new session" button in the browser build). Detached `claude -p`;
            // the session appears via the scanner once its JSONL exists.
            crate::routes::SPAWN_SESSION if request.method() == &tiny_http::Method::Post => {
                route_spawn_session(ctx, request, &query, json_header, path)
            }

            // The ssh host book. Spawn-time state (a workspace's hostId is
            // resolved through it at launch), so it belongs to THIS host.
            crate::routes::SSH_HOSTS => route_ssh_hosts(request, json_header),

            crate::routes::SSH_HOSTS_UPSERT if request.method() == &tiny_http::Method::Post => {
                route_ssh_hosts_upsert(request, json_header)
            }

            crate::routes::SSH_HOSTS_REMOVE if request.method() == &tiny_http::Method::Post => {
                route_ssh_hosts_remove(request, json_header)
            }

            // Remote-workspace registry (rca): list / upsert / remove.
            crate::routes::REMOTE_WORKSPACES => {
                route_remote_workspaces(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOTE_WORKSPACES_UPSERT
                if request.method() == &tiny_http::Method::Post =>
            {
                route_remote_workspaces_upsert(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOTE_WORKSPACES_REMOVE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_remote_workspaces_remove(ctx, request, &query, json_header, path)
            }

            crate::routes::SKILL_HISTORY => {
                route_skill_history(ctx, request, &query, json_header, path)
            }

            crate::routes::WORKFLOW_TREES => {
                route_workflow_trees(ctx, request, &query, json_header, path)
            }

            crate::routes::TOKEN_BREAKDOWN => {
                route_token_breakdown(ctx, request, &query, json_header, path)
            }

            crate::routes::CODEX_TOKEN_BREAKDOWN => {
                route_codex_token_breakdown(ctx, request, &query, json_header, path)
            }

            crate::routes::DSH_TOKEN_BREAKDOWN => {
                route_dsh_token_breakdown(ctx, request, &query, json_header, path)
            }

            crate::routes::DSH_SESSION_COST => {
                route_dsh_session_cost(ctx, request, &query, json_header, path)
            }

            crate::routes::DSH_MODELS => route_dsh_models(ctx, request, json_header),
            crate::routes::MODEL_CATALOG => route_model_catalog(ctx, request, json_header),

            crate::routes::EXPLORER_ROOTS
            | crate::routes::EXPLORER_DIR
            | crate::routes::EXPLORER_FILE
            | crate::routes::SCRATCHPAD_DIR
            | crate::routes::SCRATCHPAD_FILE
            | crate::routes::EXPLORER_EXTERNAL_FILE
            | crate::routes::EXPLORER_EXTERNAL_DIR
            | crate::routes::EXPLORER_FIND
            | crate::routes::EXPLORER_SEARCH
            | crate::routes::EXPLORER_BYTES
            | crate::routes::EXPLORER_RESOLVE => {
                route_explorer_roots(ctx, request, &query, json_header, path)
            }

            crate::routes::GIT_STATUS | crate::routes::GIT_PUSH | crate::routes::GIT_PULL
                if path == crate::routes::GIT_STATUS
                    || request.method() == &tiny_http::Method::Post =>
            {
                route_git_status(ctx, request, &query, json_header, path)
            }

            crate::routes::GIT_CLONE if request.method() == &tiny_http::Method::Post => {
                route_git_clone(ctx, request, json_header)
            }

            crate::routes::GIT_CLONE_STREAM if request.method() == &tiny_http::Method::Post => {
                route_git_clone_stream(ctx, request, json_header)
            }

            crate::routes::BROWSE_PATHS => route_browse_paths(ctx, request, json_header),

            crate::routes::BROWSE_PATHS_ADD | crate::routes::BROWSE_PATHS_REMOVE
                if request.method() == &tiny_http::Method::Post =>
            {
                route_browse_paths_mutate(ctx, request, json_header, path)
            }

            crate::routes::SKILL_CONTENT => {
                route_skill_content(ctx, request, &query, json_header, path)
            }

            crate::routes::SKILL_FILES => {
                route_skill_files(ctx, request, &query, json_header, path)
            }

            crate::routes::SKILL_DELETE if request.method() == &tiny_http::Method::Post => {
                route_skill_delete(ctx, request, &query, json_header, path)
            }

            crate::routes::HOOKS_PLAN => route_hooks_plan(ctx, request, &query, json_header, path),

            crate::routes::SOURCES_CONFIG => {
                route_sources_config(ctx, request, &query, json_header, path)
            }
            crate::routes::CODEX_PROFILES => {
                route_codex_profiles(ctx, request, &query, json_header, path)
            }

            crate::routes::SET_SOURCE_ENABLED => {
                route_set_source_enabled(ctx, request, &query, json_header, path)
            }

            crate::routes::LIST_CLAUDE_BINARIES => {
                route_list_claude_binaries(ctx, request, &query, json_header, path)
            }

            crate::routes::CLAUDE_BINARY_OVERRIDE => {
                route_claude_binary_override(ctx, request, &query, json_header, path)
            }

            // ── Guard hook endpoints ──────────────────────────────────────
            crate::routes::APPLY_GUARD_HOOK => {
                route_apply_guard_hook(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_GUARD_HOOK => {
                route_remove_guard_hook(ctx, request, &query, json_header, path)
            }

            crate::routes::GUARD_PENDING => {
                route_guard_pending(ctx, request, &query, json_header, path)
            }

            crate::routes::GUARD_RESPOND => {
                route_guard_respond(ctx, request, &query, json_header, path)
            }

            crate::routes::GUARD_ANALYZE => {
                route_guard_analyze(ctx, request, &query, json_header, path)
            }

            crate::routes::GUARD_ALLOW_RULES => {
                route_guard_allow_rules(ctx, request, &query, json_header, path)
            }

            crate::routes::GUARD_ALLOW_RULES_REMOVE => {
                route_guard_allow_rules_remove(ctx, request, &query, json_header, path)
            }

            // ── Elicitation hook endpoints ───────────────────────────────────
            crate::routes::APPLY_ELICITATION_HOOK => {
                route_apply_elicitation_hook(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_ELICITATION_HOOK => {
                route_remove_elicitation_hook(ctx, request, &query, json_header, path)
            }

            crate::routes::ELICITATION_PENDING => {
                route_elicitation_pending(ctx, request, &query, json_header, path)
            }

            // ── Accept tasks from the task list (验收 / 全部验收) ─────────────
            crate::routes::TASKS_ACCEPT => route_tasks_accept(ctx, request, json_header),
            crate::routes::TASKS_REOPEN => route_tasks_reopen(ctx, request, json_header),
            crate::routes::TASK_PROFILE_GET => route_task_profile_get(ctx, request, json_header),
            crate::routes::TASK_PROFILE_SET => route_task_profile_set(ctx, request, json_header),

            // ── Sub-task recovery (恢复中断的子任务) ───────────────────────────
            crate::routes::SUBTASKS_RECOVERY => {
                route_subtasks_recovery(ctx, request, json_header)
            }
            crate::routes::SUBTASKS_RESUME => route_subtasks_resume(ctx, request, json_header),

            // ── Session mark (manual done/pending review state) ──────────────
            crate::routes::SESSION_MARK => {
                route_session_mark(ctx, request, &query, json_header, path)
            }

            // ── Session title (manual per-session title override) ─────────────
            crate::routes::SESSION_TITLE => {
                route_session_title(ctx, request, &query, json_header, path)
            }

            // ── Session read (batch mark-read; unread is derived) ─────────────

            // ── Workspace command runner (proc_runner) ───────────────────────
            crate::routes::HOST_FEATURES => {
                route_host_features(ctx, request, &query, json_header, path)
            }

            crate::routes::HOST_IDENTITY => {
                route_host_identity(ctx, request, &query, json_header, path)
            }

            crate::routes::PROCS => route_procs(ctx, request, &query, json_header, path),

            crate::routes::PROC_RUN if request.method() == &tiny_http::Method::Post => {
                route_proc_run(ctx, request, &query, json_header, path)
            }

            crate::routes::PROC_OUTPUT => {
                route_proc_output(ctx, request, &query, json_header, path)
            }

            crate::routes::PROC_GET => route_proc_get(ctx, request, &query, json_header, path),

            crate::routes::PROC_INPUT if request.method() == &tiny_http::Method::Post => {
                route_proc_input(ctx, request, &query, json_header, path)
            }

            crate::routes::PROC_RESIZE if request.method() == &tiny_http::Method::Post => {
                route_proc_resize(ctx, request, &query, json_header, path)
            }

            crate::routes::PROC_KILL if request.method() == &tiny_http::Method::Post => {
                route_proc_kill(ctx, request, &query, json_header, path)
            }

            crate::routes::PROC_CLEAR if request.method() == &tiny_http::Method::Post => {
                route_proc_clear(ctx, request, &query, json_header, path)
            }

            // ── Resource queue (machine-global locks and their queue) ────────
            crate::routes::RESOURCES => route_resources(request, json_header),
            crate::routes::RESOURCES_MOVE if request.method() == &tiny_http::Method::Post => {
                route_resources_move(request, json_header)
            }
            crate::routes::RESOURCES_CANCEL if request.method() == &tiny_http::Method::Post => {
                route_resources_cancel(request, json_header)
            }
            crate::routes::RESOURCES_CAPACITY
                if request.method() == &tiny_http::Method::Post =>
            {
                route_resources_capacity(request, json_header)
            }
            crate::routes::RESOURCES_KICK if request.method() == &tiny_http::Method::Post => {
                route_resources_kick(request, json_header)
            }
            crate::routes::RESOURCES_REMOVE if request.method() == &tiny_http::Method::Post => {
                route_resources_remove(request, json_header)
            }
            crate::routes::RESOURCES_HISTORY => route_resources_history(request, json_header),

            // ── Interaction mode endpoints ───────────────────────────────────
            crate::routes::APPLY_INTERACTION_MODE => {
                route_apply_interaction_mode(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_INTERACTION_MODE => {
                route_remove_interaction_mode(ctx, request, &query, json_header, path)
            }

            // ── Wiki guidance endpoints ──────────────────────────────────────
            crate::routes::APPLY_WIKI_GUIDANCE => {
                route_apply_wiki_guidance(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_WIKI_GUIDANCE => {
                route_remove_wiki_guidance(ctx, request, &query, json_header, path)
            }

            // ── Model guidance endpoints ─────────────────────────────────────
            crate::routes::APPLY_MODEL_GUIDANCE => {
                route_apply_model_guidance(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_MODEL_GUIDANCE => {
                route_remove_model_guidance(ctx, request, &query, json_header, path)
            }

            // ── Session-title guidance endpoints ─────────────────────────────
            crate::routes::APPLY_SESSION_TITLE_GUIDANCE => {
                route_apply_session_title_guidance(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_SESSION_TITLE_GUIDANCE => {
                route_remove_session_title_guidance(ctx, request, &query, json_header, path)
            }

            crate::routes::INTERACTION_DIAGNOSTICS => {
                route_interaction_diagnostics(ctx, request, &query, json_header, path)
            }

            crate::routes::TEST_DECISION_END_TO_END => {
                route_test_decision_end_to_end(ctx, request, &query, json_header, path)
            }

            crate::routes::TEST_DECISION_VIA_CLAUDE_CLI => {
                route_test_decision_via_claude_cli(ctx, request, &query, json_header, path)
            }

            // ── PRD Discipline mode endpoints ────────────────────────────────
            crate::routes::APPLY_PRD_MODE => {
                route_apply_prd_mode(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_PRD_MODE => {
                route_remove_prd_mode(ctx, request, &query, json_header, path)
            }

            // ── Context-injection switches (no guidance to render) ───────────
            crate::routes::APPLY_RECENT_SESSIONS => {
                route_set_switch(request, json_header, hooks::apply_recent_sessions())
            }

            crate::routes::REMOVE_RECENT_SESSIONS => {
                route_set_switch(request, json_header, hooks::remove_recent_sessions())
            }

            crate::routes::APPLY_NOTES_HINT => {
                route_set_switch(request, json_header, hooks::apply_notes_hint())
            }

            crate::routes::REMOVE_NOTES_HINT => {
                route_set_switch(request, json_header, hooks::remove_notes_hint())
            }

            crate::routes::APPLY_LESSONS => {
                route_set_switch(request, json_header, crate::lessons_store::apply_lessons())
            }

            crate::routes::REMOVE_LESSONS => {
                route_set_switch(request, json_header, crate::lessons_store::remove_lessons())
            }

            // ── Codex guidance endpoint (writes remote ~/.codex/AGENTS.md) ────
            crate::routes::RECONCILE_CODEX_GUIDANCE => {
                route_reconcile_codex_guidance(ctx, request, &query, json_header, path)
            }

            // ── Plan-approval hook endpoints ─────────────────────────────────
            crate::routes::APPLY_PLAN_APPROVAL_HOOK => {
                route_apply_plan_approval_hook(ctx, request, &query, json_header, path)
            }

            crate::routes::REMOVE_PLAN_APPROVAL_HOOK => {
                route_remove_plan_approval_hook(ctx, request, &query, json_header, path)
            }

            crate::routes::PLAN_APPROVAL_PENDING => {
                route_plan_approval_pending(ctx, request, &query, json_header, path)
            }

            crate::routes::PLAN_APPROVAL_RESPOND => {
                route_plan_approval_respond(ctx, request, &query, json_header, path)
            }

            crate::routes::ELICITATION_RESPOND => {
                route_elicitation_respond(ctx, request, &query, json_header, path)
            }

            crate::routes::DECISIONS_PENDING => {
                route_decisions_pending(ctx, request, &query, json_header, path)
            }

            crate::routes::FLEET_ASK_PENDING => {
                route_fleet_ask_pending(ctx, request, &query, json_header, path)
            }

            crate::routes::FLEET_ASK_RESPOND => {
                route_fleet_ask_respond(ctx, request, &query, json_header, path)
            }

            crate::routes::PERMISSION_PROMPT_PENDING => {
                route_permission_prompt_pending(ctx, request, &query, json_header, path)
            }

            crate::routes::PERMISSION_PROMPT_RESPOND => {
                route_permission_prompt_respond(ctx, request, &query, json_header, path)
            }

            crate::routes::PERMISSION_GRANTS => {
                route_permission_grants(ctx, request, &query, json_header, path)
            }

            crate::routes::PERMISSION_GRANTS_REMOVE => {
                route_permission_grants_remove(ctx, request, &query, json_header, path)
            }

            crate::routes::A2UI_RENDER_PENDING => {
                route_a2ui_render_pending(ctx, request, &query, json_header, path)
            }

            crate::routes::A2UI_RENDER_RESPOND => {
                route_a2ui_render_respond(ctx, request, &query, json_header, path)
            }

            crate::routes::ELICITATION_UPLOAD => {
                route_elicitation_upload(ctx, request, &query, json_header, path)
            }

            crate::routes::USER_ATTACHMENT => {
                route_user_attachment(ctx, request, &query, json_header, path)
            }

            crate::routes::SEARCH => route_search(ctx, request, &query, json_header, path),

            crate::routes::AUDIT => route_audit(ctx, request, &query, json_header, path),

            crate::routes::AUDIT_PATTERN_INFO => {
                route_audit_pattern_info(ctx, request, &query, json_header, path)
            }

            crate::routes::AUDIT_CHECK_UPDATE => {
                route_audit_check_update(ctx, request, &query, json_header, path)
            }

            crate::routes::AUDIT_RULES => {
                route_audit_rules(ctx, request, &query, json_header, path)
            }

            crate::routes::AUDIT_RULES_TOGGLE => {
                route_audit_rules_toggle(ctx, request, &query, json_header, path)
            }

            crate::routes::AUDIT_RULES_SAVE => {
                route_audit_rules_save(ctx, request, &query, json_header, path)
            }

            crate::routes::AUDIT_RULES_DELETE => {
                route_audit_rules_delete(ctx, request, &query, json_header, path)
            }

            crate::routes::AUDIT_RULES_SUGGEST => {
                route_audit_rules_suggest(ctx, request, &query, json_header, path)
            }

            crate::routes::DAILY_REPORT => {
                route_daily_report(ctx, request, &query, json_header, path)
            }

            crate::routes::DAILY_REPORT_STATS => {
                route_daily_report_stats(ctx, request, &query, json_header, path)
            }
            crate::routes::TASK_REVIEWS => route_task_reviews(request, &query, json_header),
            crate::routes::DAILY_REPORT_ATTENTION => {
                route_daily_attention(request, &query, json_header)
            }

            crate::routes::DAILY_REPORT_GENERATE => {
                route_daily_report_generate(ctx, request, &query, json_header, path)
            }

            crate::routes::DAILY_REPORT_LESSONS => {
                route_daily_report_lessons(ctx, request, &query, json_header, path)
            }

            crate::routes::DAILY_REPORT_APPEND_LESSON => {
                route_daily_report_append_lesson(ctx, request, &query, json_header, path)
            }

            crate::routes::MANAGED_LESSONS => {
                route_managed_lessons(ctx, request, &query, json_header, path)
            }

            crate::routes::MANAGED_LESSON_REMOVE => {
                route_managed_lesson_remove(ctx, request, &query, json_header, path)
            }

            // ── LLM provider endpoints ──────────────────────────────────
            crate::routes::LLM_PROVIDERS => {
                route_llm_providers(ctx, request, &query, json_header, path)
            }

            crate::routes::LLM_CONFIG if request.method() == &tiny_http::Method::Get => {
                route_llm_config_get(ctx, request, &query, json_header, path)
            }

            crate::routes::LLM_CONFIG => {
                route_llm_config_1(ctx, request, &query, json_header, path)
            }

            crate::routes::FLEET_LLM_USAGE_DAILY => {
                route_fleet_llm_usage_daily(ctx, request, &query, json_header, path)
            }

            crate::routes::USAGE_HISTORY => {
                route_usage_history(ctx, request, &query, json_header, path)
            }
            crate::routes::CODEX_USAGE_HISTORY => {
                route_codex_usage_history(ctx, request, &query, json_header, path)
            }

            // ── Session outcome analysis (delegated from remote clients) ──
            crate::routes::ANALYZE => route_analyze(ctx, request, &query, json_header, path),

            crate::routes::MOBILE_RELAY_CONFIG if request.method() == &tiny_http::Method::Get => {
                route_mobile_relay_config_get(ctx, request, &query, json_header, path)
            }

            crate::routes::MOBILE_RELAY_CONFIG if request.method() == &tiny_http::Method::Post => {
                route_mobile_relay_config_post(ctx, request, &query, json_header, path)
            }

            crate::routes::MOBILE_RELAY_ROTATE if request.method() == &tiny_http::Method::Post => {
                route_mobile_relay_rotate(ctx, request, &query, json_header, path)
            }

            crate::routes::MOBILE_RELAY_STATUS => {
                route_mobile_relay_status(ctx, request, &query, json_header, path)
            }

            crate::routes::MOBILE_RELAY_QR => {
                route_mobile_relay_qr(ctx, request, &query, json_header, path)
            }

            crate::routes::MOBILE_RELAY_PAIRING_URL => {
                route_mobile_relay_pairing_url(ctx, request, &query, json_header, path)
            }

            crate::routes::MOBILE_RPC if request.method() == &tiny_http::Method::Post => {
                route_mobile_rpc(
                    ctx,
                    request,
                    &query,
                    json_header,
                    path,
                    cors::headers(auth_disabled, path),
                )
            }

            // No data route matched. When a web UI bundle is configured this
            // is a request for one of its files; otherwise it stays a 404.
            _ if request.method() == &tiny_http::Method::Get && web_assets.is_some() => {
                let assets = web_assets.expect("checked by the guard");
                let _ = request.respond(crate::web_assets::respond(assets, path));
            }

            _ => {
                let _ = request.respond(tiny_http::Response::empty(404));
            }
        }
    }
}

/// 405 (with `Allow: POST`) for a non-POST request to a [`crate::routes::POST_ONLY`]
/// route; `None` lets the request through to dispatch.
fn method_gate(
    method: &tiny_http::Method,
    path: &str,
) -> Option<tiny_http::Response<std::io::Empty>> {
    if method == &tiny_http::Method::Post || !crate::routes::requires_post(path) {
        return None;
    }
    Some(
        tiny_http::Response::empty(405)
            .with_header("Allow: POST".parse::<tiny_http::Header>().unwrap()),
    )
}

fn parse_query(query_str: &str) -> std::collections::HashMap<String, String> {
    let mut map = std::collections::HashMap::new();
    for pair in query_str.split('&') {
        if pair.is_empty() {
            continue;
        }
        match pair.split_once('=') {
            Some((k, v)) => {
                map.insert(k.to_string(), v.to_string());
            }
            None => {
                map.insert(pair.to_string(), String::new());
            }
        }
    }
    map
}

#[cfg(test)]
mod presence_tests {
    use super::*;

    /// The regression this guards is a pairing, not a function: the heartbeat
    /// no longer lets a daemon's own live pid stand in for a head
    /// (`consumer_heartbeat::WriterKind::Server`), so *some* signal has to say a
    /// browser is watching. SSE presence alone is not enough — a proxy that will
    /// not pass `/events` leaves `client_count()` at zero forever while the page
    /// is perfectly happily polling — and without this second signal every
    /// `fleet__ask` on such a deployment would be rejected outright.
    // Judged on the pure form, not the global: two tests sharing one
    // `AtomicU64` under `cargo test`'s thread pool is a flake, not coverage.
    #[test]
    fn a_recent_decision_poll_counts_as_a_head_being_attached() {
        let now = 1_700_000_000_000;
        assert!(poll_is_fresh(now, now));
        assert!(poll_is_fresh(now - DECISION_POLL_PRESENCE_WINDOW_MS, now));
    }

    #[test]
    fn a_poll_older_than_the_window_does_not() {
        let now = 1_700_000_000_000;
        assert!(!poll_is_fresh(
            now - DECISION_POLL_PRESENCE_WINDOW_MS - 1,
            now
        ));
        // "Never polled" — not a poll at the epoch.
        assert!(!poll_is_fresh(0, now));
    }

    /// The global still has to be wired to the pure form, or the route records
    /// a timestamp nothing reads.
    #[test]
    fn noting_a_poll_makes_the_global_read_as_fresh() {
        note_decision_poll();
        assert!(decision_panel_polling());
    }
}

#[cfg(test)]
mod method_gate_tests {
    use super::*;
    use crate::routes;
    use tiny_http::Method;

    fn status(method: Method, path: &str) -> Option<u16> {
        method_gate(&method, path).map(|r| r.status_code().0)
    }

    /// Routes that act on the host. Spelled out here rather than read back
    /// from `POST_ONLY`, so dropping one from the list goes red.
    const SIDE_EFFECT_ROUTES: &[&str] = &[
        routes::STOP,
        routes::INTERRUPT,
        routes::INTERRUPT_AGENT_SESSION,
        routes::SET_SOURCE_ENABLED,
        routes::DAILY_REPORT_GENERATE,
        routes::DAILY_REPORT_LESSONS,
        routes::AUDIT_CHECK_UPDATE,
        routes::APPLY_GUARD_HOOK,
        routes::REMOVE_GUARD_HOOK,
        routes::APPLY_PRD_MODE,
        routes::APPLY_LESSONS,
        routes::REMOVE_LESSONS,
        routes::RECONCILE_CODEX_GUIDANCE,
        routes::TEST_DECISION_END_TO_END,
        routes::TEST_DECISION_VIA_CLAUDE_CLI,
        routes::LOOP_CANCEL,
        routes::SCHEDULE_CANCEL,
        routes::LOOP_UPDATE,
        routes::ROUTINES,
        routes::GUARD_RESPOND,
        routes::FLEET_ASK_RESPOND,
        routes::TASKS_ACCEPT,
        routes::SESSION_TITLE,
        routes::MANAGED_LESSON_REMOVE,
        routes::ANALYZE,
    ];

    #[test]
    fn side_effect_routes_refuse_every_method_but_post() {
        for &path in SIDE_EFFECT_ROUTES {
            for m in [Method::Get, Method::Head, Method::Put, Method::Delete] {
                assert_eq!(status(m.clone(), path), Some(405), "{m} {path} must be refused");
            }
            assert_eq!(status(Method::Post, path), None, "POST {path} must reach dispatch");
        }
    }

    #[test]
    fn refusal_names_post_as_the_allowed_method() {
        let res = method_gate(&Method::Get, routes::STOP).expect("refused");
        let allow = res
            .headers()
            .iter()
            .find(|h| h.field.equiv("Allow"))
            .map(|h| h.value.as_str().to_string());
        assert_eq!(allow.as_deref(), Some("POST"));
    }

    #[test]
    fn read_only_routes_keep_get() {
        for path in [
            routes::HEALTH,
            routes::SESSIONS,
            routes::MESSAGES,
            "/events",
            "/share/abc",
            "/decision_asset/x/0/a.png",
            routes::WIKI_FILE,
            routes::ARTIFACT_BLOB,
            routes::DAILY_REPORT,
            // GET reads, POST writes: the handler splits on the method.
            routes::AUTO_RESUME_CONFIG,
            routes::LLM_CONFIG,
            routes::CLAUDE_BINARY_OVERRIDE,
            routes::SKILL_SYNC,
            routes::SESSION_EXPLAIN,
        ] {
            assert_eq!(status(Method::Get, path), None, "GET {path} must stay open");
        }
    }

    /// Drift guard: a new route whose name says it acts (`APPLY_*`,
    /// `*_DELETE`, `*_RESPOND`, …) must either be in `routes::POST_ONLY` or
    /// have a `Method::Post` guard on its dispatch arm here. Otherwise a
    /// cross-site GET can fire it — origin_guard only checks non-GET.
    #[test]
    fn every_action_named_route_is_post_gated() {
        const VERBS: &[&str] = &[
            "APPLY", "REMOVE", "RESPOND", "DELETE", "CANCEL", "SET", "UPSERT", "INSTALL",
            "UNINSTALL", "UPDATE", "CREATE", "RENAME", "MOVE", "KILL", "RUN", "ROTATE",
            "ACCEPT", "REOPEN", "ARCHIVE", "TOGGLE", "SAVE", "GENERATE", "CLEAR", "START",
            "STOP", "UNDO", "DISMISS", "ADD", "UPLOAD", "KICK", "INPUT", "RESIZE", "PUSH",
            "PULL", "CLONE", "ROLLBACK", "PUBLISH", "INTERRUPT", "ENQUEUE", "SPAWN", "REVOKE",
            "DESCRIBE", "SUGGEST", "ANALYZE",
        ];
        // Named like an action but split on the method in the handler (GET
        // reads the config, POST writes it).
        const METHOD_SPLIT: &[&str] = &["AUTO_RESUME_CONFIG", "RESUME_TRIGGERS_CONFIG"];

        let routes_src = include_str!("../routes.rs");
        let dispatch: String = include_str!("mod.rs")
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        let mut missing = Vec::new();
        for line in routes_src.lines() {
            let Some(rest) = line.strip_prefix("pub const ") else { continue };
            let Some((name, value)) = rest.split_once(": &str = \"") else { continue };
            let path = value.trim_end_matches("\";");
            if !name.split('_').any(|t| VERBS.contains(&t)) || METHOD_SPLIT.contains(&name) {
                continue;
            }
            if routes::requires_post(path) {
                continue;
            }
            let needle = format!("crate::routes::{name}");
            let arms: Vec<&str> = dispatch
                .match_indices(&needle)
                .filter(|(i, _)| {
                    !dispatch[i + needle.len()..]
                        .starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
                })
                .map(|(i, _)| {
                    let tail = &dispatch[i..];
                    &tail[..tail.find("=>").unwrap_or(tail.len())]
                })
                .collect();
            // Not dispatched by this router at all: nothing to gate.
            if arms.is_empty() {
                continue;
            }
            if !arms.iter().all(|arm| arm.contains("Method::Post")) {
                missing.push(name.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "action-named routes reachable by GET; add them to routes::POST_ONLY \
             or guard their arm with Method::Post: {missing:?}"
        );
    }
}
