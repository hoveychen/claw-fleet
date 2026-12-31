//! Mobile relay channel — connects the desktop to a `fleet-relay` instance
//! over an *outbound* WebSocket (no inbound port, works behind NAT) so the
//! mobile web app can receive decision
//! cards / session snapshots and send answers back.
//!
//! Transport frames (relay envelope, see `fleet-relay/src/frames.rs`):
//!   out:  `auth` / `msg{payload}` / `notify{title,body,tag,url}`
//!   in:   `authed` / `presence{clients}` / `msg{payload}` / `error`
//!
//! Business frames live inside `msg.payload` and are Fleet-specific:
//!   agent → client: `decision_created{kind,request}` / `decision_resolved{kind,id}`
//!                   / `sessions{sessions}` / `ack{req_id}` / `reply{req_id,ok,data}`
//!   client → agent: `answer{kind,id,...}` / `req{req_id,method,params}`
//!                   / `client_hello{clientId,label,platform,pushSubscribed,supportsGzip,supportsBinary,supportsDelta,appCommit}` (presence)
//!                   / `client_bye{clientId}`
//!
//! Answers are written back through the same channel-agnostic
//! `write_response()` files the desktop panel uses, so the waiting
//! hook/MCP subprocess unblocks without any session-side changes.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use flate2::{write::GzEncoder, Compression};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};

mod library_arms;
use library_arms::*;

/// Fallback relay host — also the value every non-mainland region resolves to.
/// The *effective* default is region-derived, see [`default_relay_url`].
pub const DEFAULT_RELAY_URL: &str = crate::relay_region::RELAY_URL_GLOBAL;
const CONFIG_FILE_NAME: &str = "mobile-relay.json";
/// Minimum seconds between two `sessions` snapshots pushed to clients.
const SESSIONS_THROTTLE: Duration = Duration::from_secs(2);
/// Raw-byte cap for `upload_attachment`. Base64 inflates ×4/3, so 10 MiB stays
/// well under the relay's 16 MiB WS frame / 64 MiB message limits (axum
/// defaults) while covering phone camera photos.
pub const MAX_UPLOAD_BYTES: u64 = 10 * 1024 * 1024;

// ── Config ───────────────────────────────────────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct MobileRelayConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_relay_url")]
    pub relay_url: String,
    /// Shared secret pairing this desktop with its mobile clients. Generated
    /// on first enable; embedded in the QR code as the URL fragment.
    #[serde(default)]
    pub secret: String,
}

/// The relay host a config with no stored value gets: the mainland host in
/// China, [`DEFAULT_RELAY_URL`] everywhere else (and whenever the region can't
/// be told). Only the *default* is region-derived — an already-stored
/// `relayUrl` is the user's own value and is never rewritten.
fn default_relay_url() -> String {
    crate::relay_region::region_default_relay_url().to_string()
}

impl Default for MobileRelayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            relay_url: default_relay_url(),
            secret: String::new(),
        }
    }
}

fn config_path() -> Option<PathBuf> {
    crate::session::get_fleet_dir().map(|d| d.join(CONFIG_FILE_NAME))
}

pub fn load_config() -> MobileRelayConfig {
    let Some(p) = config_path() else {
        return MobileRelayConfig::default();
    };
    fs::read_to_string(&p)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

/// Persist the config (0600 — the secret grants decision-answering rights)
/// and poke the WS client so it reconnects with the new settings.
pub fn save_config(cfg: &MobileRelayConfig) -> std::io::Result<()> {
    let p = config_path()
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "no fleet dir"))?;
    if let Some(parent) = p.parent() {
        fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(cfg)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    fs::write(&p, json)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&p, fs::Permissions::from_mode(0o600));
    }
    CONFIG_GEN.fetch_add(1, Ordering::SeqCst);
    if cfg.enabled {
        ensure_ws_client();
    }
    Ok(())
}

/// 64 hex chars of UUIDv4 entropy (2 × 122 bits) — long enough that the
/// relay-side SHA-256 channel id cannot be brute-forced.
pub fn generate_secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

/// The URL the mobile web app opens; the secret rides in the fragment so it
/// never reaches server logs. When `lang` is `Some("zh"|"en")` it is appended
/// to the fragment so a fresh scan brings the desktop's current UI language
/// over to the phone (`#k=<secret>&lang=<lang>`); any other value is ignored.
pub fn pairing_url(cfg: &MobileRelayConfig, lang: Option<&str>) -> String {
    let base = format!("{}/#k={}", cfg.relay_url.trim_end_matches('/'), cfg.secret);
    match lang {
        Some(l @ ("zh" | "en")) => format!("{base}&lang={l}"),
        _ => base,
    }
}

/// Persist a config coming from the UI. An enabled config with an empty
/// secret keeps the existing secret (or generates one on first enable) so the
/// frontend never has to round-trip the secret value.
pub fn set_config_normalized(mut cfg: MobileRelayConfig) -> Result<MobileRelayConfig, String> {
    if cfg.relay_url.trim().is_empty() {
        cfg.relay_url = default_relay_url();
    }
    if cfg.secret.is_empty() {
        let existing = load_config().secret;
        cfg.secret = if existing.is_empty() {
            generate_secret()
        } else {
            existing
        };
    }
    save_config(&cfg).map_err(|e| format!("save mobile relay config: {e}"))?;
    Ok(cfg)
}

/// Rotate the pairing secret — the old QR code stops working as soon as the
/// WS client reconnects with the new channel.
pub fn rotate_secret() -> Result<MobileRelayConfig, String> {
    let mut cfg = load_config();
    cfg.secret = generate_secret();
    save_config(&cfg).map_err(|e| format!("save mobile relay config: {e}"))?;
    Ok(cfg)
}

/// Render the pairing URL as an SVG QR code for the Mobile view. `lang`
/// carries the desktop's current UI language into the encoded URL (see
/// [`pairing_url`]).
/// The pairing URL as text, for copy-to-clipboard.
///
/// Same content as the QR, in the form a user can paste into the phone. That
/// path exists because scanning cannot reach a self-hosted relay: Android App
/// Links only fire for hosts declared in the manifest at build time, and a
/// self-hosted host is unknowable then, so the scan opens a browser instead of
/// the app. Pasting depends on no host declaration at all.
///
/// Carries the same secret as the QR and is equally sensitive — the caller is
/// handing it to the clipboard, not to a log.
pub fn pairing_url_text(lang: Option<&str>) -> Result<String, String> {
    let cfg = load_config();
    if cfg.secret.is_empty() {
        return Err("mobile relay secret not set".into());
    }
    Ok(pairing_url(&cfg, lang))
}

pub fn qr_svg(lang: Option<&str>) -> Result<String, String> {
    let cfg = load_config();
    if cfg.secret.is_empty() {
        return Err("mobile relay secret not set".into());
    }
    let code = qrcode::QrCode::new(pairing_url(&cfg, lang).as_bytes())
        .map_err(|e| format!("qr encode: {e}"))?;
    Ok(code
        .render::<qrcode::render::svg::Color>()
        .quiet_zone(true)
        .min_dimensions(240, 240)
        .dark_color(qrcode::render::svg::Color("#000000"))
        .light_color(qrcode::render::svg::Color("#ffffff"))
        .build())
}

// ── Status (for the desktop Mobile view) ─────────────────────────────────

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MobileRelayStatus {
    pub enabled: bool,
    pub connected: bool,
    pub clients: usize,
    pub relay_url: String,
    pub secret_set: bool,
    /// Currently-connected mobile clients that announced themselves via
    /// `client_hello`. Best-effort: pruned on a heartbeat timeout (the relay
    /// only reports a client *count*, never which client left). `#[serde(default)]`
    /// keeps a client of an older `fleet serve` deserializable.
    #[serde(default)]
    pub devices: Vec<MobileClientInfo>,
}

/// One connected mobile client, as reported by its periodic `client_hello`.
/// The web app cannot read a real device name, so `label`/`platform` are an
/// honest UA-derived best guess (see mobile-web `deviceLabel.ts`).
#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct MobileClientInfo {
    pub client_id: String,
    pub label: String,
    pub platform: String,
    pub push_subscribed: bool,
    pub connected_at_ms: u64,
    pub last_seen_ms: u64,
    /// Whether this client can inflate a gzipped payload (native
    /// `DecompressionStream`). Gates whether `encode_payload` gzips *before*
    /// sealing: a single client that can't inflate forces uncompressed sealing
    /// for the whole channel. Absent in a hello → `false`.
    #[serde(default)]
    pub supports_gzip: bool,
    /// Vestigial: under end-to-end encryption every `msg` payload ships as a
    /// sealed `{enc:"box"}` text envelope, so the old raw-binary transport this
    /// flag once gated is gone. Still parsed from `client_hello` and surfaced in
    /// status for backward compatibility; no code path reads it for transport.
    #[serde(default)]
    pub supports_binary: bool,
    /// Whether this client understands the `sessions_delta` frame (keyed
    /// upsert/remove instead of a whole-list re-push). Gates whether
    /// `publish_sessions` emits deltas: like `supports_gzip`, a single client
    /// that can't apply deltas forces full snapshots for the whole channel
    /// (the relay broadcasts one frame to all). Absent in a hello → `false`,
    /// so an older client keeps receiving full snapshots unchanged.
    #[serde(default)]
    pub supports_delta: bool,
    /// Short git commit the client's bundle was built from (mobile-web
    /// `__APP_COMMIT__`, reported in `client_hello`). Surfaced so the desktop UI
    /// can compare it against its own build commit and flag a phone running a
    /// stale deploy. `None` when the client predates this field or built without
    /// a commit source (e.g. the Harmony native client, which doesn't report it)
    /// — the desktop then shows no version and raises no stale flag.
    #[serde(default)]
    pub app_commit: Option<String>,
}

/// Cheap connectivity probe so callers can skip serialization work while the
/// relay is down.
pub fn is_connected() -> bool {
    CONNECTED.load(Ordering::SeqCst)
}

/// Number of mobile clients currently online on the channel.
pub fn client_count() -> usize {
    CLIENTS.load(Ordering::SeqCst)
}

/// Short single-line preview for a push notification body.
pub fn notify_preview(text: &str) -> String {
    let first_line = text.lines().find(|l| !l.trim().is_empty()).unwrap_or("");
    let mut s: String = first_line.trim().chars().take(80).collect();
    if first_line.trim().chars().count() > 80 {
        s.push('…');
    }
    s
}

/// Workspace label for notification titles (falls back when the request
/// predates session-display resolution).
pub fn notify_workspace(workspace_name: &str) -> &str {
    if workspace_name.is_empty() {
        "Fleet"
    } else {
        workspace_name
    }
}

pub fn status() -> MobileRelayStatus {
    let cfg = load_config();
    MobileRelayStatus {
        enabled: cfg.enabled,
        connected: CONNECTED.load(Ordering::SeqCst),
        clients: CLIENTS.load(Ordering::SeqCst),
        relay_url: cfg.relay_url,
        secret_set: !cfg.secret.is_empty(),
        devices: live_devices(),
    }
}

// ── Connected-client registry ─────────────────────────────────────────────────
//
// The relay only reports a client *count* (`presence{clients}`) and never says
// which connection dropped, so we can't get per-device presence from the
// transport. Instead each mobile client periodically announces itself via a
// `client_hello` business frame; we keep the latest report per `clientId` and
// treat a client as gone once its `last_seen_ms` is older than
// `CLIENT_STALE_MS` (a multiple of the client's ~15s heartbeat).

/// Drop a client this long after its last `client_hello` (heartbeat is ~15s).
const CLIENT_STALE_MS: u64 = 40_000;

static CLIENTS_REGISTRY: Mutex<Option<HashMap<String, MobileClientInfo>>> = Mutex::new(None);

/// Session ids we've already spawned this process, mapped to their pid. Guards
/// the idempotent-resend case: the phone resends `spawn_session` with the same
/// preassigned `session_id` when the reply frame was lost (relay delivery is
/// best-effort, see fleet-relay `registry::forward`). Without this a resend would
/// launch a second `claude --session-id S`. Keyed on the phone-preassigned id;
/// only recorded when the tool actually honored it (see `record_if_dedupable`).
static SPAWNED_SESSIONS: Mutex<Option<HashMap<String, u32>>> = Mutex::new(None);

/// Prior pid for an already-spawned preassigned session id, or `None` if this id
/// has not been spawned in this process.
fn spawned_session_pid(id: &str) -> Option<u32> {
    SPAWNED_SESSIONS
        .lock()
        .unwrap()
        .as_ref()
        .and_then(|m| m.get(id).copied())
}

/// Record a spawn so a later resend of the same preassigned id is deduped.
/// Only records when the tool honored the phone-preassigned id
/// (`resp_session_id == preassigned`): claude threads `--session-id` through, so
/// the two match and the resend is recoverable; codex mints its own thread id and
/// ignores the preassigned one, so there is no stable key to dedup on and we must
/// not record (a resend of a codex spawn is not recoverable by preassigned id —
/// same contract `serve_spawn_session` documents).
fn record_if_dedupable(preassigned: Option<&str>, resp_session_id: Option<&str>, pid: u32) {
    let Some(id) = preassigned.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    // Only record when the tool honored the preassigned id: claude threads
    // `--session-id` so resp == preassigned; codex mints its own id (resp != id)
    // and is not dedupable by preassigned key.
    if resp_session_id != Some(id) {
        return;
    }
    SPAWNED_SESSIONS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(id.to_string(), pid);
}

/// Per-key locks serializing a check→act→record window.
static DEDUP_KEY_GUARDS: Mutex<Option<HashMap<String, std::sync::Arc<Mutex<()>>>>> =
    Mutex::new(None);

/// The lock serializing everything done under one dedup `key`.
///
/// `spawn_session` and `resume_session` both read "did we already dispatch this?",
/// then launch a process, then record it. Their comments used to justify that gap
/// with "all mobile frames funnel through one serially handled relay connection" —
/// no longer true now that handlers run concurrently, so two duplicates could
/// both pass the check and launch twice. Holding this guard across the whole
/// window makes the duplicate wait and then observe the first one's record, which
/// is exactly the behaviour the serial loop used to provide for free.
///
/// Guards for keys nobody holds any more are pruned on each acquisition, so the
/// map tracks only in-flight work rather than every session id ever seen.
fn dedup_key_guard(key: &str) -> std::sync::Arc<Mutex<()>> {
    let mut outer = DEDUP_KEY_GUARDS.lock().unwrap();
    let map = outer.get_or_insert_with(HashMap::new);
    map.retain(|_, g| std::sync::Arc::strong_count(g) > 1);
    std::sync::Arc::clone(map.entry(key.to_string()).or_default())
}

/// Recently computed results for expensive read-only projections.
static RESULT_CACHE: Mutex<Option<HashMap<String, (u64, Value)>>> = Mutex::new(None);

/// Compute `key`'s value at most once per `ttl`, collapsing concurrent callers.
///
/// Handlers run concurrently now, and the phone polls the same few read-only
/// methods on a timer while the desktop polls them too — so without this, N
/// simultaneous `today_usage` requests each rescan every session on disk. The
/// per-key guard makes the duplicates queue; by the time they get the lock the
/// first one's result is cached, so they return it instead of redoing the work.
/// Only safe for read-only projections whose value is fine to be `ttl` stale.
fn cached_by_key<F>(key: &str, ttl: Duration, compute: F) -> Result<Value, String>
where
    F: FnOnce() -> Result<Value, String>,
{
    let guard = dedup_key_guard(&format!("cache:{key}"));
    let _held = guard.lock().unwrap();
    let ttl_ms = ttl.as_millis() as u64;
    let now = now_ms();
    if let Some(map) = RESULT_CACHE.lock().unwrap().as_ref() {
        if let Some((at, v)) = map.get(key) {
            if now.saturating_sub(*at) < ttl_ms {
                return Ok(v.clone());
            }
        }
    }
    let value = compute()?;
    let mut outer = RESULT_CACHE.lock().unwrap();
    let map = outer.get_or_insert_with(HashMap::new);
    // Bounded by the handful of cacheable methods, but prune anyway so a future
    // per-argument key can't grow the map without limit.
    map.retain(|_, (at, _)| now.saturating_sub(*at) < ttl_ms.max(60_000));
    map.insert(key.to_string(), (now, value.clone()));
    Ok(value)
}

/// How long a `today_usage` result is reused. Short enough that the mobile header
/// still ticks along, long enough to collapse the phone's and the desktop's
/// overlapping polls into one disk scan (315 calls on 2026-08-01, one of which
/// held the ws loop for 163s).
const TODAY_USAGE_CACHE_TTL: Duration = Duration::from_secs(5);

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Decision ids whose answer we've already delivered this process, mapped to when
/// (ms). Guards the idempotent-resend case for the robust `decision_answer` req:
/// the phone now resends the answer when its reply frame was lost (same
/// best-effort relay as spawn). Without this, a resend of a *live* card whose
/// response file the producer already consumed would get `write_response`'s
/// "no pending request" Err — indistinguishable from "never landed" — and a
/// resend of a *parked* card racing the first `discard` could `claude --resume`
/// twice. Short-circuiting on this map makes both a clean idempotent Ok. Keyed on
/// the decision id (a uuid); pruned by age so the map can't grow unbounded.
static ANSWERED_DECISIONS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// How long a delivered decision id stays in the dedup map — comfortably longer
/// than the phone's bounded resend window, short enough to self-clean.
const ANSWER_DEDUP_TTL_MS: u64 = 5 * 60 * 1000;

/// Client-supplied idempotency keys for write methods, mapped to
/// `(when_ms, reply)`. Sibling of [`ANSWERED_DECISIONS`], generalised to the
/// write methods whose key is minted per submit rather than derived from a
/// decision id. Kept in its own map (not [`RESULT_CACHE`]) because that cache's
/// prune runs at the *calling* method's TTL — a 5s `today_usage` sweep would
/// quietly cut this window down to a minute.
static IDEMPOTENT_WRITES: Mutex<Option<HashMap<String, (u64, Value)>>> = Mutex::new(None);

/// How long a write's idempotency key is remembered.
const WRITE_DEDUP_TTL_MS: u64 = 5 * 60 * 1000;

/// Run a write handler at most once per client-supplied `idempotencyKey`.
///
/// Relay delivery is best-effort (`fleet-relay::registry::forward`) and the
/// phone's socket is short-lived, so a submit whose reply frame is lost looks
/// identical to one that never arrived — and the user taps send again. Without a
/// key that second tap is a second `claude --resume` on the same transcript.
/// Requests with no key run as before, so an older client build is unaffected.
fn idempotent_write<F>(method: &str, params: &Value, run: F) -> Result<Value, String>
where
    F: FnOnce() -> Result<Value, String>,
{
    let Some(raw) = params
        .get("idempotencyKey")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|k| !k.is_empty())
    else {
        return run();
    };
    let key = format!("{method}:{raw}");
    // Hold the per-key guard across check→run→record: a duplicate that arrives
    // while the first one is still spawning waits here and then sees the
    // recorded reply, instead of running alongside it.
    let guard = dedup_key_guard(&format!("idem:{key}"));
    let _held = guard.lock().unwrap();
    let now = now_ms();
    if let Some(map) = IDEMPOTENT_WRITES.lock().unwrap().as_ref() {
        if let Some((at, v)) = map.get(&key) {
            if now.saturating_sub(*at) < WRITE_DEDUP_TTL_MS {
                crate::log_debug(&format!(
                    "[relay] duplicate {key}; replaying the first reply"
                ));
                return Ok(v.clone());
            }
        }
    }
    // A failed write is not recorded: it must stay retryable.
    let value = run()?;
    let mut outer = IDEMPOTENT_WRITES.lock().unwrap();
    let map = outer.get_or_insert_with(HashMap::new);
    map.retain(|_, (at, _)| now.saturating_sub(*at) < WRITE_DEDUP_TTL_MS);
    map.insert(key, (now, value.clone()));
    Ok(value)
}

/// Whether `id`'s answer was already delivered recently (a dedup hit). Prunes
/// expired entries as a side effect so the map stays bounded.
///
/// Test-only seam: the delivery path claims atomically through
/// [`claim_decision_answer`] instead (see its doc comment for why the
/// check-then-record pair was unsafe). Kept so the tests can drive the map's
/// semantics directly.
#[cfg(test)]
fn decision_already_answered(id: &str) -> bool {
    let now = now_ms();
    let mut guard = ANSWERED_DECISIONS.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    map.retain(|_, at| now.saturating_sub(*at) < ANSWER_DEDUP_TTL_MS);
    map.contains_key(id)
}

/// Claim `id` for delivery, returning whether this caller won the claim.
///
/// `false` means someone else already delivered (or is delivering) this answer,
/// which the caller must report as an idempotent success. This has to be one
/// atomic check-and-insert: with the ws loop dispatching handlers concurrently,
/// a separate `decision_already_answered` + `record_decision_answered` pair lets
/// two duplicate answers both pass the check before either records, and a live
/// card would be delivered twice.
fn claim_decision_answer(id: &str) -> bool {
    let now = now_ms();
    let mut guard = ANSWERED_DECISIONS.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    map.retain(|_, at| now.saturating_sub(*at) < ANSWER_DEDUP_TTL_MS);
    // contains_key + insert under one lock hold: the whole point is that no
    // second claimant can observe the gap between them.
    if map.contains_key(id) {
        return false;
    }
    map.insert(id.to_string(), now);
    true
}

/// Give a claim back after a failed delivery so a genuine retry isn't swallowed
/// as an idempotent no-op.
fn release_decision_answer(id: &str) {
    if let Some(map) = ANSWERED_DECISIONS.lock().unwrap().as_mut() {
        map.remove(id);
    }
}

/// Record that `id`'s answer was delivered, so a later resend short-circuits.
///
/// Test-only seam, same rationale as [`decision_already_answered`]: the live
/// path records inside [`claim_decision_answer`]'s lock hold.
#[cfg(test)]
fn record_decision_answered(id: &str) {
    if id.trim().is_empty() {
        return;
    }
    ANSWERED_DECISIONS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(id.to_string(), now_ms());
}

/// Resume dedup keys (`session_id\0prompt`) dispatched this process, mapped to
/// when (ms). Guards the idempotent-resend case for `resume_session`: like
/// `spawn_session` and `decision_answer`, it is an ackable write, so on a lost
/// ack frame the phone resends it (best-effort relay — see registry::forward).
/// Unlike `spawn_session` (which the `SPAWNED_SESSIONS` pid map already dedups),
/// `serve_resume_session` had **no** guard, so a resend launched a *second*
/// `claude --resume` turn on the same session — the two disjoint `parentUuid=None`
/// roots we diagnosed from a double-submitted prompt. Keyed on session+prompt so
/// an identical resend is caught while a *different* follow-up prompt passes
/// through; pruned by age so the map can't grow unbounded.
static RESUMED_SESSIONS: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// How long a dispatched resume key blocks an identical resend — comfortably
/// longer than the phone's bounded resend window, short enough that a deliberate
/// re-send of the exact same prompt later still goes through.
const RESUME_DEDUP_TTL_MS: u64 = 60 * 1000;

/// Whether `key` (`session_id\0prompt`) was dispatched recently (a resend hit).
/// Prunes expired entries as a side effect so the map stays bounded.
fn resume_recently_dispatched(key: &str) -> bool {
    let now = now_ms();
    let mut guard = RESUMED_SESSIONS.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    map.retain(|_, at| now.saturating_sub(*at) < RESUME_DEDUP_TTL_MS);
    map.contains_key(key)
}

/// Build the resume dedup key. Keys on session **and** prompt so an identical
/// weak-net resend collides while a different follow-up prompt on the same
/// session does not (that is a new turn, not a resend). NUL-joined so no prompt
/// text can forge a session-boundary collision.
fn resume_dedup_key(session_id: &str, prompt: &str) -> String {
    format!("{session_id}\u{0}{prompt}")
}

/// Record that a resume for `key` was dispatched, so a later resend short-circuits.
fn record_resume_dispatched(key: &str) {
    if key.trim().is_empty() {
        return;
    }
    RESUMED_SESSIONS
        .lock()
        .unwrap()
        .get_or_insert_with(HashMap::new)
        .insert(key.to_string(), now_ms());
}

/// Deliver a mobile answer with idempotent-resend dedup, shared by the legacy
/// fire-and-forget `answer` event and the robust `decision_answer` req. A resend
/// for an id already delivered this process is a no-op success, so an old client
/// and a new client (or a new client's own retries) can't double-deliver.
fn deliver_decision_answer_deduped(payload: &Value) -> Result<(), String> {
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if !id.is_empty() && !claim_decision_answer(&id) {
        return Ok(());
    }
    // Hand the claim back if the delivery itself failed, so the phone's retry is
    // not short-circuited into a false success.
    match deliver_decision_answer(payload) {
        Ok(()) => Ok(()),
        Err(e) => {
            if !id.is_empty() {
                release_decision_answer(&id);
            }
            Err(e)
        }
    }
}

/// Record (or refresh) a client from its `client_hello` payload. First sighting
/// stamps `connected_at_ms`; later ones only bump `last_seen_ms` and metadata.
/// Record a `client_hello`. Returns whether this client was not in the registry
/// before (first hello, or its entry had been pruned or cleared).
fn upsert_client(payload: &Value) -> bool {
    let Some(client_id) = payload
        .get("clientId")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return false;
    };
    let now = now_ms();
    let label = payload
        .get("label")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let platform = payload
        .get("platform")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let push_subscribed = payload
        .get("pushSubscribed")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_gzip = payload
        .get("supportsGzip")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_binary = payload
        .get("supportsBinary")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let supports_delta = payload
        .get("supportsDelta")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // Treat an empty/"unknown" commit as absent so the desktop shows nothing
    // rather than a bogus version for a bundle built without a commit source.
    let app_commit = payload
        .get("appCommit")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty() && *s != "unknown")
        .map(str::to_string);
    let mut guard = CLIENTS_REGISTRY.lock().unwrap();
    let map = guard.get_or_insert_with(HashMap::new);
    // A stale entry `live_devices` has not pruned yet counts as gone.
    let is_new = map
        .get(client_id)
        .is_none_or(|e| now.saturating_sub(e.last_seen_ms) > CLIENT_STALE_MS);
    let entry = map
        .entry(client_id.to_string())
        .or_insert_with(|| MobileClientInfo {
            client_id: client_id.to_string(),
            label: label.clone(),
            platform: platform.clone(),
            push_subscribed,
            connected_at_ms: now,
            last_seen_ms: now,
            supports_gzip,
            supports_binary,
            supports_delta,
            app_commit: app_commit.clone(),
        });
    entry.label = label;
    entry.platform = platform;
    entry.push_subscribed = push_subscribed;
    entry.supports_gzip = supports_gzip;
    entry.supports_binary = supports_binary;
    entry.supports_delta = supports_delta;
    entry.app_commit = app_commit;
    entry.last_seen_ms = now;
    is_new
}

/// Forget a client that said goodbye (best-effort — mobile `pagehide` is
/// unreliable, so `CLIENT_STALE_MS` pruning is the real backstop).
fn remove_client(payload: &Value) {
    let Some(client_id) = payload.get("clientId").and_then(Value::as_str) else {
        return;
    };
    if let Some(map) = CLIENTS_REGISTRY.lock().unwrap().as_mut() {
        map.remove(client_id);
    }
}

/// Forget every client (relay reported zero clients, or we reconnected).
fn clear_clients() {
    if let Some(map) = CLIENTS_REGISTRY.lock().unwrap().as_mut() {
        map.clear();
    }
}

/// Prune stale entries and return the live devices, most-recently-seen first.
fn live_devices() -> Vec<MobileClientInfo> {
    let now = now_ms();
    let mut guard = CLIENTS_REGISTRY.lock().unwrap();
    let Some(map) = guard.as_mut() else {
        return Vec::new();
    };
    map.retain(|_, info| now.saturating_sub(info.last_seen_ms) <= CLIENT_STALE_MS);
    let mut list: Vec<MobileClientInfo> = map.values().cloned().collect();
    list.sort_by(|a, b| b.last_seen_ms.cmp(&a.last_seen_ms));
    list
}

// ── Outbound publishing ──────────────────────────────────────────────────────

static WS_STARTED: AtomicBool = AtomicBool::new(false);

/// Set by the desktop app before [`ensure_ws_client`]. Everything else — `fleet
/// serve`, `fleet webui` — is a headless host and yields the relay agent role to
/// a running desktop (see [`crate::relay_role`]).
static DESKTOP_AGENT: AtomicBool = AtomicBool::new(false);

/// Declare this process the desktop app for relay-role arbitration. Idempotent;
/// call it before `ensure_ws_client`.
pub fn set_desktop_agent() {
    DESKTOP_AGENT.store(true, Ordering::SeqCst);
}

fn agent_kind() -> crate::relay_role::AgentKind {
    if DESKTOP_AGENT.load(Ordering::SeqCst) {
        crate::relay_role::AgentKind::Desktop
    } else {
        crate::relay_role::AgentKind::Headless
    }
}
static CONNECTED: AtomicBool = AtomicBool::new(false);
static CLIENTS: AtomicUsize = AtomicUsize::new(0);
/// Bumped on every config save; the connect loop drops the current socket
/// when it observes a stale generation (secret rotation, disable, URL edit).
static CONFIG_GEN: AtomicU64 = AtomicU64::new(0);
static OUT_TX: Mutex<Option<tokio::sync::mpsc::UnboundedSender<Outbound>>> = Mutex::new(None);
/// The AES-256-GCM key derived (via `relay_crypto::derive_keys`) from the
/// pairing secret at connect time and used to seal/open every `msg` payload.
/// Set in `ws_connect_once`, cleared on disconnect. `encode_payload` falls back
/// to deriving from the config file when this is unset (a send racing connect).
static ENC_KEY: Mutex<Option<[u8; 32]>> = Mutex::new(None);

/// A frame queued for the relay. Always a JSON text frame `{type,payload}`;
/// under end-to-end encryption every `msg` payload is a sealed `{enc:"box",…}`
/// envelope, so the raw-binary transport the relay could forward verbatim is no
/// longer used (a gzip blob is not ciphertext — it would leak to the relay).
#[derive(Debug, Clone)]
enum Outbound {
    Text(String),
}
static SESSIONS_LAST_SENT: Mutex<Option<std::time::Instant>> = Mutex::new(None);
/// Set when a client joined (or the socket reconnected with clients on it); the
/// next `client_hello` consumes it and pushes the full snapshot. Needed besides
/// `upsert_client`'s "new client" verdict because a page reload rejoins under a
/// `clientId` whose registry entry is still fresh.
static SNAPSHOT_AWAITS_HELLO: AtomicBool = AtomicBool::new(false);

/// Host-supplied source for the *current* session list, kept off the request
/// path. Two consumers:
///
///   * the on-connect push, so a phone gets state the instant it connects
///     instead of waiting for the next scan-driven change, and
///   * read-only projections of the list (`today_usage`), which would otherwise
///     rescan every agent source per poll.
///
/// The host already maintains this list — the desktop `LocalBackend` fills an
/// `Arc<Mutex<Vec<SessionInfo>>>` from its watcher/poll threads, `fleet serve`
/// has `SessionSnapshot` — so a handler costs a clone instead of a disk walk.
/// Typed rather than `Value` so a projection needs no serde round trip; the
/// on-connect push serialises it at the edge instead.
///
/// When unset, every consumer falls back to scanning: the on-connect push
/// becomes a no-op (the `fleet serve` broadcast loop force-pushes on a
/// new-client presence bump anyway) and projections call `scan_all_sources`.
#[allow(clippy::type_complexity)]
static SESSIONS_PROVIDER: Mutex<
    Option<Box<dyn Fn() -> Option<Vec<crate::session::SessionInfo>> + Send + Sync>>,
> = Mutex::new(None);

/// Register the current-sessions provider (see [`SESSIONS_PROVIDER`]). Called
/// once at backend startup; a later call replaces the previous provider.
pub fn set_sessions_provider<F>(f: F)
where
    F: Fn() -> Option<Vec<crate::session::SessionInfo>> + Send + Sync + 'static,
{
    *SESSIONS_PROVIDER.lock().unwrap() = Some(Box::new(f));
}

/// The host's current session list, or `None` when there is no authoritative one
/// to hand out.
///
/// An empty list counts as "not scanned yet", not "no sessions" — every host
/// registers its provider at startup, before its first scan has filled the list,
/// so a caller that trusted the empty vec would report zero usage and push a
/// blank roster for as long as the cold scan takes. A host that genuinely has no
/// sessions falls back to a scan that also returns none, which costs nothing to
/// walk. (Same reasoning as `session_snapshot`'s first-read contract.) Applied
/// here rather than in each provider so neither host can forget it.
fn provided_sessions() -> Option<Vec<crate::session::SessionInfo>> {
    let guard = SESSIONS_PROVIDER.lock().unwrap();
    guard
        .as_ref()
        .and_then(|provider| provider())
        .filter(|sessions| !sessions.is_empty())
}

/// Push the current snapshot to clients right now, bypassing the change-dedup
/// (the caller just reset [`SESSIONS_LAST_HASH`], so a phone that connected
/// mid-idle still gets state even though nothing changed for existing clients).
/// No-op when no provider is registered — see [`SESSIONS_PROVIDER`].
///
/// Handed to a blocking worker, never run on the ws runtime. The desktop's
/// provider takes the `sessions` mutex that a rescan holds, and the body then
/// clones the whole roster, serialises it and gzips it. Inline inside the
/// `select!` arm that calls this, all of that froze the read loop, the ping and
/// every outbound frame for as long as the rescan ran — and 90s of that is a
/// heartbeat timeout, which reconnects, which lands right back here.
///
/// Called on a client's first `client_hello`, not on the relay's `presence`
/// bump. Presence arrives before the hello, when the registry has no record of
/// the joining client — or none at all right after a reconnect clears it — and
/// `all_clients_support_gzip` is false for an empty registry. The full snapshot
/// then went out uncompressed: 1.06MB on the wire on 2026-09-22 against ~230KB
/// gzipped, head-of-line blocking every reply behind it on a phone's link.
///
/// Returns the handle of the handed-off push, if there was a runtime to hand it
/// to. Production ignores it; a test must await it before releasing
/// `fleet_home_lock`, or the push runs into the next test and reads *its*
/// provider and channel.
fn push_snapshot_on_connect() -> Option<tokio::task::JoinHandle<()>> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => Some(handle.spawn_blocking(push_snapshot_now)),
        // No runtime to hand it to (unit tests drive this directly).
        Err(_) => {
            push_snapshot_now();
            None
        }
    }
}

fn push_snapshot_now() {
    let Some(sessions) = provided_sessions() else {
        return;
    };
    // Serialised here rather than by the provider: the wire wants JSON, the
    // in-process projections want the structs.
    if let Ok(v) = serde_json::to_value(&sessions) {
        publish_sessions(&v);
    }
}

fn send_raw(frame: String) {
    send_out(Outbound::Text(frame));
}

fn send_out(frame: Outbound) {
    if let Some(tx) = OUT_TX.lock().unwrap().as_ref() {
        let _ = tx.send(frame);
    }
}

fn build_msg_frame(payload: Value) -> String {
    json!({ "type": "msg", "payload": payload }).to_string()
}

/// The AES-256-GCM key for this connection. Uses the key cached at connect time;
/// falls back to deriving from the config file for the rare case of a send that
/// races the connect handshake (the frame is dropped by `send_out` anyway when
/// the socket isn't up, so the fallback only ever seals a frame that lands).
fn relay_enc_key() -> [u8; 32] {
    if let Some(k) = *ENC_KEY.lock().unwrap() {
        return k;
    }
    crate::relay_crypto::derive_keys(&load_config().secret).enc_key
}

/// Whether to gzip a `msg` payload before sealing it: only when it's big enough
/// to be worth it AND every live client can inflate (native `DecompressionStream`).
/// Compression must happen *before* encryption — ciphertext does not compress.
fn should_gzip(raw_len: usize, all_support_gzip: bool) -> bool {
    raw_len >= SESSIONS_COMPRESS_MIN_BYTES && all_support_gzip
}

/// Encode a `msg` payload for the wire: (optionally) gzip, then seal under the
/// connection's AES-256-GCM key into the `{enc:"box",iv,ct,z?}` envelope the
/// relay forwards verbatim without ever seeing the plaintext. `z:true` marks a
/// payload that was gzipped before sealing, so the peer inflates after opening.
/// The dedup/hash concerns of callers run on the uncompressed payload, so this
/// stays a pure transport concern. Falls back to sealing the raw bytes if gzip
/// itself fails — never to plaintext (that would defeat the encryption).
fn encode_payload(payload: &Value) -> Outbound {
    encode_payload_with(payload, all_clients_support_gzip())
}

/// [`encode_payload`] with the gzip capability decided by the caller — for a
/// payload addressed to one known kind of reader (see [`publish_desktop_event`]).
fn encode_payload_with(payload: &Value, gzip_ok: bool) -> Outbound {
    let raw = payload.to_string();
    let (bytes, gz) = if should_gzip(raw.len(), gzip_ok) {
        match gzip_bytes(raw.as_bytes()) {
            Some(gz) => (gz, true),
            None => (raw.into_bytes(), false),
        }
    } else {
        (raw.into_bytes(), false)
    };
    let sealed = crate::relay_crypto::seal(&relay_enc_key(), &bytes);
    let mut env = json!({ "enc": "box", "iv": sealed.iv, "ct": sealed.ct });
    if gz {
        env["z"] = Value::Bool(true);
    }
    Outbound::Text(build_msg_frame(env))
}

/// Decode an inbound `msg` payload: open the sealed `{enc:"box",…}` envelope,
/// inflate if `z`, and parse the JSON business payload. Returns `None` (frame
/// dropped) for anything that isn't a well-formed sealed envelope — under the
/// hard cutover a peer that can't encrypt simply can't talk to us, so there is
/// no plaintext fallback to be downgraded to.
fn decode_inbound_payload(payload: &Value) -> Option<Value> {
    let sealed: crate::relay_crypto::SealedBox = serde_json::from_value(payload.clone()).ok()?;
    if sealed.enc != "box" {
        return None;
    }
    let plain = match crate::relay_crypto::open(&relay_enc_key(), &sealed) {
        Ok(p) => p,
        Err(e) => {
            crate::log_debug(&format!("[mobile-relay] drop unopenable msg: {e}"));
            return None;
        }
    };
    let json = if payload.get("z").and_then(Value::as_bool).unwrap_or(false) {
        gunzip_bytes(&plain)?
    } else {
        plain
    };
    serde_json::from_slice(&json).ok()
}

/// The notify frame's `url` is the single routing field every
/// notification-click path reads: the web service worker opens it verbatim
/// (`sw.js` notificationclick), and the relay forwards it into the HarmonyOS
/// `clickAction` so the native shell can hand it to the same web code.
///
/// It carries the decision identity as a fragment (`/#d=<kind>:<id>`) rather
/// than a query, so it never reaches a server and costs nothing to route
/// client-side. `tag` already held that identity — it just had no consumer for
/// navigation, which is why a click used to land on the home screen regardless
/// of which card fired it.
///
/// One field, one meaning: with both `tag` and `url` on the wire it would be
/// easy to drift into "web routes on url, harmony routes on tag" — two parallel
/// implementations of the same thing.
fn notify_url(tag: &str) -> String {
    if tag.is_empty() {
        return "/".to_string();
    }
    format!("/#d={tag}")
}

fn build_notify_frame(title: &str, body: &str, tag: &str, badge: u32) -> String {
    json!({
        "type": "notify",
        "title": title,
        "body": body,
        "tag": tag,
        "url": notify_url(tag),
        "badge": badge,
    })
    .to_string()
}

/// How many decision cards are waiting for an answer right now — the number the
/// phone's launcher icon badges itself with.
///
/// Same set as [`serve_pending_snapshot`], counted from the id lists instead of
/// the request bodies: the count is taken on every notification, and reading
/// and parsing every pending request just to call `.len()` on the result would
/// be work for nothing. Parked cards count too, for the same reason they appear
/// in the snapshot — a parked card is still waiting on the user.
pub fn pending_decision_count() -> u32 {
    let parked = |kind: crate::parked::ParkedKind| crate::parked::ids_of(kind).len();
    let n = crate::guard::list_pending_requests().len()
        + crate::permission_prompt_ipc::list_pending_requests().len()
        + crate::elicitation::list_pending_requests().len()
        + parked(crate::parked::ParkedKind::Elicitation)
        + crate::mcp_ipc::list_pending_requests().len()
        + parked(crate::parked::ParkedKind::FleetAsk)
        + crate::plan_approval::list_pending_requests().len()
        + parked(crate::parked::ParkedKind::PlanApproval)
        + crate::mcp_a2ui_ipc::list_pending_requests().len()
        + parked(crate::parked::ParkedKind::A2uiRender);
    n as u32
}

pub fn build_decision_created_payload(kind: &str, request: Value) -> Value {
    json!({ "event": "decision_created", "kind": kind, "request": request })
}

pub fn build_decision_resolved_payload(kind: &str, id: &str) -> Value {
    json!({ "event": "decision_resolved", "kind": kind, "id": id })
}

/// Publish a new pending decision to connected mobile clients and fan out a
/// Web Push notification (push reaches phones even with the browser closed,
/// so it is sent regardless of live client presence).
pub fn publish_decision_created(kind: &str, request: Value, notify_title: &str, notify_body: &str) {
    let tag = request
        .get("id")
        .and_then(Value::as_str)
        .map(|id| format!("{kind}:{id}"))
        .unwrap_or_else(|| kind.to_string());
    send_out(encode_payload(&build_decision_created_payload(
        kind, request,
    )));
    // Counted after the card is on disk (every caller publishes from a poller
    // that just read it), so the badge includes the card this notification is
    // about rather than trailing it by one.
    send_raw(build_notify_frame(
        notify_title,
        notify_body,
        &tag,
        pending_decision_count(),
    ));
}

/// Fan out a Web Push notification that is not tied to a decision card. The
/// tap opens `notify_url(tag)`, so `tag` doubles as the phone's deep link.
///
/// Returns false when there is no relay socket to hand the frame to — the
/// caller can then keep its "already notified" marker unset and retry later.
pub fn publish_notification(title: &str, body: &str, tag: &str) -> bool {
    let Some(tx) = OUT_TX.lock().unwrap().clone() else {
        return false;
    };
    tx.send(Outbound::Text(build_notify_frame(
        title,
        body,
        tag,
        pending_decision_count(),
    )))
    .is_ok()
}

/// Tell mobile clients a decision disappeared (answered elsewhere / timed out).
pub fn publish_decision_resolved(kind: &str, id: &str) {
    send_out(encode_payload(&build_decision_resolved_payload(kind, id)));
}

/// Push one `desktop_event` payload (see `relay_events`). Gzip follows the
/// subscribing desktop tab's capability, not the phones': these frames are for
/// that tab alone, and a phone that cannot inflate one loses only a frame it
/// would have ignored anyway.
pub fn publish_desktop_event(payload: &Value, gzip_ok: bool) {
    send_out(encode_payload_with(payload, gzip_ok));
}

/// Fields the mobile client actually reads (mobile-web/src/types.ts
/// SessionInfo) — everything else is desktop-only weight. A full snapshot of
/// a long-lived install measured 535 KB; the slim list is what keeps the
/// 2s push affordable on a phone connection.
const SNAPSHOT_FIELDS: &[&str] = &[
    "id",
    "workspacePath",
    "workspaceName",
    "aiTitle",
    "slug",
    // Human rename / agent-set semantic title. Load-bearing for Codex sessions:
    // they have no local ai_title, so `fleet__set_session_title` writes here and
    // this is the only real title the phone can render. Without it the phone
    // falls back to the raw first-prompt slug.
    "titleOverride",
    "status",
    // Which tool a `stuck` session is wedged on. The phone is the surface most
    // likely to catch a wedged session first (it is what 老板 checks away from
    // the desk), and "stuck" without the tool name is not actionable — one
    // small object is worth the bytes.
    "stuckTool",
    "isSubagent",
    // Subagent drill-down: the phone keeps subagent rows (id `agent-<uuid>`) in
    // its session array purely as a lookup table for "open subagent" navigation, so
    // it needs the parent link to attach them and the type/count to label them.
    // The Tasks list still hides them via `!isSubagent`, so these never surface
    // as tasks. Absent (skipped) on every non-subagent row.
    "parentSessionId",
    "agentType",
    "runningSubagentCount",
    // Task row speed-tier pulse (shared-ts/taskSpeed.ts). Rounded to whole
    // tok/s and dropped at 0 in `slim_sessions_snapshot`: the value eases down
    // for 5 minutes after a session stops, and sub-tok/s jitter would re-push
    // every idle-ish row on each 2s tick for nothing.
    "agentTokenSpeed",
    // Ground truth for "Fleet spawned this" — the phone's Tasks list ANDs it with
    // the entrypoint check so a `claude -p` child that only inherited a Fleet
    // CLAUDE_CODE_ENTRYPOINT stops showing up as a task (mirrors desktop).
    "fleetSpawned",
    // Incognito badge on the phone's rows and detail header.
    "incognito",
    // Task model: the line root and, on a sub-task, the task it rolls up to.
    // The task list keeps only rows without a parent; the task view gathers
    // the rest under it.
    "taskId",
    "parentTaskId",
    // How a stopped sub-task's last turn ended: only a clean end reads as
    // "reported back"; one that died mid-turn or was interrupted says so.
    // One short string, absent on codex / dsh rows.
    "lastTurnEnd",
    // Task row data (current step, wait reason, sub-task counts, spend), on
    // main-conversation hops of a top-level task only.
    "taskSummary",
    "lastMessagePreview",
    "lastActivityMs",
    "createdAtMs",
    "jsonlPath",
    "model",
    // Mobile panel's "reasoning effort" row; without it, the field fails the
    // snapshot whitelist.
    "effort",
    "agentSource",
    "contextPercent",
    "totalCostUsd",
    "todos",
    "taskPlan",
    "pid",
    "pidPrecise",
    "entrypoint",
    "userMark",
    // v3 task outcome (completed / abandoned). The mobile task row should show at
    // a glance whether the task is done or abandoned, just like the desktop row.
    // Without it, the field silently disappears through the whitelist. Only present
    // on sessions that have completed; absent for all others.
    "taskOutcome",
    "procAlive",
    // Relay-chain position (hop/chainLen) — the mobile task row shows the same
    // handoff chip the desktop launchpad row does. Small object; enrich sets it
    // only for sessions on a chain, so it's absent (skipped) for the rest.
    "handoff",
    // Active fleet-watch(es) — the mobile task row shows the same watch chip the
    // desktop card does (what it's waiting on, elapsed, poll count). Small array;
    // enrich sets it only for sessions with a live watch, so absent for the rest.
    "watches",
    "waitedBy",
    // Why a remote session stopped. `status` alone would say
    // "remoteDisconnected" with no reason and no host name, and the phone is the
    // most likely place to be looking when a laptop's ssh tunnel dies. Small
    // object, absent for every session that hasn't disconnected.
    "remoteDisconnect",
    // Output that landed on the wrong machine. Same reason as above: the phone
    // is a likely place to be looking, and the warning is useless without the
    // file names. Absent for every session with a clean mirror, which is all of
    // them in normal operation.
    "mirrorWrite",
    // Account credits exhausted (codex's usage_limit_exceeded). It has no status
    // field, only this one. Without the whitelist allowing it, the phone has no
    // way to see that "this task was stopped due to insufficient credits" — and
    // the phone is where the user is most likely to notice (recharge is also on
    // mobile). Absent for normal sessions.
    "outOfCredits",
];

// The image squeeze loop lives in `fleet-image`, not here. It is the one
// per-pixel hot path in Fleet, and `image`'s generic code is monomorphized into
// whichever crate calls it — so while it sat in this file, the *whole* workspace
// had to build at `opt-level = 1` to keep the phone's 15s `tail` timeout. Its
// own crate can be pinned to `opt-level = 3` on its own; see the comment above
// `[profile.dev]` in the root `Cargo.toml`.
use fleet_image::{
    downscale_decision_asset, downscale_image, DECISION_ASSET_HARD_CAP_BYTES,
    DECISION_ASSET_MIN_DIM, DECISION_ASSET_TARGET_BYTES,
};
/// Most-recently-active sessions of *closed* tasks kept in the mobile snapshot.
/// Sessions of open tasks are always sent and are not counted against it (see
/// [`slim_sessions_snapshot`]): a busy host passes 500 Fleet-owned sessions
/// inside the scanner's 7-day window in about two days.
const SNAPSHOT_MAX_SESSIONS: usize = 500;
/// Subagent rows ride along only for this many most-recent main sessions. They
/// are uncapped otherwise and scale with history, not with what is live: on
/// 2026-09-22 this host's snapshot carried 256 subagent rows (a third of its
/// 930KB), 220 of them under tasks ranked past 100th and idle for days.
const SNAPSHOT_SUBAGENT_PARENTS: usize = 100;
/// `lastMessagePreview` cap (chars) — the list row clamps to two lines anyway.
const SNAPSHOT_PREVIEW_CHARS: usize = 160;

/// Slim a full desktop sessions snapshot down to what the mobile client
/// renders: drop subagents and non-Fleet-owned sessions, keep the most recently
/// active [`SNAPSHOT_MAX_SESSIONS`], whitelist fields, truncate previews.
///
/// The Fleet-owned filter mirrors the mobile client's own
/// `isFleetOwnedEntrypoint` gate (TasksView / NewSessionSheet only ever render
/// Fleet-launched sessions) and MUST run *before* the truncation: applying the
/// cap first let external VS Code / bare-CLI sessions occupy slots that the
/// client then discarded, cropping the visible task list below the cap and
/// making the count diverge from the desktop's.
/// The task a main session belongs to, keyed the way the phone groups rows
/// (`mobile-web/src/taskRows.ts`): a sub-task joins its parent's `taskId`, a
/// main hop uses its own `taskId`, and payload rows without one fall back to
/// the relay chain, then the session id.
fn snapshot_task_key(s: &Value) -> &str {
    let str_of = |k: &str| s.get(k).and_then(Value::as_str).filter(|v| !v.is_empty());
    if let Some(p) = str_of("parentTaskId") {
        return p;
    }
    if let Some(t) = str_of("taskId") {
        return t;
    }
    let chain = s.get("handoff").filter(|h| {
        h.get("chainLen").and_then(Value::as_u64).unwrap_or(0) > 1
    });
    if let Some(c) = chain.and_then(|h| h.get("chainId")).and_then(Value::as_str) {
        return c;
    }
    s.get("id").and_then(Value::as_str).unwrap_or("")
}

/// The whole-list form of the phone snapshot: pick the rows
/// ([`select_snapshot`]) and slim each one. See the comment above
/// [`snapshot_task_key`] for the selection rules.
pub fn slim_sessions_snapshot(sessions: &Value) -> Value {
    let Some(list) = sessions.as_array() else {
        return Value::Array(Vec::new());
    };
    let keys: Vec<SelectKeys<'_>> = list.iter().map(select_keys).collect();
    Value::Array(
        select_snapshot(&keys)
            .into_iter()
            .map(|i| slim_session_row(&list[i]))
            .collect(),
    )
}

/// What the snapshot's row selection reads off one session row.
struct SelectKeys<'a> {
    id: Option<&'a str>,
    is_subagent: bool,
    fleet_owned: bool,
    last_activity: u64,
    task_key: &'a str,
    /// A main-conversation hop (not a sub-task, whose own outcome does not
    /// close the parent) carrying a `taskOutcome`: its task is closed.
    closes_task: bool,
    parent_session_id: Option<&'a str>,
}

fn select_keys(s: &Value) -> SelectKeys<'_> {
    SelectKeys {
        id: s.get("id").and_then(Value::as_str),
        is_subagent: s.get("isSubagent").and_then(Value::as_bool).unwrap_or(false),
        fleet_owned: crate::session_launch::is_fleet_owned_entrypoint(
            s.get("entrypoint").and_then(Value::as_str),
        ),
        last_activity: s.get("lastActivityMs").and_then(Value::as_u64).unwrap_or(0),
        task_key: snapshot_task_key(s),
        closes_task: s.get("parentTaskId").and_then(Value::as_str).is_none_or(str::is_empty)
            && s.get("taskOutcome").and_then(Value::as_str).is_some(),
        parent_session_id: s.get("parentSessionId").and_then(Value::as_str),
    }
}

/// The rows the phone snapshot keeps, as indices into `keys` in shipping
/// order (see [`slim_sessions_snapshot`] for the rules). Shared by the
/// whole-list slim and the incremental [`SessionsMirror`], so the two cannot
/// pick different rows.
fn select_snapshot(keys: &[SelectKeys<'_>]) -> Vec<usize> {
    // Main (non-subagent) Fleet-owned sessions: sorted most-recent-first and
    // capped. The cap is spent only on tasks the phone can actually show —
    // subagents must not evict a visible task from a slot.
    let mut mains: Vec<usize> = (0..keys.len())
        .filter(|&i| !keys[i].is_subagent && keys[i].fleet_owned)
        .collect();
    mains.sort_by_key(|&i| std::cmp::Reverse(keys[i].last_activity));
    // The cap applies to closed tasks only. A task the boss has not accepted or
    // abandoned (ready-to-accept, waiting, needs-you) is something the phone
    // must show however long it has been idle; on 2026-11-19 this host had
    // 1396 Fleet-owned mains in the scanner window, the 500th was 47h old, and
    // two 4-day-old ready-to-accept tasks were missing from the phone.
    let closed: std::collections::HashSet<&str> = mains
        .iter()
        .filter(|&&i| keys[i].closes_task)
        .map(|&i| keys[i].task_key)
        .collect();
    let (open, done): (Vec<usize>, Vec<usize>) = mains
        .into_iter()
        .partition(|&i| !closed.contains(keys[i].task_key));
    let room = SNAPSHOT_MAX_SESSIONS.saturating_sub(open.len());
    let mut mains: Vec<usize> = open.into_iter().chain(done.into_iter().take(room)).collect();
    mains.sort_by_key(|&i| std::cmp::Reverse(keys[i].last_activity));

    // Append subagent rows whose parent is among the most recent
    // [`SNAPSHOT_SUBAGENT_PARENTS`] kept mains, so the phone can drill into them
    // (`agent-<uuid>` lookup) without them ever leaking into the task list.
    // `scan.rs` flattens direct + workflow-fanout subagents to point their
    // `parentSessionId` at the owning main session, so matching against kept
    // main ids covers every subagent — there is no deeper nesting to chase.
    let kept_ids: std::collections::HashSet<&str> = mains
        .iter()
        .take(SNAPSHOT_SUBAGENT_PARENTS)
        .filter_map(|&i| keys[i].id)
        .collect();
    let subagents = (0..keys.len()).filter(|&i| {
        keys[i].is_subagent
            && keys[i]
                .parent_session_id
                .is_some_and(|p| kept_ids.contains(p))
    });
    mains.into_iter().chain(subagents).collect()
}

/// One session row cut down to [`SNAPSHOT_FIELDS`], previews truncated.
fn slim_session_row(s: &Value) -> Value {
    let mut out = serde_json::Map::new();
    for &key in SNAPSHOT_FIELDS {
        let Some(v) = s.get(key) else { continue };
        if v.is_null() {
            continue;
        }
        if key == "agentTokenSpeed" {
            let rounded = v.as_f64().unwrap_or(0.0).round();
            if rounded >= 1.0 {
                out.insert(key.to_string(), Value::from(rounded as u64));
            }
            continue;
        }
        if key == "lastMessagePreview" {
            if let Some(text) = v.as_str() {
                if text.chars().count() > SNAPSHOT_PREVIEW_CHARS {
                    let cut: String = text.chars().take(SNAPSHOT_PREVIEW_CHARS).collect();
                    out.insert(key.to_string(), Value::String(format!("{cut}…")));
                    continue;
                }
            }
        }
        out.insert(key.to_string(), v.clone());
    }
    Value::Object(out)
}

/// The phone's copy of a host session list, kept per id so that a push
/// re-slims only the rows whose content changed.
///
/// [`publish_sessions`] takes the whole list as JSON: it slims every row,
/// hashes the slimmed list, and diffs it per id — ~25ms a push for 1,500 rows
/// (`examples/session_round_bench.rs`, release), on every 2s rescan round
/// while a phone is online, however little had changed. The desktop already
/// keeps each row's content hash (`session_delta::DeltaTracker`), so here a
/// row whose hash is unchanged keeps its slim row, slim hash and selection
/// keys, and a push costs one hash compare per row plus the selection.
#[derive(Default)]
pub struct SessionsMirror {
    rows: HashMap<String, MirrorRow>,
}

struct MirrorRow {
    src_hash: u64,
    is_subagent: bool,
    fleet_owned: bool,
    last_activity: u64,
    task_key: String,
    closes_task: bool,
    parent_session_id: Option<String>,
    slim: Value,
    /// `snapshot_hash` of `slim` — the same per-id hash
    /// [`publish_sessions`]' baseline holds, so either path can diff against
    /// a baseline the other one left.
    slim_hash: u64,
}

impl MirrorRow {
    fn new(src_hash: u64, row: &Value) -> Self {
        let k = select_keys(row);
        let slim = slim_session_row(row);
        Self {
            src_hash,
            is_subagent: k.is_subagent,
            fleet_owned: k.fleet_owned,
            last_activity: k.last_activity,
            task_key: k.task_key.to_string(),
            closes_task: k.closes_task,
            parent_session_id: k.parent_session_id.map(str::to_string),
            slim_hash: snapshot_hash(&slim),
            slim,
        }
    }

    fn keys<'a>(&'a self, id: &'a str) -> SelectKeys<'a> {
        SelectKeys {
            id: Some(id),
            is_subagent: self.is_subagent,
            fleet_owned: self.fleet_owned,
            last_activity: self.last_activity,
            task_key: &self.task_key,
            closes_task: self.closes_task,
            parent_session_id: self.parent_session_id.as_deref(),
        }
    }
}

/// The rows a mirror picked for the phone, in shipping order.
pub struct MirrorPick<'m> {
    rows: Vec<(&'m str, &'m MirrorRow)>,
}

impl MirrorPick<'_> {
    /// Hash of the whole pick, for the unchanged-list dedup. Never 0.
    pub fn hash(&self) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        for (id, r) in &self.rows {
            id.hash(&mut h);
            r.slim_hash.hash(&mut h);
        }
        h.finish() | 1
    }

    /// The slim rows, in shipping order.
    pub fn slim_rows(&self) -> Vec<Value> {
        self.rows.iter().map(|(_, r)| r.slim.clone()).collect()
    }

    /// `id → slim hash` of every picked row: the delta baseline.
    pub fn baseline(&self) -> HashMap<String, u64> {
        self.rows
            .iter()
            .map(|(id, r)| (id.to_string(), r.slim_hash))
            .collect()
    }

    /// `(upsert, remove)` against `prev`, as `session_delta::diff_snapshot`
    /// computes it for a whole slim list.
    pub fn diff(&self, prev: &HashMap<String, u64>) -> (Vec<Value>, Vec<String>) {
        let upsert = self
            .rows
            .iter()
            .filter(|(id, r)| prev.get(*id) != Some(&r.slim_hash))
            .map(|(_, r)| r.slim.clone())
            .collect();
        let kept: std::collections::HashSet<&str> = self.rows.iter().map(|(id, _)| *id).collect();
        let remove = prev
            .keys()
            .filter(|id| !kept.contains(id.as_str()))
            .cloned()
            .collect();
        (upsert, remove)
    }
}

impl SessionsMirror {
    pub fn new() -> Self {
        Self::default()
    }

    /// Bring the mirror up to `rows` — the host's whole list in display
    /// order, each row with a content hash that changes whenever the row
    /// does — and pick the phone snapshot. Only rows whose hash moved are
    /// re-slimmed; rows gone from `rows` are dropped.
    pub fn sync<'a>(&mut self, rows: impl IntoIterator<Item = (&'a str, u64, &'a Value)>) -> MirrorPick<'_> {
        let mut order: Vec<&'a str> = Vec::new();
        for (id, hash, row) in rows {
            order.push(id);
            if self.rows.get(id).is_none_or(|m| m.src_hash != hash) {
                self.rows.insert(id.to_string(), MirrorRow::new(hash, row));
            }
        }
        if self.rows.len() != order.len() {
            let present: std::collections::HashSet<&str> = order.iter().copied().collect();
            self.rows.retain(|id, _| present.contains(id.as_str()));
        }
        let listed: Vec<(&str, &MirrorRow)> = order
            .iter()
            .filter_map(|id| self.rows.get_key_value(*id).map(|(k, v)| (k.as_str(), v)))
            .collect();
        let keys: Vec<SelectKeys<'_>> = listed.iter().map(|(id, r)| r.keys(id)).collect();
        let picked = select_snapshot(&keys);
        MirrorPick {
            rows: picked.into_iter().map(|i| listed[i]).collect(),
        }
    }
}

// ── Transcript slimming (`tail` / `tail_delta`) ───────────────────────────────
//
// Raw transcript records carry far more than the phone renders: embedded
// screenshots (base64, which gzip can't shrink), whole-file `toolUseResult`
// bodies, token usage, cwd/sessionId/parentUuid bookkeeping. On one real
// session that made a single `tail` reply 2.4 MB — 1.7 MB even gzipped — while
// the client's `RawMessage` doesn't even declare `toolUseResult`, and an
// `image` block renders as the literal string "[Image]". The phone downloaded
// megabytes, inflated them, and dropped them on the floor (on a 15s request
// timeout). Slimming to the rendered field set takes that reply to ~13 KB.
//
// These whitelists mirror the mobile client's `RawMessage` / `ContentBlock`
// (mobile-web/src/types.ts) and `toolSummary` (SessionDetailView.tsx). Keep
// them in sync: a field the UI starts rendering must be added here, or it will
// arrive `undefined`.

/// Top-level record fields the mobile `RawMessage` declares. `uuid` is
/// load-bearing beyond rendering — `appendUnique` dedups tailed lines by it.
/// `isMeta`/`sourceToolUseID` drive the client's MetaFoldCard grouping.
const TAIL_MSG_FIELDS: [&str; 10] = [
    "type",
    "uuid",
    "timestamp",
    "isSidechain",
    "isCompactSummary",
    "isMeta",
    "sourceToolUseID",
    "fleetEvent",
    // Marks a user row core rewrote from a mid-turn injection (see
    // `queued_command.rs`). The row renders as a normal bubble either way;
    // without the flag the phone cannot tell the reader it arrived mid-turn.
    "fleetMidTurn",
    // A Fleet-injected message the agent has not read yet (see
    // `queued_command::mark_pending`); the bubble says so.
    "fleetPending",
];
/// Content-block fields the mobile `ContentBlock` declares and renders.
/// `is_error` feeds the tool chip's error badge; result bodies stay stripped.
const TAIL_BLOCK_FIELDS: [&str; 6] = ["text", "thinking", "name", "id", "tool_use_id", "is_error"];
/// The only `message.usage` counters the UI renders (one `↑in ↓out` line per
/// turn); cache bookkeeping counters stay stripped.
const TAIL_USAGE_FIELDS: [&str; 2] = ["input_tokens", "output_tokens"];

/// Transcript-thumbnail budget. Much tighter than a decision asset: thumbs ride
/// inline in the skeleton stream (which is otherwise ~KB-scale) and render at
/// list width, so a ~256px JPEG is plenty. Tap-to-view fetches the original on
/// demand instead.
const TAIL_THUMB_TARGET_BYTES: usize = 12 * 1024;
const TAIL_THUMB_HARD_CAP_BYTES: usize = 20 * 1024;
const TAIL_THUMB_MIN_DIM: u32 = 256;
/// Result payloads can carry several screenshots; cap how many thumb up so one
/// record can't stack unbounded thumbnails into the stream.
const TAIL_THUMB_MAX_PER_RESULT: usize = 3;

/// Thumbnail one base64 image for the skeleton stream, returning the JPEG as
/// base64. `None` means "not worth shipping" (undecodable, or the re-encode
/// couldn't get under the hard cap) — the block then slims to its old
/// type-only form.
///
/// Re-encoding runs inside every `tail` reply, and pagination re-requests the
/// full window, so results are memoised by a hash of the source base64. The
/// cache is process-wide and bounded: on overflow it is simply cleared (a
/// transcript window holds far fewer distinct images than the bound, so a
/// clear-and-refill is rare and cheap). Failures are cached too — a corrupt
/// blob shouldn't be re-decoded on every poll.
fn tail_thumb_from_base64(media_type: &str, data: &str) -> Option<String> {
    use base64::Engine as _;
    tail_thumb_cached(data, media_type, || {
        base64::engine::general_purpose::STANDARD.decode(data).ok()
    })
}

/// [`tail_thumb_from_base64`] for an image block whose bytes live in the
/// user-attachment store instead of inline — the shape a dsh transcript carries
/// (see `dsh_attachments::resolve_image_blocks`).
///
/// The path comes out of a transcript, so it is trusted no further than the
/// store: [`crate::user_attachments::exists_in_store`] canonicalizes it and
/// requires it to resolve inside the store root, so this can never become a read
/// of an arbitrary file on the host. Keying the cache on the path is sound
/// because the store is content-addressed — one path is always the same bytes.
fn tail_thumb_from_store_path(media_type: &str, path: &str) -> Option<String> {
    let file = std::path::Path::new(path);
    if !crate::user_attachments::exists_in_store(file) {
        return None;
    }
    tail_thumb_cached(path, media_type, || std::fs::read(file).ok())
}

/// The memoised re-encode behind both thumbnail entry points. `ident` keys the
/// cache; `bytes` is only called on a miss.
fn tail_thumb_cached<F>(ident: &str, media_type: &str, bytes: F) -> Option<String>
where
    F: FnOnce() -> Option<Vec<u8>>,
{
    use base64::Engine as _;
    use std::collections::HashMap;
    use std::hash::{Hash, Hasher};
    use std::sync::Mutex;

    const CACHE_MAX: usize = 64;
    static CACHE: Mutex<Option<HashMap<u64, Option<String>>>> = Mutex::new(None);

    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    ident.hash(&mut hasher);
    let key = hasher.finish();

    if let Some(cached) = CACHE
        .lock()
        .ok()
        .and_then(|guard| guard.as_ref().and_then(|m| m.get(&key).cloned()))
    {
        return cached;
    }

    let thumb = bytes().and_then(|bytes| {
        let (out, mime) = downscale_image(
            bytes,
            media_type,
            TAIL_THUMB_TARGET_BYTES,
            TAIL_THUMB_HARD_CAP_BYTES,
            TAIL_THUMB_MIN_DIM,
        );
        // `downscale_image` echoes undecodable input back unchanged — only a
        // real JPEG re-encode under the cap is worth putting on the wire.
        (mime == "image/jpeg" && out.len() <= TAIL_THUMB_HARD_CAP_BYTES)
            .then(|| base64::engine::general_purpose::STANDARD.encode(out))
    });

    if let Ok(mut guard) = CACHE.lock() {
        let map = guard.get_or_insert_with(HashMap::new);
        if map.len() >= CACHE_MAX {
            map.clear();
        }
        map.insert(key, thumb.clone());
    }
    thumb
}

/// Thumbnail one image block whichever way it carries its bytes: inline base64
/// (Claude Code, codex) or a user-attachment store path (dsh).
fn tail_thumb_of_image_block(block: &Value) -> Option<String> {
    if let Some((media_type, data)) = base64_image_source(block) {
        return tail_thumb_from_base64(media_type, data);
    }
    let source = block.get("source")?;
    if source.get("type").and_then(Value::as_str) != Some("path") {
        return None;
    }
    let media_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .unwrap_or("image/png");
    tail_thumb_from_store_path(media_type, source.get("path")?.as_str()?)
}

/// Extract a base64 image `source` from a content block, if present.
fn base64_image_source(block: &Value) -> Option<(&str, &str)> {
    let source = block.get("source")?;
    if source.get("type").and_then(Value::as_str) != Some("base64") {
        return None;
    }
    let media_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .unwrap_or("image/png");
    let data = source.get("data").and_then(Value::as_str)?;
    Some((media_type, data))
}
/// The only `tool_use.input` keys the UI reads — `toolSummary` shows exactly one
/// of these on the tool chip; everything else in `input` is dead weight (a Write
/// tool's whole file body lives there).
///
/// `description` is listed first because it is the one key `toolSummary` prefers
/// over the fallback loop rather than finding inside it: `Bash`/`PowerShell`/
/// `Agent` all carry a model-written summary line, and it reads far better on a
/// phone-width chip than the alternatives (Bash's raw command is often a long
/// escaped grep; `Agent` has no compact field at all, so without this every
/// subagent call in a session renders as the same bare "Agent" and the reader
/// cannot tell them apart). Same reasoning — and same shape — as the desktop's
/// `ToolUseBlock`. The bulky siblings (`Agent.prompt`, `AskUserQuestion.
/// questions`) stay stripped; only the label rides along.
///
/// `instruction` is `fleet__image_edit`'s prompt (`fleet__image` uses
/// `description`): the phone shows it under the generated thumbnails.
const TAIL_TOOL_INPUT_FIELDS: [&str; 9] = [
    "description",
    "command",
    "file_path",
    "pattern",
    "path",
    "query",
    "url",
    "skill",
    "instruction",
];

/// Extra `input` keys kept for Fleet's MCP control tools (`fleet__plan`, …).
/// The phone's rail label (`fleetSummary` in `mobile-web/src/views/FleetBody.tsx`)
/// is built from `action` plus the target id, and appends the free-text intent
/// (`note` → `prompt` → `text`). Without these every control call collapses to
/// its bare tool name ("plan", "notes"), and a run of plan checks reads as a
/// column of identical rows. String values are capped at
/// [`ASK_SUMMARY_MAX_CHARS`] — a handoff note or spawn prompt can be many KB.
const TAIL_FLEET_TOOL_INPUT_FIELDS: [&str; 13] = [
    "action", "plan_id", "plan", "task", "id", "slug", "title", "line_no", "note", "prompt",
    "text", // `fleet__job run`: the job card shows the command and what it queues for.
    "command", "need",
];

/// True for a Fleet control tool's wire name (`mcp__fleet__fleet__plan`) or a
/// bare `fleet__plan`; matched on the tail like the clients' `isFleetTool`.
fn is_fleet_control_tool(name: &str) -> bool {
    crate::mcp_control::CONTROL_TOOL_NAMES
        .iter()
        .any(|tool| name.ends_with(tool))
}

/// Chars kept of a decision card's summary line / chosen answer. Long enough to
/// tell two cards apart on a phone-width chip, short enough that the skeleton
/// stream stays KB-scale.
const ASK_SUMMARY_MAX_CHARS: usize = 80;

/// The decision tools, matched the same way the clients do (`isDecisionTool` in
/// `mobile-web/src/views/workRuns.ts`): MCP namespaces `fleet__ask`, so match
/// its tail; `request_user_input` is codex's.
fn is_decision_tool(name: &str) -> bool {
    name == "AskUserQuestion" || name == "request_user_input" || name.ends_with("fleet__ask")
}

/// Truncate on a char boundary (question text is mostly CJK — slicing by byte
/// would panic).
fn truncate_chars(s: &str, max: usize) -> String {
    let mut out: String = s.chars().take(max).collect();
    if out.chars().count() < s.chars().count() {
        out.push('…');
    }
    out
}

/// Summarize a decision card's `input` for the collapsed tool chip: the first
/// question's opening line plus the question count. The whole card (`questions`)
/// is far too big to ship in the skeleton stream and the input whitelist drops
/// it, which otherwise leaves every decision chip in a session with the same bare
/// "decision card" label. The opening line is exactly the right summary — Fleet's
/// interaction mode requires each question to start with a one-line summary
/// above a lone `---` divider.
fn ask_summary(input: &Map<String, Value>) -> Option<Value> {
    let questions = input.get("questions").and_then(Value::as_array)?;
    let first = questions.first()?.get("question").and_then(Value::as_str)?;
    let line = first.lines().map(str::trim).find(|l| !l.is_empty())?;
    let mut out = Map::new();
    out.insert(
        "q".into(),
        truncate_chars(line, ASK_SUMMARY_MAX_CHARS).into(),
    );
    out.insert("n".into(), (questions.len() as u64).into());
    Some(Value::Object(out))
}

/// Chars kept of an ingested deliverable's title. Same reasoning as
/// [`ASK_SUMMARY_MAX_CHARS`]: enough to tell two reports apart at phone width,
/// short enough that the skeleton stream stays KB-scale.
const INGEST_TITLE_MAX_CHARS: usize = 80;

/// A `fleet__image` / `fleet__image_edit` result's metadata, for the phone's
/// chip row under the thumbnails. The body is stripped from tail blocks, so
/// what the desktop parses out of `render_image_result`'s text
/// ([`crate::mcp_server`]) is recovered here: the `- [image] …` provenance line
/// (`image_api.rs::provenance`) verbatim, plus the image count and summed size.
///
/// Matched on the result's shape for the same reason as [`ingest_summary`]: a
/// `tool_result` block does not carry the calling tool's name.
fn image_result_summary(block: &Map<String, Value>) -> Option<Value> {
    let text = tool_result_text(block.get("content")?);
    let text = text.trim_start();
    if !text.starts_with("thread_id: ") || !text.contains(" new image(s):\n") {
        return None;
    }
    let mut count = 0u64;
    let mut bytes = 0u64;
    let mut prov: Option<&str> = None;
    let mut in_timeline = false;
    for line in text.lines() {
        if line.trim() == "What it did:" {
            in_timeline = true;
        }
        if let Some(p) = line.strip_prefix("- [image] ") {
            prov.get_or_insert(p.trim());
            continue;
        }
        if in_timeline {
            continue;
        }
        if let Some(n) = line
            .strip_prefix("- ")
            .and_then(|l| l.strip_suffix(" bytes)"))
            .and_then(|l| l.rsplit_once(" ("))
            .and_then(|(_, n)| n.parse::<u64>().ok())
        {
            count += 1;
            bytes += n;
        }
    }
    let mut out = Map::new();
    out.insert("count".into(), count.into());
    out.insert("bytes".into(), bytes.into());
    if let Some(p) = prov {
        out.insert("prov".into(), p.into());
    }
    Some(Value::Object(out))
}

/// Gist of a `fleet__artifact add` / `fleet__wiki publish` confirmation, for
/// the phone's ingest preview card.
///
/// The subject of these two calls — the artifact that just landed in the output
/// store, or the doc that just landed in the knowledge base — is the one thing in
/// a run the reader actually wants to see, and the phone can see none of it: the
/// id lives in the *result* text, which the tail strips, and the title lives in
/// `input.title`, which [`TAIL_TOOL_INPUT_FIELDS`] drops. So it is recovered
/// here, the same way `_ask` recovers a decision card's opening line.
///
/// Matched on the result *sentence* rather than the calling tool's name,
/// because a `tool_result` block does not carry one — the name is on the
/// `tool_use` block in an earlier record, which this per-block pass never sees.
/// The two format strings ([`crate::mcp_control`]'s `handle_artifact` /
/// `handle_wiki`) are specific enough for that to be safe; the cost of a false
/// positive is one card that resolves to nothing, not a wrong one.
/// `{id}` of the job a `fleet__job run` result started (`ok: job <id> started
/// in <dir>.`, `mcp_control::handle_job`). The body is stripped from the tail,
/// and without the id the phone's job card cannot find the job in the queue.
fn job_run_summary(block: &Map<String, Value>) -> Option<Value> {
    let text = tool_result_text(block.get("content")?);
    let first = text.trim().lines().next()?.trim();
    let id = first.strip_prefix("ok: job ")?.split_once(" started")?.0;
    if id.is_empty() || id.contains(char::is_whitespace) {
        return None;
    }
    Some(json!({ "id": id }))
}

fn ingest_summary(block: &Map<String, Value>) -> Option<Value> {
    let text = tool_result_text(block.get("content")?);
    // Only the first line is the sentence; what follows (where the item was
    // filed, with a free-text reason) must not reach the anchors below.
    let text = text.trim().lines().next().unwrap_or("").trim();

    if let Some(rest) = text.strip_prefix("Stored artifact ") {
        // `<id> — <title> (<kind>, <n> bytes)…`. The title is free text and may
        // itself contain " (", so the trailing group is the anchor: take the
        // LAST one that parses as `(<kind>, <n> bytes)`.
        let (id, rest) = rest.split_once(" — ")?;
        let open = rest.rfind(" (")?;
        let (title, tail) = rest.split_at(open);
        let inner = tail.trim_start_matches(" (").split(')').next()?;
        let (kind, bytes) = inner.split_once(", ")?;
        let bytes: u64 = bytes.strip_suffix(" bytes")?.parse().ok()?;
        let mut out = Map::new();
        out.insert("kind".into(), "artifact".into());
        out.insert("id".into(), id.into());
        out.insert(
            "title".into(),
            truncate_chars(title, INGEST_TITLE_MAX_CHARS).into(),
        );
        out.insert("akind".into(), kind.into());
        out.insert("bytes".into(), bytes.into());
        return Some(Value::Object(out));
    }

    if let Some(rest) = text.strip_prefix("Published ") {
        // `<slug> (version <v>, <n> total). title: <title>`
        let (slug, rest) = rest.split_once(" (version ")?;
        let (version, rest) = rest.split_once(',')?;
        let title = rest.split_once("title: ").map(|(_, t)| t).unwrap_or("");
        let mut out = Map::new();
        out.insert("kind".into(), "wiki".into());
        out.insert("slug".into(), slug.into());
        out.insert("version".into(), version.into());
        out.insert(
            "title".into(),
            truncate_chars(title, INGEST_TITLE_MAX_CHARS).into(),
        );
        return Some(Value::Object(out));
    }

    None
}

/// A `tool_result` block's body as plain text. Claude Code writes it either as
/// a bare string or as an array of `{type:"text", text}` blocks.
fn tool_result_text(content: &Value) -> String {
    match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| b.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n"),
        _ => String::new(),
    }
}

/// Digest a record's `toolUseResult` into a flat, few-dozen-byte stat object
/// for the tool chip's header (diff ± counts, match counts, subagent totals…),
/// so the phone can show the desktop's stat chips without downloading result
/// bodies. Field names mirror the shapes catalogued in the desktop's
/// `toolResults.ts`; `toolUseResult` is an internal Claude Code payload whose
/// keys differ per tool, so every probe is shape-based and optional. Errored
/// calls degrade `toolUseResult` to a bare string — no digest, the block's
/// `is_error` bit already tells the story.
/// Prefix of Claude Code's cwd-restore notice — housekeeping the harness writes
/// to a Bash call's stderr, not the command's own output.
pub(crate) const CWD_RESET_NOTICE: &str = "Shell cwd was reset to ";

fn tool_result_digest(meta: &Value) -> Option<Value> {
    // MCP tools (`fleet__ask`) hand back their payload as a JSON *string* where
    // native tools hand back an object; parse that form too so a decision card's
    // answer digests like any other stat. An errored call's bare prose string
    // fails to parse and yields no digest, as before.
    let parsed: Value;
    let obj = match meta {
        Value::Object(o) => o,
        Value::String(s) => {
            parsed = serde_json::from_str(s).ok()?;
            parsed.as_object()?
        }
        _ => return None,
    };
    let mut d = Map::new();
    // Decision card: the chosen label, for the collapsed chip. `answers` is
    // keyed by question text; on a multi-question card the map is key-sorted
    // (serde_json without `preserve_order`), so the chip shows one answer of
    // several — the expanded body is where every question is spelled out.
    if let Some(answer) = obj
        .get("answers")
        .and_then(Value::as_object)
        .and_then(|a| a.values().find_map(Value::as_str))
    {
        d.insert(
            "answer".into(),
            truncate_chars(answer, ASK_SUMMARY_MAX_CHARS).into(),
        );
    }
    // Edit / Write: unified-diff hunks → ±line counts.
    if let Some(hunks) = obj.get("structuredPatch").and_then(Value::as_array) {
        let (mut added, mut removed) = (0u64, 0u64);
        for lines in hunks
            .iter()
            .filter_map(|h| h.get("lines").and_then(Value::as_array))
        {
            for line in lines.iter().filter_map(Value::as_str) {
                match line.as_bytes().first() {
                    Some(b'+') => added += 1,
                    Some(b'-') => removed += 1,
                    _ => {}
                }
            }
        }
        d.insert("added".into(), added.into());
        d.insert("removed".into(), removed.into());
    }
    // Bash: stdout/stderr line counts + interrupted flag (no exit code exists).
    if let (Some(stdout), Some(stderr)) = (
        obj.get("stdout").and_then(Value::as_str),
        obj.get("stderr").and_then(Value::as_str),
    ) {
        // `Shell cwd was reset to …` is the harness restoring the session cwd
        // after a `cd`, not output the command produced — measured 2026-09-12,
        // all 289 non-empty stderrs across the 120 newest transcripts were
        // exactly that notice. Counting it made `stderrLines` claim a command
        // wrote to stderr when it hadn't (the desktop's twin fix lives in
        // `toolResults.ts::asBashResult`).
        let count = |s: &str| {
            s.lines()
                .filter(|l| !l.trim().is_empty() && !l.trim_start().starts_with(CWD_RESET_NOTICE))
                .count() as u64
        };
        d.insert("stdoutLines".into(), count(stdout).into());
        d.insert("stderrLines".into(), count(stderr).into());
        if obj.get("interrupted") == Some(&Value::Bool(true)) {
            d.insert("interrupted".into(), true.into());
        }
    }
    // Agent subagent run totals.
    if let Some(status) = obj.get("status").and_then(Value::as_str) {
        d.insert("agentStatus".into(), status.into());
        // The subagent's session id (`agent-<uuid>` is scanned from `agentId`);
        // it's the only handle the phone's "open subagent" button has to look the
        // subagent up in the session array and drill into its transcript.
        if let Some(id) = obj.get("agentId").and_then(Value::as_str) {
            d.insert("agentId".into(), id.into());
        }
        for (src, dst) in [
            ("totalDurationMs", "durationMs"),
            ("totalTokens", "tokens"),
            ("totalToolUseCount", "toolUses"),
        ] {
            if let Some(v) = obj.get(src).filter(|v| v.is_number()) {
                d.insert(dst.into(), v.clone());
            }
        }
    }
    // Grep / Glob search stats.
    if let Some(files) = obj.get("numFiles").filter(|v| v.is_number()) {
        d.insert("files".into(), files.clone());
        if let Some(m) = obj
            .get("numMatches")
            .or_else(|| obj.get("totalMatches"))
            .filter(|v| v.is_number())
        {
            d.insert("matches".into(), m.clone());
        }
        if obj.get("truncated") == Some(&Value::Bool(true)) {
            d.insert("truncated".into(), true.into());
        }
    }
    // WebSearch: result-link count.
    if let Some(links) = obj.get("links").and_then(Value::as_array) {
        d.insert("links".into(), (links.len() as u64).into());
    }
    // WebFetch: HTTP status + payload size.
    if obj.get("url").is_some() {
        if let Some(code) = obj.get("code").filter(|v| v.is_number()) {
            d.insert("httpCode".into(), code.clone());
        }
        if let Some(bytes) = obj.get("bytes").filter(|v| v.is_number()) {
            d.insert("bytes".into(), bytes.clone());
        }
    }
    // TodoWrite: done/total of the new checklist.
    if let Some(todos) = obj.get("newTodos").and_then(Value::as_array) {
        let done = todos
            .iter()
            .filter(|t| t.get("status").and_then(Value::as_str) == Some("completed"))
            .count() as u64;
        d.insert("todoDone".into(), done.into());
        d.insert("todoTotal".into(), (todos.len() as u64).into());
    }
    // TaskStop: the command of the background task that was killed. Its *input*
    // is only the opaque `task_id`, so without this the phone's row says nothing
    // about what was stopped. `task_type` gates it so a foreign payload with a
    // stray `command` key doesn't match; multi-line commands keep their first
    // line, which is all a phone-width row can show anyway.
    if obj.get("task_type").and_then(Value::as_str).is_some() {
        if let Some(cmd) = obj.get("command").and_then(Value::as_str) {
            let first = cmd.trim().lines().next().unwrap_or("").trim();
            if !first.is_empty() {
                d.insert(
                    "stoppedCommand".into(),
                    truncate_chars(first, ASK_SUMMARY_MAX_CHARS).into(),
                );
            }
        }
    }
    // TaskOutput: which background task is being read. Same problem as TaskStop
    // — the input is an opaque `task_id` — and the readable handle is the
    // description the task was launched with, nested under `task`.
    if let Some(desc) = obj
        .get("task")
        .and_then(Value::as_object)
        .and_then(|t| t.get("description"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        d.insert(
            "taskDescription".into(),
            truncate_chars(desc, ASK_SUMMARY_MAX_CHARS).into(),
        );
    }
    if d.is_empty() {
        None
    } else {
        Some(Value::Object(d))
    }
}

/// Slim one content block to the fields the mobile renders. An `image` block
/// sheds its original base64 `source` — the biggest and least compressible part
/// of a transcript — and carries a server-side ~256px JPEG thumbnail instead
/// (`_thumb: true`); an undecodable image keeps only its `type` and renders as
/// the "[Image]" placeholder. A `tool_result` block's body stays stripped, but
/// any images inside it surface as a capped `_thumbs` list.
fn slim_tail_block(block: &Value) -> Value {
    let Some(obj) = block.as_object() else {
        return block.clone();
    };
    let mut out = Map::new();
    if let Some(ty) = obj.get("type") {
        out.insert("type".into(), ty.clone());
    }
    for key in TAIL_BLOCK_FIELDS {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(input) = obj.get("input").and_then(Value::as_object) {
        let mut slim_input = Map::new();
        for key in TAIL_TOOL_INPUT_FIELDS {
            if let Some(v) = input.get(key) {
                slim_input.insert(key.into(), v.clone());
            }
        }
        if obj
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(is_fleet_control_tool)
        {
            for key in TAIL_FLEET_TOOL_INPUT_FIELDS {
                let Some(v) = input.get(key) else { continue };
                let v = match v.as_str() {
                    Some(s) => Value::String(truncate_chars(s, ASK_SUMMARY_MAX_CHARS)),
                    None => v.clone(),
                };
                slim_input.insert(key.into(), v);
            }
        }
        if !slim_input.is_empty() {
            out.insert("input".into(), Value::Object(slim_input));
        }
        if obj
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(is_decision_tool)
        {
            if let Some(ask) = ask_summary(input) {
                out.insert("_ask".into(), ask);
            }
        }
    }
    match obj.get("type").and_then(Value::as_str) {
        Some("image") => {
            if let Some(thumb) = tail_thumb_of_image_block(block) {
                out.insert(
                    "source".into(),
                    json!({ "type": "base64", "media_type": "image/jpeg", "data": thumb }),
                );
                out.insert("_thumb".into(), true.into());
            }
        }
        Some("tool_result") => {
            let thumbs: Vec<Value> = obj
                .get("content")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                .filter_map(tail_thumb_of_image_block)
                .take(TAIL_THUMB_MAX_PER_RESULT)
                .map(Value::from)
                .collect();
            if !thumbs.is_empty() {
                out.insert("_thumbs".into(), Value::Array(thumbs));
            }
            if let Some(ingest) = ingest_summary(obj) {
                out.insert("_ingest".into(), ingest);
            }
            if let Some(job) = job_run_summary(obj) {
                out.insert("_job".into(), job);
            }
            if let Some(image) = image_result_summary(obj) {
                out.insert("_image".into(), image);
            }
        }
        _ => {}
    }
    Value::Object(out)
}

/// Slim one transcript record to the mobile `RawMessage` field set. Row count is
/// preserved (rows the client filters out still ship, just empty-ish): the
/// client's "load more" gate compares `messages.length` against the requested
/// `n`, so dropping rows here would silently kill pagination.
fn slim_tail_message(msg: &Value) -> Value {
    let Some(obj) = msg.as_object() else {
        return msg.clone();
    };
    let mut out = Map::new();
    for key in TAIL_MSG_FIELDS {
        if let Some(v) = obj.get(key) {
            out.insert(key.into(), v.clone());
        }
    }
    if let Some(message) = obj.get("message").and_then(Value::as_object) {
        let mut slim_msg = Map::new();
        if let Some(role) = message.get("role") {
            slim_msg.insert("role".into(), role.clone());
        }
        // Turn metadata for the per-turn usage line and run-termination checks.
        for key in ["model", "stop_reason"] {
            if let Some(v) = message.get(key) {
                slim_msg.insert(key.into(), v.clone());
            }
        }
        if let Some(usage) = message.get("usage").and_then(Value::as_object) {
            let mut slim_usage = Map::new();
            for key in TAIL_USAGE_FIELDS {
                if let Some(v) = usage.get(key) {
                    slim_usage.insert(key.into(), v.clone());
                }
            }
            if !slim_usage.is_empty() {
                slim_msg.insert("usage".into(), Value::Object(slim_usage));
            }
        }
        match message.get("content") {
            // Block list: slim each block. The record-level `toolUseResult`
            // (stripped as a whole) is digested into a tiny `_digest` stat
            // object on the record's `tool_result` block, keyed client-side by
            // `tool_use_id` for the matching tool chip's header.
            Some(Value::Array(blocks)) => {
                let digest = obj.get("toolUseResult").and_then(tool_result_digest);
                let slimmed = blocks.iter().map(|b| {
                    let mut slim = slim_tail_block(b);
                    if let (Some(d), Some("tool_result")) =
                        (&digest, b.get("type").and_then(Value::as_str))
                    {
                        if let Some(o) = slim.as_object_mut() {
                            o.insert("_digest".into(), d.clone());
                        }
                    }
                    slim
                });
                slim_msg.insert("content".into(), Value::Array(slimmed.collect()));
            }
            // Plain string content is rendered verbatim.
            Some(other) => {
                slim_msg.insert("content".into(), other.clone());
            }
            None => {}
        }
        out.insert("message".into(), Value::Object(slim_msg));
    }
    Value::Object(out)
}

/// Slim a list of transcript records for the wire. Used by both `tail` and
/// `tail_delta` — the delta lines are appended to the same list, so slimming
/// only the initial tail would let one fat record re-inflate the transcript.
pub fn slim_tail_messages(msgs: Vec<Value>) -> Vec<Value> {
    msgs.iter().map(slim_tail_message).collect()
}

/// Hash of the last snapshot actually sent; unchanged data is not re-pushed.
/// Reset on client presence changes (see `ws_connect_once`) so a phone that
/// just connected still gets the current state on the next scan tick.
static SESSIONS_LAST_HASH: AtomicU64 = AtomicU64::new(0);

/// Per-session baseline: `id → hash of that session's slim JSON` for the last
/// full state every current client holds. `None` means "no baseline" — the next
/// push must be a full `sessions` snapshot (a fresh/reconnected client has no
/// state to diff against). Reset to `None` alongside [`SESSIONS_LAST_HASH`] at
/// every presence change. When present *and* every client supports deltas,
/// `publish_sessions` emits a `sessions_delta{upsert,remove}` computed against
/// this map instead of re-sending the whole list.
static SESSIONS_BASELINE: Mutex<Option<HashMap<String, u64>>> = Mutex::new(None);

/// Clear both the whole-list dedup hash and the per-session delta baseline, so
/// the next `publish_sessions` re-sends a full snapshot and rebuilds the
/// baseline. Called at every presence change (new socket / client joined).
fn reset_sessions_dedup() {
    SESSIONS_LAST_HASH.store(0, Ordering::SeqCst);
    *SESSIONS_BASELINE.lock().unwrap() = None;
}

// The per-id diff helpers are shared with the desktop and `fleet serve` pushes.
use crate::session_delta::{diff_snapshot, per_id_hashes, snapshot_hash};

/// Below this serialized size, gzip costs more (per-frame gzip header) than it
/// saves, so small payloads are sealed uncompressed.
const SESSIONS_COMPRESS_MIN_BYTES: usize = 4096;

/// Whether every live client can inflate a gzipped payload (native
/// `DecompressionStream`, reported as `supportsGzip` in `client_hello`). A
/// single client that can't (or an empty registry) forces uncompressed sealing
/// for the whole channel — the relay broadcasts one frame to all clients, so we
/// can't compress for some only.
fn all_clients_support_gzip() -> bool {
    let devices = live_devices();
    !devices.is_empty() && devices.iter().all(|d| d.supports_gzip)
}

/// Whether every live client can apply a `sessions_delta` frame (reported as
/// `supportsDelta` in `client_hello`). A single client that can't — or an empty
/// registry — forces full snapshots for the whole channel, since the relay
/// broadcasts one frame to all clients and a delta is meaningless to a client
/// that never received the matching baseline.
fn all_clients_support_delta() -> bool {
    let devices = live_devices();
    !devices.is_empty() && devices.iter().all(|d| d.supports_delta)
}

/// gzip a byte slice to raw bytes (compressed *before* encryption).
/// Returns `None` if compression itself fails (then the caller seals raw bytes).
fn gzip_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::Write as _;
    let mut enc = GzEncoder::new(Vec::new(), Compression::default());
    enc.write_all(bytes).ok()?;
    enc.finish().ok()
}

/// Inflate raw gzip bytes (the plaintext of a sealed payload that was gzipped
/// before encryption). Returns `None` on malformed gzip (the frame is dropped).
fn gunzip_bytes(bytes: &[u8]) -> Option<Vec<u8>> {
    use std::io::Read as _;
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(bytes)
        .read_to_end(&mut out)
        .ok()?;
    Some(out)
}

/// Push a sessions snapshot. Skipped when no client is online (Web Push is
/// pointless for passive data), throttled to one per 2s, slimmed to the
/// mobile field set, and deduplicated against the last pushed content.
///
/// When every live client advertises `supportsDelta` *and* a per-session
/// baseline exists, only the sessions that changed (`upsert`) and the ids that
/// vanished (`remove`) ship, as a `sessions_delta` frame — a busy fleet whose
/// token counts tick every message no longer re-pushes the whole ≤500-row list
/// each time. Otherwise (any legacy client present, or no baseline yet after a
/// (re)connect) a full `sessions` snapshot ships and (re)seeds the baseline.
///
/// Either frame is compressed by `encode_payload` (~110KB→29KB for a full
/// snapshot on this repo's own data); the hash/diff dedup here runs on the
/// uncompressed content, so compression stays a pure transport concern.
pub fn publish_sessions(sessions: &Value) {
    if !CONNECTED.load(Ordering::SeqCst) || CLIENTS.load(Ordering::SeqCst) == 0 {
        return;
    }
    // Nobody has said hello yet, so nobody's gzip support is known and this would
    // ship uncompressed. Their hello pushes a full snapshot anyway.
    if live_devices().is_empty() {
        return;
    }
    {
        let mut last = SESSIONS_LAST_SENT.lock().unwrap();
        if let Some(t) = *last {
            if t.elapsed() < SESSIONS_THROTTLE {
                // Hold it for the trailing edge instead of dropping it. The
                // throttle used to discard outright, which is fine only while
                // more updates keep coming: the one that matters most —
                // "the turn finished, this session is idle" — is precisely the
                // update after which nothing else is written, so there was no
                // later publish to carry it. Land inside the window and the
                // phone sat on the previous state until some unrelated change
                // or a reconnect happened to refresh it.
                *SESSIONS_PENDING.lock().unwrap() = Some(sessions.clone());
                ensure_sessions_flush_thread();
                return;
            }
        }
        *last = Some(std::time::Instant::now());
    }
    // Superseded by this push; a stale one must not be replayed over it.
    *SESSIONS_PENDING.lock().unwrap() = None;
    let slim = slim_sessions_snapshot(sessions);
    let hash = snapshot_hash(&slim);
    if SESSIONS_LAST_HASH.swap(hash, Ordering::SeqCst) == hash {
        return; // whole list unchanged since the last push
    }

    // Decide full vs delta under the baseline lock so a concurrent presence
    // reset can't interleave between the diff and the baseline update.
    let mut baseline = SESSIONS_BASELINE.lock().unwrap();
    let can_delta = all_clients_support_delta() && baseline.is_some();
    let frame = if can_delta {
        let (upsert, remove) = diff_snapshot(baseline.as_ref().unwrap(), &slim);
        *baseline = Some(per_id_hashes(&slim));
        // The whole-list hash changed, so per-id diff normally finds something;
        // guard the degenerate case (e.g. hash collision) by sending nothing.
        if upsert.is_empty() && remove.is_empty() {
            return;
        }
        json!({ "event": "sessions_delta", "upsert": upsert, "remove": remove })
    } else {
        *baseline = Some(per_id_hashes(&slim));
        json!({ "event": "sessions", "sessions": slim })
    };
    drop(baseline);
    send_out(encode_payload(&frame));
}

/// Whether a sessions push would go anywhere right now: the socket is up, a
/// client is present and at least one has said hello. Callers check it before
/// taking whatever lock guards the rows they would hand to
/// [`publish_session_rows`], so an offline phone costs nothing.
pub fn sessions_push_wanted() -> bool {
    CONNECTED.load(Ordering::SeqCst)
        && CLIENTS.load(Ordering::SeqCst) > 0
        && !live_devices().is_empty()
}

/// The per-row mirror [`publish_session_rows`] keeps between pushes.
static SESSIONS_MIRROR: Mutex<Option<SessionsMirror>> = Mutex::new(None);

/// Set when [`publish_session_rows`] landed inside the throttle window: the
/// trailing-edge flush then asks the registered puller for the current rows
/// instead of replaying a held copy (the row form borrows the caller's list,
/// so there is nothing to hold).
static SESSIONS_PULL_PENDING: AtomicBool = AtomicBool::new(false);

type RowsPuller = Box<dyn Fn() + Send + Sync + 'static>;
static SESSIONS_ROWS_PULLER: Mutex<Option<RowsPuller>> = Mutex::new(None);

/// Register the callback the trailing-edge flush runs to re-publish the
/// current rows (it should end in [`publish_session_rows`]).
pub fn set_session_rows_puller(f: impl Fn() + Send + Sync + 'static) {
    *SESSIONS_ROWS_PULLER.lock().unwrap() = Some(Box::new(f));
}

/// [`publish_sessions`] for a host that already keeps each row's content hash
/// (`session_delta::DeltaTracker::iter_rows`): `rows` is the whole list in
/// display order as `(id, content hash, row JSON)`. Only rows whose hash
/// moved are re-slimmed (see [`SessionsMirror`]); everything else — presence
/// gate, 2s throttle with trailing edge, whole-list dedup, full-vs-delta
/// choice and baseline — matches [`publish_sessions`], whose per-id baseline
/// uses the same slim-row hash, so the two paths can follow one another.
pub fn publish_session_rows<'a>(rows: impl IntoIterator<Item = (&'a str, u64, &'a Value)>) {
    if !sessions_push_wanted() {
        return;
    }
    {
        let mut last = SESSIONS_LAST_SENT.lock().unwrap();
        if let Some(t) = *last {
            if t.elapsed() < SESSIONS_THROTTLE {
                // Trailing edge, as in `publish_sessions`.
                SESSIONS_PULL_PENDING.store(true, Ordering::SeqCst);
                ensure_sessions_flush_thread();
                return;
            }
        }
        *last = Some(std::time::Instant::now());
    }
    *SESSIONS_PENDING.lock().unwrap() = None;
    SESSIONS_PULL_PENDING.store(false, Ordering::SeqCst);

    let mut mirror_slot = SESSIONS_MIRROR.lock().unwrap();
    let mirror = mirror_slot.get_or_insert_with(SessionsMirror::new);
    let pick = mirror.sync(rows);
    let hash = pick.hash();
    if SESSIONS_LAST_HASH.swap(hash, Ordering::SeqCst) == hash {
        return;
    }
    let mut baseline = SESSIONS_BASELINE.lock().unwrap();
    let can_delta = all_clients_support_delta() && baseline.is_some();
    let frame = if can_delta {
        let (upsert, remove) = pick.diff(baseline.as_ref().unwrap());
        *baseline = Some(pick.baseline());
        if upsert.is_empty() && remove.is_empty() {
            return;
        }
        json!({ "event": "sessions_delta", "upsert": upsert, "remove": remove })
    } else {
        *baseline = Some(pick.baseline());
        json!({ "event": "sessions", "sessions": pick.slim_rows() })
    };
    drop(baseline);
    drop(mirror_slot);
    send_out(encode_payload(&frame));
}

/// The most recent snapshot the throttle held back, waiting for the window to
/// close. At most one — a newer snapshot supersedes an older one, since both
/// describe the same thing and only the latest is true.
static SESSIONS_PENDING: Mutex<Option<Value>> = Mutex::new(None);
static SESSIONS_FLUSH_STARTED: AtomicBool = AtomicBool::new(false);

/// How often the trailing-edge flush looks for a held-back snapshot. Well under
/// [`SESSIONS_THROTTLE`], so a held snapshot goes out shortly after the window
/// closes rather than a whole window later.
const SESSIONS_FLUSH_INTERVAL: Duration = Duration::from_millis(500);

/// Start the trailing-edge flusher, once per process.
///
/// Lazily started from the throttle's reject path: a Fleet whose phone never
/// connects, or whose updates never bunch up, never pays for the thread.
fn ensure_sessions_flush_thread() {
    if SESSIONS_FLUSH_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    if let Err(e) = std::thread::Builder::new()
        .name("relay-sessions-flush".into())
        .spawn(|| loop {
            std::thread::sleep(SESSIONS_FLUSH_INTERVAL);
            flush_pending_sessions();
        })
    {
        // Without the thread the throttle is back to dropping held snapshots,
        // so let the flag fall back and give a later publish another chance.
        SESSIONS_FLUSH_STARTED.store(false, Ordering::SeqCst);
        crate::log_debug(&format!("[mobile-relay] sessions flush spawn failed: {e}"));
    }
}

/// Publish the held-back snapshot once the throttle window has passed.
fn flush_pending_sessions() {
    {
        // Checked and released before the republish below, which takes the
        // same lock — holding it across the call would deadlock.
        let last = SESSIONS_LAST_SENT.lock().unwrap();
        if last.is_some_and(|t| t.elapsed() < SESSIONS_THROTTLE) {
            return;
        }
    }
    if SESSIONS_PULL_PENDING.swap(false, Ordering::SeqCst) {
        // The row form held nothing back; ask the host for its current rows.
        // Taken out of the lock first: the puller ends in
        // `publish_session_rows`, which may register a new pull.
        let puller = SESSIONS_ROWS_PULLER.lock().unwrap().take();
        if let Some(pull) = puller {
            pull();
            let mut slot = SESSIONS_ROWS_PULLER.lock().unwrap();
            if slot.is_none() {
                *slot = Some(pull);
            }
            // A newer JSON snapshot parked meanwhile is older than the rows
            // just pulled; drop it.
            *SESSIONS_PENDING.lock().unwrap() = None;
            return;
        }
    }
    let Some(pending) = SESSIONS_PENDING.lock().unwrap().take() else {
        return;
    };
    // Straight back through the normal path: it owns hash dedup, the full-vs-
    // delta decision and the baseline. If the window closed under us in the
    // meantime it simply parks the snapshot again for the next tick.
    publish_sessions(&pending);
}

// ── Inbound: answers and requests from mobile clients ────────────────────────

/// Business frame acknowledging that a write `req` reached the desktop, sent
/// before the final `reply` (Plan A early ack). Carries the same `req_id` so the
/// client can correlate it.
fn ack_frame(req_id: &Value) -> Value {
    json!({ "event": "ack", "req_id": req_id })
}

/// Whether a `req` method warrants an early submit-ack. Write methods (which
/// have side effects and whose "did it land?" the client acts on) do; read
/// methods (idempotent, just retried) don't. Kept in sync with the write-method
/// arm of `serve_request`.
fn is_ackable_method(method: &str) -> bool {
    matches!(
        method,
        "spawn_session"
            | "resume_session"
            | "enqueue_message"
            | "cancel_pending_message"
            | "interrupt"
            | "stop"
            | "session_mark"
            | "accept_tasks"
            | "reopen_tasks"
            | "task_profile_set"
            | "subtasks_resume"
            | "set_resume_settings"
            | "session_explain_ask"
            | "upload_attachment"
            | "library_ingest_create"
            | "library_ingest_chunk"
            | "library_ingest_start"
            | "library_ingest_undo"
            | "decision_answer"
    )
}

/// Handle one business payload sent by a mobile client. Returns an optional
/// reply payload to send back. Implemented in this module so the write-back
/// path stays unit-testable without sockets.
pub fn handle_client_payload(payload: &Value) -> Option<Value> {
    match payload.get("event").and_then(Value::as_str) {
        Some("answer") => {
            if let Err(e) = handle_answer(payload) {
                crate::log_debug(&format!("[mobile-relay] bad answer: {e}"));
            }
            None
        }
        Some("req") => {
            // Early submit-ack: for write methods, tell the client "received, now
            // processing" the instant the req lands, before the (possibly slower)
            // work + final reply. Lets the client confirm its submit reached the
            // desktop without waiting out the whole request timeout. Reads don't
            // ack — they just retry, and the extra frame isn't worth it on hot
            // polling paths. The ack rides the same best-effort relay path as the
            // reply, so it's a latency/feedback win, not a delivery guarantee (the
            // resend + dedup guard in serve_spawn_session covers loss).
            let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
            if is_ackable_method(method) {
                let req_id = payload.get("req_id").cloned().unwrap_or(Value::Null);
                send_out(encode_payload(&ack_frame(&req_id)));
            }
            Some(handle_request(payload))
        }
        // Presence announcements — kept in a local registry surfaced via
        // `status().devices`; no reply needed.
        // The first hello from a client is also when it gets its full snapshot:
        // only now is its `supportsGzip` on record (see `SNAPSHOT_AWAITS_HELLO`).
        Some("client_hello") => {
            let is_new = upsert_client(payload);
            if SNAPSHOT_AWAITS_HELLO.swap(false, Ordering::SeqCst) || is_new {
                reset_sessions_dedup();
                let _ = push_snapshot_on_connect();
            }
            None
        }
        Some("client_bye") => {
            remove_client(payload);
            None
        }
        other => {
            crate::log_debug(&format!("[mobile-relay] unknown client event: {other:?}"));
            None
        }
    }
}

/// Route a mobile answer through `parked::deliver`, exactly as the desktop panel
/// and the probe API do: a live card unblocks the waiting hook/MCP subprocess via
/// its `<id>.response.json`, and a parked one (whose producer is long gone)
/// resumes the session with the answer instead.
fn handle_answer(payload: &Value) -> Result<(), String> {
    deliver_decision_answer_deduped(payload)
}

/// `req`-channel form of a decision answer — the phone's robust path. Unlike the
/// fire-and-forget `answer` event, this rides req/reply so the phone gets a
/// delivery verdict and resends on loss; the dedup in
/// [`deliver_decision_answer_deduped`] is what makes that resend safe. Returns a
/// null reply body on success (the phone only acts on `ok`).
fn serve_decision_answer(params: &Value) -> Result<Value, String> {
    deliver_decision_answer_deduped(params).map(|()| Value::Null)
}

/// Deliver a normalized decision response through the same live/parked path
/// used by mobile and desktop clients. Fleet Cloud Runner calls this boundary
/// after durably claiming a `decision.response` command.
pub fn deliver_decision_answer(payload: &Value) -> Result<(), String> {
    let kind = payload
        .get("kind")
        .and_then(Value::as_str)
        .ok_or("missing kind")?;
    let id = payload
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("missing id")?
        .to_string();
    let str_field = |key: &str| -> Option<String> {
        payload
            .get(key)
            .and_then(Value::as_str)
            .map(str::to_string)
            .filter(|s| !s.is_empty())
    };
    match kind {
        "guard" => {
            let allow = payload
                .get("allow")
                .and_then(Value::as_bool)
                .ok_or("missing allow")?;
            // "Always allow": persist the rule BEFORE writing the response file
            // so a subsequent `fleet guard` for the same prefix already sees it
            // (same order as the desktop panel and `/guard/respond`). Only
            // honoured on allow — "Block + always allow" would be nonsensical.
            if allow {
                if let Some(rule) = payload
                    .get("alwaysAllow")
                    .cloned()
                    .and_then(|v| serde_json::from_value::<crate::guard::GuardAlwaysAllow>(v).ok())
                {
                    if !rule.prefix.trim().is_empty() {
                        crate::audit::add_guard_allow_rule(rule.prefix, rule.source_tag);
                    }
                }
            }
            crate::guard::write_response(&crate::guard::GuardResponse {
                id,
                decision: if allow {
                    crate::guard::GuardDecision::Allow
                } else {
                    crate::guard::GuardDecision::Block
                },
                reason: str_field("reason"),
            })
        }
        "elicitation" => {
            let answers: std::collections::HashMap<String, String> = payload
                .get("answers")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("bad answers: {e}"))?
                .unwrap_or_default();
            let declined = payload
                .get("declined")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // Terminal button: the phone sends `taskOutcome` alongside
            // `declined: true`, exactly like the fleet-ask arm below.
            let task_outcome = payload
                .get("taskOutcome")
                .and_then(|v| serde_json::from_value(v.clone()).ok());
            let resp = crate::elicitation::ElicitationResponse {
                id: id.clone(),
                declined,
                answers,
                task_outcome,
            };
            crate::elicitation::deliver_response(&resp)
        }
        "fleet-ask" => {
            let answers: std::collections::BTreeMap<String, String> = payload
                .get("answers")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("bad answers: {e}"))?
                .unwrap_or_default();
            let cancelled = payload
                .get("cancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            // v3 terminal button: the phone sends `taskOutcome` alongside
            // `cancelled: true` when the user pressed "end task" / "abandon task", so the
            // phone stamps the same session terminal state the desktop does.
            let task_outcome = payload
                .get("taskOutcome")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok());
            let resp = crate::mcp_ipc::FleetAskResponse {
                id: id.clone(),
                answers,
                cancelled,
                task_outcome,
                side_question_digest: None,
            };
            crate::mcp_ipc::deliver_response(&resp)
        }
        "plan-approval" => {
            let decision = str_field("decision").ok_or("missing decision")?;
            let resp = crate::plan_approval::PlanApprovalResponse {
                id: id.clone(),
                decision,
                edited_plan: str_field("editedPlan"),
                feedback: str_field("feedback"),
            };
            // `dismissed: false` — a rejection is an answer the agent has to wake
            // up and hear, not a card the user waved away.
            crate::parked::deliver(&id, &resp, false, crate::plan_approval::write_response)
        }
        "a2ui-render" => {
            let action_context: std::collections::BTreeMap<String, String> = payload
                .get("actionContext")
                .cloned()
                .map(serde_json::from_value)
                .transpose()
                .map_err(|e| format!("bad actionContext: {e}"))?
                .unwrap_or_default();
            let cancelled = payload
                .get("cancelled")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let resp = crate::mcp_a2ui_ipc::A2uiRenderResponse {
                id: id.clone(),
                action_name: str_field("actionName"),
                action_context,
                cancelled,
            };
            crate::parked::deliver(&id, &resp, cancelled, crate::mcp_a2ui_ipc::write_response)
        }
        "permission-prompt" => {
            let allow = payload
                .get("allow")
                .and_then(Value::as_bool)
                .ok_or("missing allow")?;
            // `alwaysAllow` only upgrades an allow; the grant itself is
            // persisted by the `fleet mcp` gate that reads this response.
            let always = payload
                .get("alwaysAllow")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let server = payload
                .get("alwaysAllowServer")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            crate::permission_prompt_ipc::write_response(
                &crate::permission_prompt_ipc::PermissionPromptResponse {
                    id,
                    decision: if allow && always {
                        crate::permission_prompt_ipc::PermissionPromptDecision::AlwaysAllow
                    } else if allow {
                        crate::permission_prompt_ipc::PermissionPromptDecision::Allow
                    } else {
                        crate::permission_prompt_ipc::PermissionPromptDecision::Deny
                    },
                    always_allow_server: allow && always && server,
                    reason: str_field("reason"),
                },
            )
        }
        other => Err(format!("unknown decision kind: {other}")),
    }
}

/// Serve a data request from a mobile client. Always returns a `reply`
/// payload carrying the same `req_id` so the client can match it up.
fn handle_request(payload: &Value) -> Value {
    let req_id = payload.get("req_id").cloned().unwrap_or(Value::Null);
    let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
    let params = payload.get("params").cloned().unwrap_or(Value::Null);
    match serve_request(method, &params) {
        Ok(data) => json!({ "event": "reply", "req_id": req_id, "ok": true, "data": data }),
        Err(e) => json!({ "event": "reply", "req_id": req_id, "ok": false, "error": e }),
    }
}

/// How long the workspace access envelope is reused. It is a boundary list, not
/// something the user reads, and it only ever widens when a new session starts,
/// so a few seconds of staleness is invisible — while collapsing the six gated
/// methods' repeated builds is not.
const KNOWN_WORKSPACES_CACHE_TTL: Duration = Duration::from_secs(10);

/// Workspace paths of every session the backend knows about — the access
/// envelope the git/repo entry points validate against (same list the
/// `/git_status` HTTP endpoint builds).
///
/// A projection of the session list, so it reads the host's warm copy like
/// every other projection does ([`current_sessions`]). It used to call
/// `build_sources().scan_sessions()` unconditionally, and six phone methods
/// (`browse_dir`, `create_dir`, `repo_list`, `repo_detail`, `repo_push`,
/// `repo_pull`) each paid a full walk of every transcript on disk — tens of
/// seconds on a host with a few thousand of them, well past the phone's 15s
/// request timeout, so the repository page simply spun until it gave up. The
/// memo on top bounds the remaining cost for a headless host that has no
/// provider registered and still falls back to a scan: one walk per window
/// shared by all six, not one per call.
fn known_workspaces() -> Vec<String> {
    cached_by_key("known_workspaces", KNOWN_WORKSPACES_CACHE_TTL, || {
        Ok(json!(build_known_workspaces()))
    })
    .ok()
    .and_then(|v| serde_json::from_value::<Vec<String>>(v).ok())
    .unwrap_or_default()
}

/// The envelope itself, ahead of [`known_workspaces`]'s memo.
///
/// Sessions are only half the set. A repo cloned from the repository page, or a
/// directory the user added by hand, has no sessions by construction — so
/// without [`crate::file_explorer::browsable_workspaces`] unioning in the
/// server-side record of those, the phone answered "workspace is not a known
/// session workspace" for a directory the desktop browses fine. The desktop's
/// own `LocalBackend::known_workspaces` has always gone through it; this side
/// was the odd one out.
fn build_known_workspaces() -> Vec<String> {
    let paths: Vec<String> = current_sessions()
        .into_iter()
        .map(|s| s.workspace_path)
        .collect();
    // Sorts and dedups for us.
    crate::file_explorer::browsable_workspaces(&paths)
}

/// The phone's whole data surface, as one method-name → handler table.
///
/// Public because the relay WebSocket is no longer the only way in: the browser
/// build served by `fleet webui` reaches the same methods over `POST
/// /mobile_rpc` ([`crate::routes::MOBILE_RPC`]), same-origin, with no relay
/// connection at all. Every handler below is plain core logic against this
/// host's files — none of them read the relay's connection state — so the two
/// callers get identical answers and neither drags a dependency on the other.
pub fn serve_request(method: &str, params: &Value) -> Result<Value, String> {
    match method {
        // ── Read methods ─────────────────────────────────────────────────
        "pending_snapshot" => serve_pending_snapshot(params),
        "task_plans" => serve_task_plans(params),
        "plan_forest" => serve_plan_forest(params),
        "session_decisions" => serve_session_decisions(params),
        "decision_asset" => serve_decision_asset(params),
        "session_images" => serve_session_images(params),
        "session_image" => serve_session_image(params),
        "transcript_image" => serve_transcript_image(params),
        "tail" => serve_tail(params),
        "tail_delta" => serve_tail_delta(params),
        "tool_detail" => serve_tool_detail(params),
        "live_thinking" => serve_live_thinking(params),
        "handoff_chain" => serve_handoff_chain(params),
        "workflow_trees" => serve_workflow_trees(params),
        "token_breakdown" => serve_token_breakdown(params),
        "today_usage" => serve_today_usage(params),
        "today_usage_breakdown" => serve_today_usage_breakdown(params),
        "usage_range_breakdown" => serve_usage_range_breakdown(params),
        "account_usage" => serve_account_usage(params),
        "usage_history" => serve_usage_history(params),
        "codex_usage_history" => serve_codex_usage_history(params),
        "skill_history" => serve_skill_history(params),
        "session_notes" => serve_session_notes(params),
        "session_note" => serve_session_note(params),
        "session_notes_search" => serve_session_notes_search(params),
        "session_explain" => serve_session_explain(params),
        "session_explain_list" => serve_session_explain_list(params),
        "session_explain_dismiss" => serve_session_explain_dismiss(params),
        "guard_analyze" => serve_guard_analyze(params),
        "session_search" => serve_session_search(params),
        "wiki_list" => serve_wiki_list(params),
        "wiki_file" => serve_wiki_file(params),
        "wiki_search" => serve_wiki_search(params),
        "daily_attention" => serve_daily_attention(params),
        "wiki_export" => serve_wiki_export(params),
        "artifact_list" => serve_artifact_list(params),
        "artifact_folders" => serve_artifact_folders(params),
        "artifact_blob" => serve_artifact_blob(params),
        "library_tree" => serve_library_tree(params),
        "library_folder_items" => serve_library_folder_items(params),
        "library_task_items" => serve_library_task_items(params),
        "library_thumb" => serve_library_thumb(params),
        "wiki_doc" => serve_wiki_doc(params),
        "artifact_get" => serve_artifact_get(params),
        "artifact_shares" => serve_artifact_shares(params),
        "artifact_share_create" => serve_artifact_share_create(params),
        "artifact_share_revoke" => serve_artifact_share_revoke(params),
        "library_search" => serve_library_search(params),
        "library_ingest_batches" => serve_library_ingest_batches(params),
        "library_ingest_batch" => serve_library_ingest_batch(params),
        "chat_workspace" => serve_chat_workspace(params),
        "sources_config" => serve_sources_config(params),
        "resume_settings" => serve_resume_settings(params),
        "codex_profiles" => serve_codex_profiles(params),
        "dsh_models" => serve_dsh_models(params),
        "model_catalog" => serve_model_catalog(params),
        "dsh_token_breakdown" => serve_dsh_token_breakdown(params),
        "dsh_session_cost" => serve_dsh_session_cost(params),
        "browse_dir" => serve_browse_dir(params),
        // ── Write methods ────────────────────────────────────────────────
        "create_dir" => serve_create_dir(params),
        // Idempotent by itself: the managed file is keyed by lesson content.
        "adopt_lesson" => serve_adopt_lesson(params),
        "spawn_session" => serve_spawn_session(params),
        // Both carry the user's typed text and both have a process-spawning
        // side effect, so a lost reply must not turn into a second turn.
        "resume_session" => idempotent_write(method, params, || serve_resume_session(params)),
        "enqueue_message" => idempotent_write(method, params, || serve_enqueue_message(params)),
        "cancel_pending_message" => serve_cancel_pending_message(params),
        "interrupt" => serve_interrupt(params),
        "stop" => serve_stop(params),
        "session_mark" => serve_session_mark(params),
        "accept_tasks" => serve_accept_tasks(params),
        "task_profile_get" => serve_task_profile_get(params),
        "task_profile_set" => serve_task_profile_set(params),
        "reopen_tasks" => serve_reopen_tasks(params),
        "subtasks_recovery" => serve_subtasks_recovery(params),
        // Wakes sessions; a resend of a lost reply replays the first per-id
        // outcomes instead of showing every id as refused (now Running).
        "subtasks_resume" => idempotent_write(method, params, || serve_subtasks_resume(params)),
        "set_resume_settings" => serve_set_resume_settings(params),
        // Forks a session and spends money; a lost reply must not fork twice.
        "session_explain_ask" => {
            idempotent_write(method, params, || serve_session_explain_ask(params))
        }
        "upload_attachment" => serve_upload_attachment(params),
        // 资料 writes. Folder edits and moves land the same way twice; the
        // rest would not (a second batch, an undo of an undone item), so a
        // resend of a lost reply replays the first answer.
        "library_folder_create" => serve_library_folder_create(params),
        "library_folder_accept" => serve_library_folder_accept(params),
        "library_folder_rename" => {
            idempotent_write(method, params, || serve_library_folder_rename(params))
        }
        "library_folder_delete" => {
            idempotent_write(method, params, || serve_library_folder_delete(params))
        }
        "library_move" => serve_library_move(params),
        "library_ingest_create" => {
            idempotent_write(method, params, || serve_library_ingest_create(params))
        }
        // A resent piece is recognised by its offset (see library_arms); the
        // key covers the last piece, whose part file is gone once filed.
        "library_ingest_chunk" => {
            idempotent_write(method, params, || serve_library_ingest_chunk(params))
        }
        "library_ingest_start" => {
            idempotent_write(method, params, || serve_library_ingest_start(params))
        }
        "library_ingest_undo" => {
            idempotent_write(method, params, || serve_library_ingest_undo(params))
        }
        "library_ingest_move" => serve_library_ingest_move(params),
        "library_ingest_dismiss" => {
            idempotent_write(method, params, || serve_library_ingest_dismiss(params))
        }
        "decision_answer" => serve_decision_answer(params),
        "attachments_exist" => serve_attachments_exist(params),
        "user_attachment" => serve_user_attachment(params),
        // ── Repository (warehouse) surface ────────────────────────────────────
        "repo_list" => serve_repo_list(params),
        "repo_detail" => serve_repo_detail(params),
        "repo_push" => serve_repo_push(params),
        "repo_pull" => serve_repo_pull(params),
        // ── Terminal surface ──────────────────────────────────────────────────────
        // Asked first, at connect: the whole surface below is off unless this
        // host was started with FLEET_TERMINAL, and the phone hides its terminal
        // entries rather than opening a panel whose first spawn is refused.
        "host_features" => serve_host_features(params),
        "host_identity" => serve_host_identity(params),
        "procs" => serve_procs(params),
        "proc_run" => serve_proc_run(params),
        "proc_output" => serve_proc_output(params),
        "proc_get" => serve_proc_get(params),
        "proc_input" => serve_proc_input(params),
        "proc_resize" => serve_proc_resize(params),
        "proc_kill" => serve_proc_kill(params),
        "proc_clear" => serve_proc_clear(params),
        // ── Resource queue (resource_queue) ──────────────────────────────────
        // View + reorder + cancel. Writes re-run on every agent in the channel,
        // which is harmless: a move to the same place is a no-op and a second
        // cancel of the same id fails with "not queued" instead of panicking.
        "resource_list" => serve_resource_list(params),
        "resource_move" => serve_resource_move(params),
        "resource_cancel" => serve_resource_cancel(params),
        "resource_lease_release" => serve_resource_lease_release(params),
        "resource_history" => serve_resource_history(params),
        // ── HTTP tunnel ─────────────────────────────────────────────────────
        // The desktop web bundle's fetches, replayed against this host's own
        // `fleet serve` routes behind a whitelist — see relay_http.
        "http" => crate::relay_http::serve_http(params),
        // Lease for the live events that tab renders from (relay_events).
        "desktop_events" => crate::relay_events::serve_subscribe(params),
        other => Err(format!("unknown method: {other}")),
    }
}

// ── Per-method handlers ──────────────────────────────────────────────────
// Each `serve_<name>` holds the verbatim body of its former `match` arm in
// `serve_request` above; the match is now just a method-literal → handler
// table. Handlers that ignore the request body take `_params`.

/// Who answered a request — stamped onto every `pending_snapshot` reply.
///
/// The relay hands each client frame to **every** agent in the channel
/// (`Channel.agents` is a map, `Delivery::Delivered(n)`), and the phone keeps
/// whichever reply arrives first. So a second agent process — a `fleet serve`
/// started with a redirected `FLEET_HOME`, a stray build, a probe on another
/// box — can win the race and answer out of a filesystem that holds none of
/// this machine's pending cards. Observed 2026-08-21: six such joins inside
/// half an hour, each ~20s, each able to blank the phone's card list because
/// the snapshot is authoritative there.
///
/// `home` is the field that identifies the impostor: it is the `~/.fleet`
/// parent this process actually reads, so a reply from a temp-home serve is
/// self-evident. The client only ever compares the whole string for equality
/// and shows it for diagnosis — nothing parses it.
fn agent_fingerprint() -> Value {
    let host = sysinfo::System::host_name().unwrap_or_else(|| "?".into());
    let home = crate::session::real_home_dir()
        .map(|h| h.display().to_string())
        .unwrap_or_else(|| "?".into());
    json!({
        "host": host,
        "pid": std::process::id(),
        "home": home,
        "ver": env!("CARGO_PKG_VERSION"),
    })
}

// Same aggregation as `LocalBackend::list_pending_decisions`, minus
// the session-cache display enrichment — the mobile client resolves
// workspace/title labels from its own `sessions` snapshot.
fn serve_pending_snapshot(_params: &Value) -> Result<Value, String> {
    // Parked cards are pending too — they just live in the parked store
    // rather than the channel's request dir. The phone's snapshot is
    // authoritative (it *replaces* the client's card list), so omitting
    // them here would make a timed-out card vanish from the phone on the
    // very next reconcile — the disappearance this whole mechanism exists
    // to prevent, just on the other screen.
    let read_all = |ids: Vec<String>,
                    read: &dyn Fn(&str) -> Option<Value>,
                    kind: crate::parked::ParkedKind|
     -> Vec<Value> {
        ids.iter()
            .filter_map(|id| read(id))
            .chain(crate::parked::list_requests::<Value>(kind))
            .collect()
    };
    // Guard and permission prompts are never parked (their timeout is a
    // deny, not a pause), so they keep the plain live-only listing.
    let read_live = |ids: Vec<String>, read: &dyn Fn(&str) -> Option<Value>| -> Vec<Value> {
        ids.iter().filter_map(|id| read(id)).collect()
    };
    Ok(json!({
        "agent": agent_fingerprint(),
        "guard": read_live(crate::guard::list_pending_requests(), &|id| {
            crate::guard::read_request(id).and_then(|r| serde_json::to_value(r).ok())
        }),
        "elicitation": read_all(
            crate::elicitation::list_pending_requests(),
            &|id| {
                crate::elicitation::read_request(id).and_then(|r| serde_json::to_value(r).ok())
            },
            crate::parked::ParkedKind::Elicitation,
        ),
        "fleetAsk": read_all(
            crate::mcp_ipc::list_pending_requests(),
            &|id| crate::mcp_ipc::read_request(id).and_then(|r| serde_json::to_value(r).ok()),
            crate::parked::ParkedKind::FleetAsk,
        ),
        "planApproval": read_all(
            crate::plan_approval::list_pending_requests(),
            &|id| {
                crate::plan_approval::read_request(id).and_then(|r| serde_json::to_value(r).ok())
            },
            crate::parked::ParkedKind::PlanApproval,
        ),
        "permissionPrompt": read_live(
            crate::permission_prompt_ipc::list_pending_requests(),
            &|id| {
                crate::permission_prompt_ipc::read_request(id)
                    .and_then(|r| serde_json::to_value(r).ok())
            },
        ),
        "a2uiRender": read_all(
            crate::mcp_a2ui_ipc::list_pending_requests(),
            &|id| {
                crate::mcp_a2ui_ipc::read_request(id).and_then(|r| serde_json::to_value(r).ok())
            },
            crate::parked::ParkedKind::A2uiRender,
        ),
    }))
}

fn serve_task_plans(params: &Value) -> Result<Value, String> {
    let workspace = params
        .get("workspacePath")
        .and_then(Value::as_str)
        .ok_or("missing workspacePath")?;
    let session_id = params.get("sessionId").and_then(Value::as_str);
    let plans =
        crate::prd_tasks::list_workspace_task_plans(std::path::Path::new(workspace), session_id);
    serde_json::to_value(plans).map_err(|e| e.to_string())
}

/// The whole repo's plan forest — the same join the desktop plan tree renders,
/// which `task_plans` cannot express: it returns a flat per-session list with
/// no `parent` links, no relay chains and no done/total counters.
fn serve_plan_forest(params: &Value) -> Result<Value, String> {
    let workspace = params
        .get("workspacePath")
        .and_then(Value::as_str)
        .ok_or("missing workspacePath")?;
    // Same chain scoping the `/plan_forest` HTTP route uses: only this
    // workspace's relays get folded onto its plans.
    let chains = crate::handoff::list_chains_for_workspace(workspace);
    let forest = crate::plan_forest::build(std::path::Path::new(workspace), chains);
    serde_json::to_value(forest).map_err(|e| e.to_string())
}

fn serve_session_decisions(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    let jsonl = params
        .get("jsonlPath")
        .and_then(Value::as_str)
        .map(std::path::Path::new);
    let records = crate::decision_history::list_session_records_with_jsonl(session_id, jsonl);
    serde_json::to_value(records).map_err(|e| e.to_string())
}

fn serve_session_notes(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    let files = crate::session_notes::list(session_id, None)?;
    serde_json::to_value(files).map_err(|e| e.to_string())
}

/// `sessionId` is the note's **owner** as listed by `session_notes`, not the
/// session being viewed — see `session_notes::read_owned`.
fn serve_session_note(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let text = crate::session_notes::read_owned(session_id, path)?;
    Ok(Value::String(text))
}

fn serve_session_notes_search(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    let query = params
        .get("query")
        .and_then(Value::as_str)
        .ok_or("missing query")?;
    let matches = crate::session_notes::search(
        session_id,
        query,
        None,
        crate::session_notes::SEARCH_MAX_FILES,
        crate::session_notes::SEARCH_MAX_MATCHES_PER_FILE,
    )?;
    serde_json::to_value(matches).map_err(|e| e.to_string())
}

/// `session_explain_ask` — accept a side question about a session; returns the
/// `running` record. Params are an `ExplainRequest` (camelCase) plus the
/// optional `idempotencyKey` the write wrapper consumes.
fn serve_session_explain_ask(params: &Value) -> Result<Value, String> {
    let req: crate::session_explain::ExplainRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad session_explain_ask params: {e}"))?;
    let rec = crate::session_explain::ask(req)?;
    serde_json::to_value(rec).map_err(|e| e.to_string())
}

/// `session_explain {sessionId, id}` — one record as it stands; polled until
/// its status leaves `running`.
fn serve_session_explain(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?;
    let rec = crate::session_explain::get(session_id, id).ok_or("no such explanation")?;
    serde_json::to_value(rec).map_err(|e| e.to_string())
}

/// `session_explain_list {sessionId}` — every record of the session, oldest first.
fn serve_session_explain_list(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    serde_json::to_value(crate::session_explain::list(session_id)).map_err(|e| e.to_string())
}

/// `session_explain_dismiss {sessionId, id, dismissed}` — hide one side question
/// from the rail, or hand it back. Writes a sidecar, not the record, so it
/// cannot be clobbered by a worker still streaming the answer.
fn serve_session_explain_dismiss(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?;
    let dismissed = params
        .get("dismissed")
        .and_then(Value::as_bool)
        .ok_or("missing dismissed")?;
    crate::session_explain::set_dismissed(session_id, id, dismissed)?;
    Ok(json!({ "ok": true }))
}

fn serve_decision_asset(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?;
    let qidx = params
        .get("qidx")
        .and_then(Value::as_str)
        .ok_or("missing qidx")?;
    let rel = params
        .get("rel")
        .and_then(Value::as_str)
        .ok_or("missing rel")?;
    let asset = crate::mcp_ipc::read_decision_asset(id, qidx, rel)?;
    // Every image is squeezed toward the target size so the WS frame stays
    // small enough to cross the relay, regardless of the source size.
    let (bytes, mime) = downscale_decision_asset(asset.bytes, &asset.mime);
    // Defensive ceiling: a target-squeezed JPEG is far under this, so this only
    // trips on a pathological asset we could neither decode nor shrink.
    const MAX_ASSET_BYTES: usize = 12 * 1024 * 1024;
    if bytes.len() > MAX_ASSET_BYTES {
        return Err(format!("asset too large: {} bytes", bytes.len()));
    }
    Ok(json!({
        "mime": mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

/// Generated images belonging to one handle — the phone's equivalent of the
/// desktop's `fleet-genimage://` thumbnail strip and of `fleet serve`'s
/// `/session_images`.
///
/// Returns bare filenames rather than absolute paths: the phone cannot open a
/// path on this machine, and it only ever needs the name to hand back to
/// `session_image`.
fn serve_session_images(params: &Value) -> Result<Value, String> {
    let session = params
        .get("session")
        .and_then(Value::as_str)
        .ok_or("missing session")?;
    let images: Vec<Value> = crate::codex_image::list_thread_images(session)
        .into_iter()
        .filter_map(|img| {
            let name = std::path::Path::new(&img.path)
                .file_name()
                .and_then(|n| n.to_str())?
                .to_string();
            Some(json!({ "name": name, "bytes": img.bytes }))
        })
        .collect();
    Ok(json!({ "images": images }))
}

/// Bytes of one generated image, downscaled and base64'd for the WS frame.
///
/// Reuses the decision-asset squeeze rather than sending the original: a 4K
/// `max`-quality render is tens of megabytes, which the relay will not carry
/// and a phone would not want over mobile data. Traversal and extension gating
/// live in `read_thread_image`, not here.
fn serve_session_image(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let session = params
        .get("session")
        .and_then(Value::as_str)
        .ok_or("missing session")?;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or("missing name")?;
    let image = crate::codex_image::read_thread_image(session, name)?;
    let (bytes, mime) = downscale_decision_asset(image.bytes, &image.mime);
    if bytes.len() > DECISION_ASSET_HARD_CAP_BYTES {
        return Err(format!("image too large: {} bytes", bytes.len()));
    }
    Ok(json!({
        "mime": mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

/// Budget for the lightbox's on-demand full view of a transcript image. Far
/// above the decision-asset budget (50 KB reads soft once pinch-zoomed on a
/// phone screen) but still a single relay frame; only fetched on tap.
const LIGHTBOX_IMAGE_TARGET_BYTES: usize = 400 * 1024;
const LIGHTBOX_IMAGE_HARD_CAP_BYTES: usize = 800 * 1024;
const LIGHTBOX_IMAGE_MIN_DIM: u32 = 1024;

/// Raw bytes of one image block, whichever way it carries them: inline base64
/// or a user-attachment store path (same store guard as the thumbnail path).
fn image_block_bytes(block: &Value) -> Option<(String, Vec<u8>)> {
    use base64::Engine as _;
    if let Some((media_type, data)) = base64_image_source(block) {
        let bytes = base64::engine::general_purpose::STANDARD.decode(data).ok()?;
        return Some((media_type.to_string(), bytes));
    }
    let source = block.get("source")?;
    if source.get("type").and_then(Value::as_str) != Some("path") {
        return None;
    }
    let file = std::path::Path::new(source.get("path")?.as_str()?);
    if !crate::user_attachments::exists_in_store(file) {
        return None;
    }
    let media_type = source
        .get("media_type")
        .and_then(Value::as_str)
        .unwrap_or("image/png");
    Some((media_type.to_string(), std::fs::read(file).ok()?))
}

/// Locate the image block behind one tail thumbnail. Two addressing modes,
/// mirroring the two places the tail ships thumbs:
/// - `tool_use_id` + `index`: the `index`-th entry of that tool_result's
///   `_thumbs` — counted over the same thumbnail-able images `slim_tail_block`
///   kept, so a skipped undecodable image cannot shift the index.
/// - `uuid` + `block`: a top-level `image` block (`_thumb`) at that content
///   index of the record with that uuid.
fn find_transcript_image_block(messages: &[Value], params: &Value) -> Option<Value> {
    let blocks_of = |msg: &Value| -> Option<Vec<Value>> {
        msg.get("message")?.get("content")?.as_array().cloned()
    };
    if let Some(tool_use_id) = params.get("tool_use_id").and_then(Value::as_str) {
        let index = params.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
        for msg in messages {
            for block in blocks_of(msg).unwrap_or_default() {
                if block.get("type").and_then(Value::as_str) != Some("tool_result")
                    || block.get("tool_use_id").and_then(Value::as_str) != Some(tool_use_id)
                {
                    continue;
                }
                return block
                    .get("content")
                    .and_then(Value::as_array)?
                    .iter()
                    .filter(|b| b.get("type").and_then(Value::as_str) == Some("image"))
                    .filter(|b| tail_thumb_of_image_block(b).is_some())
                    .nth(index)
                    .cloned();
            }
        }
        return None;
    }
    let uuid = params.get("uuid").and_then(Value::as_str)?;
    let index = params.get("block").and_then(Value::as_u64)? as usize;
    let msg = messages
        .iter()
        .find(|m| m.get("uuid").and_then(Value::as_str) == Some(uuid))?;
    let block = blocks_of(msg)?.into_iter().nth(index)?;
    (block.get("type").and_then(Value::as_str) == Some("image")).then_some(block)
}

/// Full-resolution bytes for a transcript thumbnail the phone tapped open. The
/// tail only ships ~256 px thumbs; this re-reads the transcript and returns the
/// original, re-encoded only when it exceeds the lightbox budget (an original
/// already under it goes back untouched, keeping PNG transparency).
fn serve_transcript_image(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let sources = crate::agent_source::build_sources();
    let source = crate::agent_source::find_source_for_path(&sources, path)
        .ok_or_else(|| format!("no agent source for path: {path}"))?;
    let messages = source.get_messages(path)?;
    let block = find_transcript_image_block(&messages, params).ok_or("image not found")?;
    let (media_type, bytes) = image_block_bytes(&block).ok_or("image bytes unavailable")?;
    let (bytes, mime) = if bytes.len() <= LIGHTBOX_IMAGE_TARGET_BYTES {
        (bytes, media_type)
    } else {
        downscale_image(
            bytes,
            &media_type,
            LIGHTBOX_IMAGE_TARGET_BYTES,
            LIGHTBOX_IMAGE_HARD_CAP_BYTES,
            LIGHTBOX_IMAGE_MIN_DIM,
        )
    };
    if bytes.len() > LIGHTBOX_IMAGE_HARD_CAP_BYTES {
        return Err(format!("image too large: {} bytes", bytes.len()));
    }
    Ok(json!({
        "mime": mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

// Last `n` transcript messages — the mobile SessionDetail polls this
// (same model as the desktop HistoryView tab; no watcher push).
/// Log a `tail` this slow with its per-stage breakdown. Replaying every session
/// on one machine put the whole handler under 1.7s, so anything above this is
/// already unexplained by the work itself and worth a line; below it the method
/// fires often enough (thousands a day) that logging every call is just noise.
const TAIL_DETAIL_LOG_MS: u128 = 1_000;

fn serve_tail(params: &Value) -> Result<Value, String> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let n = params.get("n").and_then(Value::as_u64).unwrap_or(200) as usize;

    // Staged so a slow reply names its own culprit. `[relay-timing]` says the
    // handler took N seconds; without this it can't say whether that was source
    // discovery, the disk/RPC read, or the slim+thumbnail pass — and `path`/`n`
    // are what make the case reproducible offline afterwards.
    let t0 = std::time::Instant::now();
    let sources = crate::agent_source::build_sources();
    let source = crate::agent_source::find_source_for_path(&sources, path)
        .ok_or_else(|| format!("no agent source for path: {path}"))?;
    let find_ms = t0.elapsed().as_millis();

    let t1 = std::time::Instant::now();
    let msgs = source.get_messages_tail(path, n)?;
    let read_ms = t1.elapsed().as_millis();
    let rows = msgs.len();

    let t2 = std::time::Instant::now();
    let slim = slim_tail_messages(msgs);
    let slim_ms = t2.elapsed().as_millis();

    if t0.elapsed().as_millis() >= TAIL_DETAIL_LOG_MS {
        crate::log_debug(&format!(
            "[tail-detail] find_ms={find_ms} read_ms={read_ms} slim_ms={slim_ms} \
             rows={rows} n={n} path={path}"
        ));
    }
    Ok(Value::Array(slim))
}

// Incremental tail (mirrors the `/tail` endpoint): the client polls with
// its last `newOffset` and receives only what changed since. The cursor is
// source-defined — a byte offset for file-backed transcripts, a change
// fingerprint for sources without a file (agy, dsh). Omitting `offset`
// returns the current cursor with no body — "start following from here".
fn serve_tail_delta(params: &Value) -> Result<Value, String> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let sources = crate::agent_source::build_sources();
    let source = crate::agent_source::find_source_for_path(&sources, path)
        .ok_or_else(|| format!("no agent source for path: {path}"))?;
    tail_delta_from(source, path, params)
}

fn tail_delta_from(
    source: &dyn crate::agent_source::AgentSource,
    path: &str,
    params: &Value,
) -> Result<Value, String> {
    let offset = params.get("offset").and_then(Value::as_u64);
    let Some(offset) = offset else {
        // Bootstrap: locate the current end so the client follows from here.
        // The source picks the cursor — a byte size for file-backed sources, a
        // change fingerprint for those with no file (agy, dsh) — so a session
        // with no transcript file no longer fails here.
        return Ok(json!({ "lines": [], "newOffset": source.tail_cursor(path)? }));
    };
    // Source-aware incremental follow: Claude gets the byte-offset raw tail
    // (each jsonl line is a self-contained message); Codex re-normalizes the
    // trailing window (its rollout is folded — a raw byte slice renders as
    // nothing), returning messages the client dedups by their stable `uuid`.
    let (lines, new_offset) = source.tail_incremental(path, offset)?;
    Ok(json!({ "lines": slim_tail_messages(lines), "newOffset": new_offset }))
}

/// Screenshots surfaced in one `tool_detail` reply are capped so a
/// screenshot-heavy result can't stack megabytes into a single frame; each is
/// re-encoded at the decision-asset budget (≤100 KB guaranteed).
const TOOL_DETAIL_MAX_IMAGES: usize = 6;

/// On-demand expansion for one tool call — the mobile counterpart of the
/// desktop's `get_tool_result_full`. The skeleton stream ships only summaries
/// and digests (see `slim_tail_messages`); when the reader taps a tool chip
/// open, this returns the full `tool_use.input`, the `tool_result` content and
/// the structured `toolUseResult` for that `tool_use_id`.
///
/// Large string leaves are truncated to transport previews unless `full` is
/// set (`truncated: true` marks a reply the client can re-request with
/// `full`), mirroring the desktop's two-stage expand. Embedded screenshots are
/// never shipped raw: they are pulled out of `content` into an `images` list
/// re-encoded at the decision-asset budget, `full` or not.
///
/// Reads the transcript where the relay host runs, like `serve_tail` — no
/// Backend-trait hop is involved on the mobile path.
fn serve_tool_detail(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;

    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let tool_use_id = params
        .get("tool_use_id")
        .and_then(Value::as_str)
        .ok_or("missing tool_use_id")?;
    let full = params.get("full").and_then(Value::as_bool).unwrap_or(false);

    let mut detail = crate::message_trim::extract_full_tool_result_at(path, tool_use_id)?;
    let obj = detail
        .as_object_mut()
        .expect("extract_full_tool_result returns an object");

    // Pull screenshots out of the result content before any truncation: a
    // base64 leaf would otherwise be cut into a useless 1 KB preview. The raw
    // source is stripped from the block either way.
    let mut images: Vec<Value> = Vec::new();
    if let Some(blocks) = obj.get_mut("content").and_then(Value::as_array_mut) {
        for block in blocks.iter_mut() {
            if block.get("type").and_then(Value::as_str) != Some("image") {
                continue;
            }
            let source_pair = base64_image_source(block)
                .map(|(media_type, data)| (media_type.to_string(), data.to_string()));
            if let Some((media_type, data)) = source_pair {
                if images.len() < TOOL_DETAIL_MAX_IMAGES {
                    if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data) {
                        let (out, mime) = downscale_image(
                            bytes,
                            &media_type,
                            DECISION_ASSET_TARGET_BYTES,
                            DECISION_ASSET_HARD_CAP_BYTES,
                            DECISION_ASSET_MIN_DIM,
                        );
                        if out.len() <= DECISION_ASSET_HARD_CAP_BYTES {
                            images.push(json!({
                                "media_type": mime,
                                "data": base64::engine::general_purpose::STANDARD.encode(out),
                            }));
                        }
                    }
                }
            }
            if let Some(b) = block.as_object_mut() {
                b.remove("source");
            }
        }
    }
    if !images.is_empty() {
        obj.insert("images".into(), Value::Array(images));
    }

    if !full {
        let mut truncated = false;
        for key in ["content", "toolUseResult", "input"] {
            if let Some(v) = obj.get_mut(key) {
                truncated |= crate::message_trim::truncate_value_for_transport(v);
            }
        }
        if truncated {
            obj.insert("truncated".into(), true.into());
        }
    }
    Ok(detail)
}

// Serializes to `null` when there's no live sidecar for this session.
fn serve_live_thinking(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    serde_json::to_value(crate::live_thinking::read_live_thinking(session_id))
        .map_err(|e| e.to_string())
}

// `null` when the session isn't on any relay chain.
fn serve_handoff_chain(params: &Value) -> Result<Value, String> {
    let session_id = params
        .get("sessionId")
        .and_then(Value::as_str)
        .ok_or("missing sessionId")?;
    serde_json::to_value(crate::handoff::chain_containing(session_id)).map_err(|e| e.to_string())
}

fn serve_workflow_trees(params: &Value) -> Result<Value, String> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let trees = crate::workflow::discover_workflow_trees(std::path::Path::new(path));
    serde_json::to_value(trees).map_err(|e| e.to_string())
}

fn serve_token_breakdown(params: &Value) -> Result<Value, String> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let project_root = params.get("projectRoot").and_then(Value::as_str);
    let breakdown = crate::token_analysis::aggregate_task(
        std::path::Path::new(path),
        project_root.map(std::path::Path::new),
    )?;
    serde_json::to_value(breakdown).map_err(|e| e.to_string())
}

// Today's cumulative token/cost counter for the mobile header (mirrors
// `LocalBackend::today_usage` / `/today_usage`).
fn serve_today_usage(_params: &Value) -> Result<Value, String> {
    // Rescanning every session on disk per poll is what made this the loop's most
    // expensive method by total time; the phone and the desktop both poll it, so
    // collapse overlapping calls onto one scan.
    cached_by_key("today_usage", TODAY_USAGE_CACHE_TTL, || {
        let usage = crate::today_usage::today_usage(&current_sessions());
        serde_json::to_value(usage).map_err(|e| e.to_string())
    })
}

/// The session list a read-only projection should work from: the host's warm
/// copy when it has one, otherwise a scan.
///
/// The scan is the fallback, not the norm. It walks every transcript of every
/// agent source, which measured 319–615ms per `today_usage` call on a host with
/// ~400 recent transcripts — while `pending_snapshot` on the same connection
/// answered in 0–1ms. The phone polls `today_usage` every 20s and
/// [`TODAY_USAGE_CACHE_TTL`] is 5s, so every poll used to pay that in full, and
/// the desktop's own badge poll paid it again. Both hosts already keep the list
/// warm (see [`SESSIONS_PROVIDER`]) — this makes the handler read it.
fn current_sessions() -> Vec<crate::session::SessionInfo> {
    if let Some(sessions) = provided_sessions() {
        return sessions;
    }
    let sources = crate::agent_source::build_sources();
    crate::session::scan_all_sources(&sources)
}

// Per-model receipt breakdown behind the header counter (mirrors
// `/today_usage_breakdown`).
fn serve_today_usage_breakdown(_params: &Value) -> Result<Value, String> {
    // Same projection, same list — see `current_sessions`. Uncached (unlike
    // `today_usage`) because this one is opened by hand, not polled.
    let breakdown = crate::today_usage::today_usage_breakdown(&current_sessions());
    serde_json::to_value(breakdown).map_err(|e| e.to_string())
}

// Range receipt with the per-workspace split, optionally narrowed to one
// workspace (mirrors `LocalBackend::usage_range_breakdown` /
// `/usage_range_breakdown`). Defaults to today when the window is omitted.
fn serve_usage_range_breakdown(params: &Value) -> Result<Value, String> {
    let now_ms = chrono::Local::now().timestamp_millis();
    let to_ms = params.get("toMs").and_then(Value::as_i64).unwrap_or(now_ms);
    let from_ms = params.get("fromMs").and_then(Value::as_i64).unwrap_or_else(|| {
        crate::today_usage::local_day_start_ms(now_ms)
    });
    let workspace = params
        .get("workspace")
        .and_then(Value::as_str)
        .filter(|w| !w.is_empty());
    let breakdown = crate::today_usage::usage_range_breakdown(
        &current_sessions(),
        from_ms,
        to_ms,
        workspace,
    );
    serde_json::to_value(breakdown).map_err(|e| e.to_string())
}

// Account + rate-limit usage for the mobile "Account & Usage" page: the Claude
// account/plan with its 5h/7d bars, plus a normalised bar set for every
// other available source. Runs on a plain thread rather than this ws
// blocking task because every fetch inside builds its own tokio runtime
// (`fetch_account_info_blocking` and friends) — see `account_usage_payload`.
fn serve_account_usage(_params: &Value) -> Result<Value, String> {
    std::thread::spawn(account_usage_payload)
        .join()
        .map_err(|_| "account/usage fetch panicked".to_string())
}

// Occupancy time series behind the mobile page's 24h chart. Pure disk
// read of the snapshots the background sampler persists — no network, so
// it stays on this thread (unlike `account_usage` above). Values are the
// 0–1 fraction; the window defaults to the last 24h.
fn serve_usage_history(params: &Value) -> Result<Value, String> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let from_ms = params
        .get("fromMs")
        .and_then(Value::as_i64)
        .unwrap_or(now_ms - 24 * 3_600_000);
    let to_ms = params.get("toMs").and_then(Value::as_i64).unwrap_or(now_ms);
    let raw = crate::account::load_usage_history(from_ms, to_ms);
    let points: Vec<Value> = downsample_history(&raw, HISTORY_BUCKET_MS)
        .iter()
        .map(|p| {
            json!({
                "ts": p.ts,
                "fiveHour": p.five_hour,
                "sevenDay": p.seven_day,
                "sevenDaySonnet": p.seven_day_sonnet,
            })
        })
        .collect();
    Ok(Value::Array(points))
}

// Codex occupancy time series — the codex parallel of `serve_usage_history`.
// Pure disk read of the snapshots `codex_source` persists on every usage fetch
// (`codex_usage_history::record_snapshot`), so it stays on this thread too. The
// points are already camelCase-`Serialize` with 0–100 percentages (no ×100 on
// the wire, unlike Claude's 0–1 fractions), so we serialize them verbatim; the
// mobile chart does the /100 normalization the same way the desktop chart reads
// them raw. Window defaults to the last 24h.
fn serve_codex_usage_history(params: &Value) -> Result<Value, String> {
    let now_ms = chrono::Utc::now().timestamp_millis();
    let from_ms = params
        .get("fromMs")
        .and_then(Value::as_i64)
        .unwrap_or(now_ms - 24 * 3_600_000);
    let to_ms = params.get("toMs").and_then(Value::as_i64).unwrap_or(now_ms);
    let points = crate::codex_usage_history::load_codex_usage_history(from_ms, to_ms);
    serde_json::to_value(points).map_err(|e| e.to_string())
}

// Main-session invocations plus subagent sidecars, sorted by timestamp
// (mirrors `LocalBackend::get_skill_history` / `/skill_history`).
fn serve_skill_history(params: &Value) -> Result<Value, String> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .ok_or("missing path")?;
    let sources = crate::agent_source::build_sources();
    let source = crate::agent_source::find_source_for_path(&sources, path)
        .ok_or_else(|| format!("no agent source for path: {path}"))?;
    use crate::skill_history;
    let main_msgs = source.get_messages(path)?;
    let mut out = skill_history::extract_from_messages(&main_msgs, false);
    for sub in skill_history::subagent_jsonl_paths(std::path::Path::new(path)) {
        let sub_str = sub.to_string_lossy().to_string();
        // Best-effort: a broken subagent file shouldn't lose the rest.
        let Ok(msgs) = source.get_messages(&sub_str) else {
            continue;
        };
        out.extend(skill_history::extract_from_messages(&msgs, true));
    }
    skill_history::sort_by_timestamp(&mut out);
    serde_json::to_value(out).map_err(|e| e.to_string())
}

// LLM risk analysis for a guard card (mirrors `/guard/analyze` and the
// desktop's `analyze_guard_command`). Synchronous up to 30s — fine, we
// run inside `spawn_blocking` so other frames keep flowing.
fn serve_guard_analyze(params: &Value) -> Result<Value, String> {
    let command = params
        .get("command")
        .and_then(Value::as_str)
        .ok_or("missing command")?;
    let context = params.get("context").and_then(Value::as_str).unwrap_or("");
    let lang = params.get("lang").and_then(Value::as_str).unwrap_or("zh");
    let risk_tags = crate::audit::classify_bash_command_pub(command)
        .map(|(_, tags)| tags)
        .unwrap_or_default();
    let prompt = crate::guard::build_analysis_prompt(command, &risk_tags, context, lang);
    let cfg = crate::llm_provider::shared_config();
    if cfg.provider == "none" {
        return Err("LLM provider is disabled".into());
    }
    let analysis = crate::llm_provider::complete_routed(
        &cfg,
        crate::llm_provider::ModelSlot::Fast,
        &prompt,
        Duration::from_secs(30),
        crate::llm_usage::SCENARIO_GUARD_COMMAND,
    )
    .ok_or("LLM analysis timed out or failed")?;
    Ok(json!({ "analysis": analysis }))
}

// Full-text search over the local session index — the mobile task list
// wires this to the same FTS the desktop launchpad uses (search_sessions
// Tauri command → SearchIndex::search). Returns SearchHit rows
// (sessionId / jsonlPath / snippet with <mark> markers / rank); the
// client resolves them against its own sessions snapshot by jsonlPath.
fn serve_session_search(params: &Value) -> Result<Value, String> {
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    let limit = params.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
    if query.trim().len() < 2 {
        return Ok(Value::Array(Vec::new()));
    }
    let index = crate::search_index::SearchIndex::open()?;
    index.index_deferred();
    let hits = index.search(query, limit)?;
    serde_json::to_value(hits).map_err(|e| e.to_string())
}

// Wiki knowledge base: every published doc, newest-updated first
// (mirrors the desktop's `list_wiki_docs` Tauri command).
/// Ceiling on a **whole-file** artifact fetch through the relay.
///
/// Matches `serve_wiki_file`'s per-file cap rather than `wiki_export`'s 64 MiB:
/// both are "one file in one frame", and 16 MiB of base64 is already ~21 MiB on
/// the wire. Images, PDFs and decks sit well under it; renders do not, which is
/// the intended split — for those the client asks by `offset` and reassembles,
/// a path this cap does not apply to (see `serve_artifact_blob`).
pub const MAX_ARTIFACT_FRAME_BYTES: u64 = 16 * 1024 * 1024;

// Every artifact's metadata. Small enough to send whole: the list carries no
// bytes, only the cards the phone renders (and `sizeBytes`, which is what lets
// the client decide *before* asking whether a blob is fetchable at all).
/// Active public share links, newest first — those containing artifact `id`
/// when given, every one otherwise. The
/// phone cannot derive the server's public origin from the relay, so each link
/// carries `url` only when the host has `FLEET_PUBLIC_BASE_URL`; otherwise the
/// client shows `path` with a hint.
fn serve_artifact_shares(params: &Value) -> Result<Value, String> {
    let id = params.get("id").and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    serde_json::to_value(crate::artifact_share::list(id)?).map_err(|e| e.to_string())
}

/// `{artifactIds, title?, expiry}` → the new link (`artifactId` alone is still
/// accepted). Same request type as the HTTP route, so a missing `expiry` is
/// refused here too rather than defaulted.
fn serve_artifact_share_create(params: &Value) -> Result<Value, String> {
    let req: crate::artifact_share::CreateShareReq = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad artifact_share_create params: {e}"))?;
    let link = crate::artifact_share::create(
        &req.ids(),
        req.title.as_deref(),
        req.expiry,
        crate::artifact_share::ShareCreator::ui(),
    )?;
    serde_json::to_value(link).map_err(|e| e.to_string())
}

fn serve_artifact_share_revoke(params: &Value) -> Result<Value, String> {
    let token = params
        .get("token")
        .and_then(|v| v.as_str())
        .ok_or("missing token")?;
    crate::artifact_share::revoke(token)?;
    Ok(serde_json::json!({}))
}

fn serve_artifact_list(_params: &Value) -> Result<Value, String> {
    serde_json::to_value(crate::artifacts::list()).map_err(|e| e.to_string())
}

/// The user's folders, so the phone can group by the same tree the desktop
/// shows — including a folder that is still empty, which no artifact reveals.
///
/// The legacy per-artifact folders. Filing on the phone goes through the
/// library's schema folders instead (`library_move`, see `library_arms`).
fn serve_artifact_folders(_params: &Value) -> Result<Value, String> {
    serde_json::to_value(crate::artifacts::list_folders()).map_err(|e| e.to_string())
}

/// One artifact's bytes, base64-framed — whole, or one byte range of it.
///
/// The relay has exactly one shape for bytes: a base64 payload inside one JSON
/// frame. Asking for a whole 300 MB render in one of those is not a thing a
/// phone (or the relay's 32 MiB message cap) survives, so the whole-file form
/// keeps its [`MAX_ARTIFACT_FRAME_BYTES`] gate — it is what previews use, and a
/// preview that cannot fit in memory is not a preview.
///
/// Passing `offset` switches to the ranged form, which is how download works:
/// the client walks the file a chunk at a time, each response bounded by
/// `artifacts::MAX_RANGE_CHUNK` regardless of what it asked for, and reassembles
/// on its side. No whole-file gate applies there — the size that matters is the
/// chunk's, and that one is bounded by construction. This mirrors the `Range`
/// header the `fleet serve` route has always honoured (`route_artifact_blob`);
/// the relay just spells the range in JSON because it has no headers.
///
/// The reply names `totalSize` and the served `offset`/`length` so the client
/// can drive the loop off the answer rather than off `artifact_list`'s
/// `sizeBytes`, which may be a version or a rewrite behind.
fn serve_artifact_blob(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?;
    // Optional `version`; absent means the current one. The phone browses
    // history read-only, so this is the whole of its version support.
    let version = params
        .get("version")
        .and_then(Value::as_str)
        .filter(|v| !v.is_empty());
    let artifact = crate::artifacts::get(id)?;
    let offset = params.get("offset").and_then(Value::as_u64);
    let range = offset.map(|start| {
        // `length` is a request, not a promise: the store clamps to
        // MAX_RANGE_CHUNK and to EOF, and the reply reports what it served.
        let want = params
            .get("length")
            .and_then(Value::as_u64)
            .unwrap_or(u64::MAX);
        (start, start.saturating_add(want.max(1)).saturating_sub(1))
    });

    if range.is_none() {
        // The size gate has to name the version actually being fetched: an old
        // version can be far bigger (or smaller) than what is current.
        let size = match version {
            Some(v) => artifact
                .versions
                .iter()
                .find(|entry| entry.id == v)
                .map(|entry| entry.size_bytes)
                .ok_or_else(|| format!("artifact '{id}' has no version '{v}'"))?,
            None => artifact.size_bytes,
        };
        if size > MAX_ARTIFACT_FRAME_BYTES {
            return Err(format!(
                "artifact is {size} bytes, over the {MAX_ARTIFACT_FRAME_BYTES}-byte relay limit \
                 for a whole-file fetch — request it by `offset` instead"
            ));
        }
    }

    let blob = crate::artifacts::read_version_bytes(id, version, range)?;
    let served = blob.bytes.len() as u64;
    Ok(json!({
        "filename": artifact.name,
        "mime": blob.mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(&blob.bytes),
        "offset": blob.range.map(|(start, _)| start).unwrap_or(0),
        "length": served,
        "totalSize": blob.total_size,
    }))
}

fn serve_wiki_list(_params: &Value) -> Result<Value, String> {
    serde_json::to_value(crate::wiki::list_docs()).map_err(|e| e.to_string())
}

// One file — entry or asset — from a wiki doc version, base64-framed so
// the mobile client can decode markdown/html text or blob-serve assets
// (imgs/css/js) referenced by an htmlDir doc. `version` defaults to the
// current one. The 16 MiB per-file cap keeps a single frame bounded even
// though a whole doc can reach 100 MiB.
fn serve_wiki_file(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let slug = params
        .get("slug")
        .and_then(Value::as_str)
        .ok_or("missing slug")?;
    let version = params
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("current");
    let relpath = params
        .get("relpath")
        .and_then(Value::as_str)
        .ok_or("missing relpath")?;
    let file = crate::wiki::get_file(slug, version, relpath)?;
    const MAX_WIKI_FILE_BYTES: usize = 16 * 1024 * 1024;
    if file.bytes.len() > MAX_WIKI_FILE_BYTES {
        return Err(format!("wiki file too large: {} bytes", file.bytes.len()));
    }
    Ok(json!({
        "mime": file.mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(&file.bytes),
    }))
}

// Full-text search over every published doc's metadata + entry body
// (mirrors the desktop's `search_wiki_docs`). Returns WikiSearchHit rows
// (slug / field=meta|content / snippet). The <2-char guard matches the
// session_search arm so a single keystroke doesn't scan every doc.
fn serve_wiki_search(params: &Value) -> Result<Value, String> {
    let query = params.get("query").and_then(Value::as_str).unwrap_or("");
    if query.trim().len() < 2 {
        return Ok(Value::Array(Vec::new()));
    }
    serde_json::to_value(crate::wiki::search_docs(query)).map_err(|e| e.to_string())
}

// The day's "needs your judgment" items (mirrors the desktop's
// `get_daily_attention`). `date` is `YYYY-MM-DD`; defaults to today.
fn serve_daily_attention(params: &Value) -> Result<Value, String> {
    let date = params
        .get("date")
        .and_then(Value::as_str)
        .map(str::to_string)
        .unwrap_or_else(|| chrono::Local::now().format("%Y-%m-%d").to_string());
    serde_json::to_value(crate::daily_report::attention_for_date(&date)).map_err(|e| e.to_string())
}

// Adopt a recurring lesson into the managed ~/.claude/fleet-lessons.md
// (mirrors the desktop's `append_lesson_to_claude_md`).
fn serve_adopt_lesson(params: &Value) -> Result<Value, String> {
    let lesson: crate::daily_report::Lesson = serde_json::from_value(
        params.get("lesson").cloned().ok_or("missing lesson")?,
    )
    .map_err(|e| format!("bad lesson: {e}"))?;
    crate::daily_report::append_lesson_to_claude_md(&lesson)?;
    Ok(Value::Null)
}

// Export one doc as a downloadable artifact (single file for
// markdown/html, a store-only zip of the whole version dir for htmlDir),
// base64-framed. 64 MiB cap — a doc version can hold up to 100 MiB, but
// a single export frame stays bounded.
fn serve_wiki_export(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let slug = params
        .get("slug")
        .and_then(Value::as_str)
        .ok_or("missing slug")?;
    let version = params
        .get("version")
        .and_then(Value::as_str)
        .unwrap_or("current");
    let export = crate::wiki::export_doc(slug, version)?;
    const MAX_WIKI_EXPORT_BYTES: usize = 64 * 1024 * 1024;
    if export.bytes.len() > MAX_WIKI_EXPORT_BYTES {
        return Err(format!(
            "wiki export too large: {} bytes",
            export.bytes.len()
        ));
    }
    Ok(json!({
        "filename": export.filename,
        "mime": export.mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(&export.bytes),
    }))
}

// Absolute path of this host's pure-chat workspace, created on demand.
// The phone pins it in its new-session sheet; like the desktop it cannot
// derive the path itself (it's under the *desktop* host's home).
fn serve_chat_workspace(_params: &Value) -> Result<Value, String> {
    let path = crate::chat_workspace::ensure_chat_workspace()?;
    Ok(json!({ "path": path }))
}

// The monitored agent sources ({name, enabled, available}), so the mobile
// launcher can restrict the tool selector to the sources actually being watched
// — mirrors the desktop's `get_sources_config` Tauri command.
fn serve_sources_config(_params: &Value) -> Result<Value, String> {
    let sources = crate::agent_source::get_sources_config_local();
    serde_json::to_value(sources).map_err(|e| e.to_string())
}

/// Every automatic-continuation switch on the host, for the phone's settings
/// page. Mirrors the desktop's three `get_*_config` commands in one call.
fn serve_resume_settings(_params: &Value) -> Result<Value, String> {
    serde_json::to_value(crate::resume_triggers::load_all()).map_err(|e| e.to_string())
}

/// Save the parts of the host's continuation switches the phone changed.
fn serve_set_resume_settings(params: &Value) -> Result<Value, String> {
    let stored = crate::resume_triggers::save_parts(params)?;
    serde_json::to_value(stored).map_err(|e| e.to_string())
}

/// The desktop host's Codex profile-v2 files, for the mobile composer's model
/// picker. The phone cannot enumerate them itself — the profiles live in the
/// host's `$CODEX_HOME`, and they are the only place Codex's config names a
/// third-party model (a `[model_providers.<id>]` block carries no model list).
/// Mirrors the desktop's `list_codex_profiles` Tauri command.
fn serve_codex_profiles(_params: &Value) -> Result<Value, String> {
    let profiles = crate::codex_launch::list_codex_profiles();
    serde_json::to_value(profiles).map_err(|e| e.to_string())
}

/// dsh's model catalogue for the phone's model/effort menus — the dsh parallel
/// of `codex_profiles`. dsh is the one source whose model list Fleet does not
/// curate: it comes from whatever providers `~/.dsh/settings.yaml` configures on
/// the *host*, so the phone has no way to enumerate it and was offering Claude's
/// models for dsh sessions instead. Session-independent, hence no params.
///
/// Blocking is fine here: every handler runs inside `spawn_blocking` (see
/// `ws_connect_once`), and the first call may have to start `dsh web` — the same
/// wait the desktop's `dsh_models` command takes.
fn serve_dsh_models(_params: &Value) -> Result<Value, String> {
    let catalog = crate::dsh_source::dsh_models()?;
    serde_json::to_value(catalog).map_err(|e| e.to_string())
}

/// Fleet's own model catalog (`models.toml`), for the phone's composer menus.
/// Mirrors the desktop's `model_catalog` Tauri command.
fn serve_model_catalog(_params: &Value) -> Result<Value, String> {
    serde_json::to_value(crate::model_catalog::picker_catalog()).map_err(|e| e.to_string())
}

/// Token usage for one dsh session. Not reachable through `token_breakdown`:
/// that one parses a Claude JSONL off disk, and a dsh session has no transcript
/// file at all — its id is a `dsh://<session-id>` URI answered over RPC.
fn serve_dsh_token_breakdown(params: &Value) -> Result<Value, String> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or("missing uri")?;
    let breakdown = crate::dsh_source::dsh_token_breakdown(uri)?;
    serde_json::to_value(breakdown).map_err(|e| e.to_string())
}

/// What one dsh session actually cost. The counterpart to
/// [`serve_dsh_token_breakdown`]: that one answers "how many tokens", this one
/// "how much money", and they are separate calls because the token counts are
/// local and instant while this may walk the session's history and ask a
/// provider. The desktop and `fleet serve` have both had this since the feature
/// landed; the phone had the counts with no money beside them.
fn serve_dsh_session_cost(params: &Value) -> Result<Value, String> {
    let uri = params
        .get("uri")
        .and_then(Value::as_str)
        .ok_or("missing uri")?;
    let cost = crate::dsh_cost::dsh_session_cost(uri)?;
    serde_json::to_value(cost).map_err(|e| e.to_string())
}

// Directory picker for the new-session composer. Deliberately NOT gated
// on `known_workspaces` the way the explorer/git methods below are: the
// point is to reach a directory that has never had a session. It carries
// its own boundary instead (home + off-home known workspaces, canonical,
// directories only) — see `workspace_browse`.
fn serve_browse_dir(params: &Value) -> Result<Value, String> {
    let path = params.get("path").and_then(Value::as_str);
    let resp = crate::workspace_browse::browse_dir(path, &known_workspaces())?;
    serde_json::to_value(resp).map_err(|e| e.to_string())
}

// ── Write methods ────────────────────────────────────────────────
// All of these run inside `spawn_blocking` (see ws_connect_once), so
// process spawns / kills / file writes never block the ws runtime.

/// Make one directory inside the picker. The listing above can only walk a tree
/// that already exists, which is nothing at all on a fresh host — so without
/// this the picker has no reachable answer. Boundary is `browse_dir`'s, and the
/// reply is the new directory's own listing so the client lands inside it.
fn serve_create_dir(params: &Value) -> Result<Value, String> {
    let path = params
        .get("path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .ok_or("missing name")?;
    let resp = crate::workspace_browse::create_dir(path, name, &known_workspaces())?;
    serde_json::to_value(resp).map_err(|e| e.to_string())
}

fn serve_spawn_session(params: &Value) -> Result<Value, String> {
    let req: crate::session_launch::SpawnSessionRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad spawn_session params: {e}"))?;
    // Thread the phone-provided session id through so a dropped reply
    // frame is still recoverable: the phone confirms success by finding
    // this exact id in a later `sessions` snapshot (relay delivery is
    // best-effort — see registry::forward). Codex mints its own thread id and
    // ignores the preassigned one, so a dropped reply for a codex spawn is not
    // recoverable by preassigned id — the phone must read the real id off the
    // reply frame.
    // Idempotent-resend guard: the phone resends this same req (same preassigned
    // session_id) when the reply frame was lost in transit. If we already spawned
    // this id, return the prior success instead of launching a duplicate process.
    let preassigned: Option<String> = req
        .session_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    // Handlers run concurrently, so hold this id's guard across check→spawn→record:
    // a duplicate frame waits here and then sees the recorded pid instead of
    // launching a second `claude --session-id S`.
    let guard = preassigned
        .as_deref()
        .map(|id| dedup_key_guard(&format!("spawn:{id}")));
    let _held = guard.as_ref().map(|g| g.lock().unwrap());
    if let Some(id) = preassigned.as_deref() {
        if let Some(pid) = spawned_session_pid(id) {
            return serde_json::to_value(crate::session_launch::SpawnSessionResponse {
                pid,
                session_id: Some(id.to_string()),
            })
            .map_err(|e| e.to_string());
        }
    }
    let spec = crate::agent_source::SpawnSpec {
        workspace_path: req.workspace_path.clone(),
        prompt: req.prompt.clone(),
        model: req.model.clone(),
        effort: req.effort.clone(),
        permission_mode: req.permission_mode.clone(),
        session_id: req.session_id.clone(),
        entrypoint: String::new(),
        images: Vec::new(),
        spawned_by: None,
    };
    let resp = crate::session_refs::spawn_session_maybe_incognito(
        req.tool.as_deref().unwrap_or("claude"),
        &spec,
        req.incognito,
    )?;
    record_if_dedupable(preassigned.as_deref(), resp.session_id.as_deref(), resp.pid);
    serde_json::to_value(resp).map_err(|e| e.to_string())
}

fn serve_resume_session(params: &Value) -> Result<Value, String> {
    let req: crate::auto_resume::ResumeSessionRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad resume_session params: {e}"))?;
    // Taken over by another session: the phone asks the boss first and resends
    // with `allowRetired`.
    crate::agent_source::guard_manual_resume(&req.session_id, req.allow_retired)?;
    // Idempotent-resend guard: `resume_session` is an ackable write, so a lost ack
    // makes the phone resend it. Without this, a resend fires a *second*
    // `claude --resume` on the same session — the double-submit that stacks two
    // near-identical decision cards. Dedup an identical resend (same session +
    // same prompt) within a short window; a different follow-up prompt is not a
    // resend and passes through. Only one relay process handles these frames (no
    // cross-process resume path exists), so a per-process map suffices — but the
    // frames are no longer processed one at a time, so the check→dispatch→record
    // window is held under this key's guard.
    let dedup_key = resume_dedup_key(&req.session_id, req.prompt.as_deref().unwrap_or(""));
    let guard = dedup_key_guard(&format!("resume:{dedup_key}"));
    let _held = guard.lock().unwrap();
    if resume_recently_dispatched(&dedup_key) {
        return Ok(json!({ "ok": true, "deduped": true }));
    }
    // A "done" task resumed from mobile is active again — drop the done mark so
    // it re-surfaces as needs-review (next snapshot re-enriches user_mark).
    crate::session_mark::clear_done_on_resume(&req.session_id, &req.workspace_path);
    crate::task_outcome::clear_on_resume(&req.session_id);
    // Same as the desktop resume: drop a stale remote-disconnect verdict so the
    // row isn't pinned red after the user has asked for a retry.
    crate::remote_disconnect::clear(&req.session_id);
    crate::mirror_guard::clear(&req.session_id);
    // Route by source (blank → claude); manual resume is untracked → no-op box.
    crate::agent_source::resume_session(
        &req.agent_source,
        &crate::agent_source::ResumeSpec {
            session_id: req.session_id.clone(),
            workspace_path: req.workspace_path.clone(),
            prompt: req
                .prompt
                .as_deref()
                .map(|t| crate::session_refs::prepare(&req.session_id, t))
                .unwrap_or_else(|| "continue".to_string()),
            model: req.model.clone(),
            effort: req.effort.clone(),
            permission_mode: req.permission_mode.clone(),
            images: Vec::new(),
            rewind_from_refusal: req.rewind_from_refusal.clone(),
        },
        crate::session_driver::Driver::manual("mobile_resume"),
        Box::new(|_| {}),
    )?;
    // Record only after a successful dispatch: a failed resume must not block the
    // user's legitimate retry. The guard above (still held) is what keeps a
    // concurrent resend from slipping in before this record lands.
    record_resume_dispatched(&dedup_key);
    Ok(json!({ "ok": true }))
}

fn serve_enqueue_message(params: &Value) -> Result<Value, String> {
    let req: crate::pending_message::EnqueueMessageRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad enqueue_message params: {e}"))?;
    // The phone's composer is a person typing, same as the desktop's.
    let delivery = crate::pending_message::enqueue(
        &req.session_id,
        &req.workspace_path,
        &crate::session_refs::prepare(&req.session_id, &req.text),
        crate::pending_message::Sender::User,
    )?;
    Ok(json!({ "ok": true, "delivery": delivery }))
}

fn serve_cancel_pending_message(params: &Value) -> Result<Value, String> {
    let req: crate::pending_message::CancelMessageRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad cancel_pending_message params: {e}"))?;
    crate::pending_message::remove_at(&req.session_id, req.index)?;
    Ok(json!({ "ok": true }))
}

// pid 0 would signal the desktop's own process group — reject before
// it ever reaches kill() (same guard as the `/interrupt` endpoint).
fn serve_interrupt(params: &Value) -> Result<Value, String> {
    // A source with no per-session process (dsh) is stopped through the source
    // by its session uri — its pid, if any, is a shared server's.
    if let Some(path) = params.get("path").and_then(Value::as_str).filter(|p| !p.is_empty()) {
        crate::agent_source::interrupt_session_at(path)?;
        return Ok(json!({ "ok": true }));
    }
    let pid = params.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    if pid == 0 {
        return Err("missing or invalid pid".into());
    }
    crate::session::interrupt_pid_impl(pid)?;
    Ok(json!({ "ok": true }))
}

fn serve_stop(params: &Value) -> Result<Value, String> {
    let pid = params.get("pid").and_then(Value::as_u64).unwrap_or(0) as u32;
    if pid == 0 {
        return Err("missing or invalid pid".into());
    }
    let force = params
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    #[cfg(unix)]
    {
        // Probe first so a stale pid errors; then take the whole tree,
        // or the agent's tool children outlive it.
        if unsafe { libc::kill(pid as libc::pid_t, 0) } != 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        crate::session::kill_pid_tree(pid, force)?;
        Ok(json!({ "ok": true }))
    }
    #[cfg(not(unix))]
    {
        let _ = force;
        Err("stop is not supported on this platform".into())
    }
}

fn serve_accept_tasks(params: &Value) -> Result<Value, String> {
    let req: crate::task_model::AcceptTasksRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad accept_tasks params: {e}"))?;
    let accepted = crate::task_model::accept_tasks(&req.session_ids);
    Ok(json!({ "ok": true, "accepted": accepted }))
}

fn serve_task_profile_get(params: &Value) -> Result<Value, String> {
    let req: crate::task_profile::TaskProfileQuery = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad task_profile_get params: {e}"))?;
    serde_json::to_value(crate::task_profile::view_for_session(&req.session_id))
        .map_err(|e| e.to_string())
}

fn serve_task_profile_set(params: &Value) -> Result<Value, String> {
    let req: crate::task_profile::SetTaskProfileRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad task_profile_set params: {e}"))?;
    let p = crate::task_profile::set_by_boss(&req)?;
    serde_json::to_value(p).map_err(|e| e.to_string())
}

fn serve_reopen_tasks(params: &Value) -> Result<Value, String> {
    let req: crate::task_model::AcceptTasksRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad reopen_tasks params: {e}"))?;
    let reopened = crate::task_model::reopen_tasks(&req.session_ids);
    Ok(json!({ "ok": true, "reopened": reopened }))
}

fn serve_subtasks_recovery(params: &Value) -> Result<Value, String> {
    let req: crate::subtask_recovery::SubtaskListRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad subtasks_recovery params: {e}"))?;
    serde_json::to_value(crate::subtask_recovery::descendants_of(&req.session_id))
        .map_err(|e| e.to_string())
}

fn serve_subtasks_resume(params: &Value) -> Result<Value, String> {
    let req: crate::subtask_recovery::ResumeChildrenRequest =
        serde_json::from_value(params.clone())
            .map_err(|e| format!("bad subtasks_resume params: {e}"))?;
    serde_json::to_value(crate::subtask_recovery::resume_children(
        &req.session_ids,
        req.prompt.as_deref(),
    ))
    .map_err(|e| e.to_string())
}

fn serve_session_mark(params: &Value) -> Result<Value, String> {
    let req: crate::session_mark::SetSessionMarkRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad session_mark params: {e}"))?;
    crate::session_mark::set_mark(&req.session_id, &req.workspace_path, req.mark)?;
    Ok(json!({ "ok": true }))
}

// Mobile-side attachment bytes → the desktop's content-addressed
// user-attachments store. The returned absolute path is what the
// client splices into an answer (`@<path>`) or a new-session prompt —
// shared by the decision panel and the composer flows.
fn serve_upload_attachment(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let name = params
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("attachment.bin");
    let b64 = params
        .get("base64")
        .and_then(Value::as_str)
        .ok_or("missing base64")?;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64)
        .map_err(|e| format!("invalid base64: {e}"))?;
    if bytes.len() as u64 > MAX_UPLOAD_BYTES {
        return Err(format!(
            "attachment too large: {} bytes (max {MAX_UPLOAD_BYTES})",
            bytes.len()
        ));
    }
    let stored = crate::user_attachments::ingest_bytes(&bytes, name)?;
    Ok(json!({ "path": stored.to_string_lossy() }))
}

// Given a list of previously-uploaded attachment paths, return the
// subset still present in the user-attachments store. The mobile
// composer persists attachment chips across reloads and uses this to
// drop ones whose backing file has been cleared, so a restored draft
// never carries a `Context files:` path that no longer resolves.
fn serve_attachments_exist(params: &Value) -> Result<Value, String> {
    let paths = params
        .get("paths")
        .and_then(Value::as_array)
        .ok_or("missing paths")?;
    let existing: Vec<String> = paths
        .iter()
        .filter_map(Value::as_str)
        .filter(|p| crate::user_attachments::exists_in_store(std::path::Path::new(p)))
        .map(str::to_string)
        .collect();
    Ok(json!({ "existing": existing }))
}

/// A user-attachment preview sits in a chat bubble or a decision record next to
/// text, and several can share one turn — the same ladder as the transcript
/// thumbs, sized for a slightly larger tile.
const ATTACHMENT_THUMB_TARGET_BYTES: usize = 16 * 1024;
const ATTACHMENT_THUMB_HARD_CAP_BYTES: usize = 28 * 1024;
const ATTACHMENT_THUMB_MIN_DIM: u32 = 256;

/// A `full: true` request ships the stored bytes untouched — that is the point
/// of tapping a thumbnail. The desktop side of the store accepts up to
/// [`crate::ui_types::MAX_ATTACHMENT_BYTES`] (50 MiB) though, while the relay's
/// WS frame budget is 32 MiB *before* base64 inflates it by a third. Anything
/// past this ceiling is squeezed like a decision asset rather than failing the
/// tap outright.
const ATTACHMENT_FULL_MAX_BYTES: usize = 12 * 1024 * 1024;

/// Read one image back out of the user-attachment store: a JPEG thumbnail by
/// default, the stored bytes when `full`.
///
/// The desktop reaches these same files through the `fleet-attachment://`
/// protocol. Mobile has no custom protocol, so until now history there showed a
/// bare filename where the desktop shows the picture.
///
/// `key`/`name` cross the wire rather than a path, so this inherits
/// [`crate::user_attachments::read_user_attachment`]'s traversal defense
/// verbatim — a client can only ever name a file inside one store key.
fn serve_user_attachment(params: &Value) -> Result<Value, String> {
    use base64::Engine as _;
    let full = params.get("full").and_then(Value::as_bool).unwrap_or(false);
    // `path` names a file the user picked, which keeps its own host path rather
    // than landing in the store; `key`/`name` address the store.
    let asset = match params.get("path").and_then(Value::as_str) {
        Some(path) => crate::user_attachments::read_host_image(path)?,
        None => {
            let key = params
                .get("key")
                .and_then(Value::as_str)
                .ok_or("missing key")?;
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or("missing name")?;
            crate::user_attachments::read_user_attachment(key, name)?
        }
    };
    // Images only. The store also holds the PDFs and archives a user picked, and
    // this endpoint's entire contract is "give me something an <img> can show" —
    // shipping arbitrary stored bytes under that name buys nothing the client
    // can render and widens what one relay method can hand out.
    if !asset.mime.starts_with("image/") {
        return Err(format!("not an image: {}", asset.mime));
    }
    let (bytes, mime) = if full {
        if asset.bytes.len() > ATTACHMENT_FULL_MAX_BYTES {
            downscale_decision_asset(asset.bytes, &asset.mime)
        } else {
            (asset.bytes, asset.mime)
        }
    } else {
        downscale_image(
            asset.bytes,
            &asset.mime,
            ATTACHMENT_THUMB_TARGET_BYTES,
            ATTACHMENT_THUMB_HARD_CAP_BYTES,
            ATTACHMENT_THUMB_MIN_DIM,
        )
    };
    Ok(json!({
        "mime": mime,
        "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
    }))
}

// ── Repository surface ─────────────────────────────────────
// A loose-ends view over every git repo reachable from a known session
// workspace: worktrees with commits not merged back into main, and the
// main branch ahead of its upstream (unpushed). Access envelope matches
// the read-only file explorer — `known` is the same session-workspace
// list `/git_status` builds. push/pull run real `git` here (network),
// which is fine: this whole handler runs inside `spawn_blocking`.
fn serve_repo_list(_params: &Value) -> Result<Value, String> {
    let known = known_workspaces();
    serde_json::to_value(crate::git_ops::list_repos(&known)).map_err(|e| e.to_string())
}

fn serve_repo_detail(params: &Value) -> Result<Value, String> {
    let root = params
        .get("root")
        .and_then(Value::as_str)
        .ok_or("missing root")?;
    let known = known_workspaces();
    // Unwrap the core `Result` before serialising — `to_value` on the `Result`
    // itself emits serde's `{"Ok": {..}}` / `{"Err": ".."}` enum tagging, which
    // buries the payload one level down and crashes the mobile clients.
    let detail = crate::git_ops::repo_detail(root, &known)?;
    serde_json::to_value(detail).map_err(|e| e.to_string())
}

fn serve_repo_push(params: &Value) -> Result<Value, String> {
    let root = params
        .get("root")
        .and_then(Value::as_str)
        .ok_or("missing root")?;
    let known = known_workspaces();
    let res = crate::git_ops::repo_push(root, &known)?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

fn serve_repo_pull(params: &Value) -> Result<Value, String> {
    let root = params
        .get("root")
        .and_then(Value::as_str)
        .ok_or("missing root")?;
    let known = known_workspaces();
    let res = crate::git_ops::repo_pull(root, &known)?;
    serde_json::to_value(res).map_err(|e| e.to_string())
}

// ── Terminal (mobile / webui panel) ─────────────────────────────────
//
// Thin wrappers over [`crate::proc_runner`], which is already a full
// interactive pty host (stdin, resize, killpg, offset-addressed output). The
// desktop reaches those same functions through the Backend trait and the
// `/proc_*` HTTP routes; the phone and the browser build reach them here,
// because `/mobile_rpc` and the relay WebSocket share this one dispatcher —
// adding the methods in this table lights up both transports at once.
//
// No workspace gate, deliberately: this whole surface is admin-token only
// (`/mobile_rpc` is absent from `routes::is_public`) and the very same table
// already exposes `spawn_session`, which starts an agent that can run any
// command it likes. A terminal is that existing authority made visible, not a
// new one — so gating the cwd here would only stop the honest use of it.

fn serve_host_features(_params: &Value) -> Result<Value, String> {
    serde_json::to_value(crate::feature_flags::host_features()).map_err(|e| e.to_string())
}

/// What the host is called — used by mobile to name this device (see
/// `host_identity.rs`). Display-only, does not gate any surface, so it gets its
/// own method separate from the capabilities above.
fn serve_host_identity(_params: &Value) -> Result<Value, String> {
    serde_json::to_value(crate::host_identity::host_identity()).map_err(|e| e.to_string())
}

fn serve_proc_run(params: &Value) -> Result<Value, String> {
    let req: crate::proc_runner::SpawnProcRequest =
        serde_json::from_value(params.clone()).map_err(|e| format!("bad proc_run params: {e}"))?;
    // Same host binary the HTTP route uses: both the desktop app and the fleet
    // CLI intercept the host argv marker, so re-exec'ing ourselves needs no
    // PATH lookup and works whichever process is answering.
    let exe = std::env::current_exe().map_err(|e| format!("cannot locate fleet binary: {e}"))?;
    let rec = crate::proc_runner::spawn_proc(
        &exe,
        &req.workspace_path,
        &req.command,
        req.cols,
        req.rows,
    )?;
    serde_json::to_value(rec).map_err(|e| e.to_string())
}

fn serve_proc_output(params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?;
    let offset = params.get("offset").and_then(Value::as_u64);
    let chunk = crate::proc_runner::proc_output(id, offset)?;
    serde_json::to_value(chunk).map_err(|e| e.to_string())
}

/// One proc/job record without its output — the job card's status poll for a
/// job the resource queue no longer places (see `routes::PROC_GET`).
fn serve_proc_get(params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?;
    let rec = crate::proc_runner::get_proc(id)?;
    serde_json::to_value(rec).map_err(|e| e.to_string())
}

fn serve_proc_input(params: &Value) -> Result<Value, String> {
    let req: crate::proc_runner::ProcInputRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad proc_input params: {e}"))?;
    crate::proc_runner::proc_input(&req.id, &req.data_b64)?;
    Ok(Value::Null)
}

fn serve_proc_resize(params: &Value) -> Result<Value, String> {
    let req: crate::proc_runner::ProcResizeRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad proc_resize params: {e}"))?;
    crate::proc_runner::proc_resize(&req.id, req.cols, req.rows)?;
    Ok(Value::Null)
}

fn serve_proc_kill(params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .ok_or("missing id")?;
    let force = params
        .get("force")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    crate::proc_runner::kill_proc(id, force)?;
    Ok(Value::Null)
}

/// The machine's resource table — every resource, its holders and the queue.
fn serve_resource_list(_params: &Value) -> Result<Value, String> {
    let snap = crate::resource_queue::snapshot()?;
    serde_json::to_value(snap).map_err(|e| e.to_string())
}

/// `{ id, target: { index: n } | { before: id } }` → the table afterwards.
fn serve_resource_move(params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("missing id")?;
    let target: crate::resource_queue::MoveTarget = serde_json::from_value(
        params.get("target").cloned().ok_or("missing target")?,
    )
    .map_err(|e| format!("bad resource_move target: {e}"))?;
    let snap = crate::resource_queue::move_request(id, &target)?;
    serde_json::to_value(snap).map_err(|e| e.to_string())
}

/// `{ id }` → the table afterwards. Only a queued request can be cancelled;
/// a running one is refused by core.
fn serve_resource_cancel(params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("missing id")?;
    let snap = crate::resource_queue::cancel_request(id)?;
    serde_json::to_value(snap).map_err(|e| e.to_string())
}

/// `{ id }` → the table afterwards. Releases a session lease (held or queued)
/// on its session's behalf — the phone's way out when a session forgot to let
/// go of a board. Only leases: stopping a running command stays a desktop
/// action (`resource_kick`), and core refuses any id that is not a lease.
fn serve_resource_lease_release(params: &Value) -> Result<Value, String> {
    let id = params
        .get("id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .ok_or("missing id")?;
    crate::resource_queue::lease::release_id(id, true)?;
    let snap = crate::resource_queue::snapshot()?;
    serde_json::to_value(snap).map_err(|e| e.to_string())
}

/// `{ resource?, requestId?, beforeMs?, limit? }` → the queue's event log,
/// newest first.
fn serve_resource_history(params: &Value) -> Result<Value, String> {
    let query: crate::resource_queue::HistoryQuery = if params.is_null() {
        Default::default()
    } else {
        serde_json::from_value(params.clone()).map_err(|e| format!("bad resource_history query: {e}"))?
    };
    let h = crate::resource_queue::read_history(&query)?;
    serde_json::to_value(h).map_err(|e| e.to_string())
}

/// Every proc this host knows about (newest first — `list_procs` already
/// orders them) — how a reopened terminal panel finds the sessions it left
/// running. The pty host is detached, so closing the tab, or the whole
/// browser, never ends the command.
fn serve_procs(params: &Value) -> Result<Value, String> {
    let workspace = params
        .get("workspacePath")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty());
    let mut procs = crate::proc_runner::list_procs();
    if let Some(ws) = workspace {
        procs.retain(|p| p.workspace_path == ws);
    }
    serde_json::to_value(procs).map_err(|e| e.to_string())
}

/// Drop an exited proc's record and log. Without it a closed terminal tab
/// lingers in `procs` forever and the reconnect list only grows.
fn serve_proc_clear(params: &Value) -> Result<Value, String> {
    let req: crate::proc_runner::ClearProcRequest = serde_json::from_value(params.clone())
        .map_err(|e| format!("bad proc_clear params: {e}"))?;
    match req.id.as_deref().filter(|s| !s.is_empty()) {
        Some(id) => {
            crate::proc_runner::clear_proc(id)?;
            Ok(serde_json::json!({ "cleared": 1 }))
        }
        None => {
            let n = crate::proc_runner::clear_finished_procs(req.workspace_path.as_deref())?;
            Ok(serde_json::json!({ "cleared": n }))
        }
    }
}

// ── Account & usage (mobile "Account & Usage" page) ────────────────────────────

/// Bucket width for the mobile occupancy chart. Every usage fetch appends a
/// snapshot, so the raw series runs at a ~10s median cadence — a 24h window is
/// ~8k points (measured on Boss's machine: 7776), which is ~700KB of JSON over
/// the relay and an SVG path far finer than the phone has pixels. 5-min buckets
/// cap a 24h window at 288 points.
const HISTORY_BUCKET_MS: i64 = 5 * 60 * 1000;

/// Keep the last sample of each `bucket_ms`-wide bucket. Input is ascending by
/// `ts` (`load_usage_history` sorts); output stays ascending. "Last, not
/// average" on purpose: the chart shows occupancy at a point in time, and a
/// bucket's final reading is the one that actually held at that moment.
fn downsample_history(
    points: &[crate::account::UsageHistoryPoint],
    bucket_ms: i64,
) -> Vec<crate::account::UsageHistoryPoint> {
    let bucket_ms = bucket_ms.max(1);
    let mut out: Vec<crate::account::UsageHistoryPoint> = Vec::new();
    for p in points {
        let bucket = p.ts.div_euclid(bucket_ms);
        match out.last_mut() {
            Some(last) if last.ts.div_euclid(bucket_ms) == bucket => *last = p.clone(),
            _ => out.push(p.clone()),
        }
    }
    out
}

/// Flatten `AccountInfo` into the camelCase shape the mobile page consumes:
/// profile fields plus one bar per rate-limit window. `utilization` and
/// `prevUtilization` are the 0–1 fraction (`parse_usage` already divided the
/// API's 0–100), same convention the desktop UsagePanel renders.
fn claude_account_json(info: &crate::account::AccountInfo) -> Value {
    let bar = |label: &str, s: &crate::account::UsageStats| {
        json!({
            "label": label,
            "utilization": s.utilization,
            "resetsAt": s.resets_at,
            "prevUtilization": s.prev_utilization,
        })
    };
    let mut bars = Vec::new();
    if let Some(ref s) = info.five_hour {
        bars.push(bar("5h", s));
    }
    if let Some(ref s) = info.seven_day {
        bars.push(bar("7d Opus", s));
    }
    for sc in &info.seven_day_scoped {
        bars.push(json!({
            "label": format!("7d {}", sc.model_label),
            "utilization": sc.utilization,
            "resetsAt": sc.resets_at,
            "prevUtilization": sc.prev_utilization,
        }));
    }
    json!({
        "email": info.email,
        "fullName": info.full_name,
        "organizationName": info.organization_name,
        "plan": info.plan,
        "usageSource": info.usage_source,
        "bars": bars,
    })
}

/// Claude account + the other sources' usage bars, in one payload. A failed
/// Claude fetch (offline, not logged in) is reported as `claudeError` instead of
/// failing the whole request — the other sources and the page shell still render.
///
/// Must run on a thread with **no tokio runtime context**: the fetches below are
/// blocking wrappers that create their own runtime, and the relay's request
/// handler itself runs inside `spawn_blocking`.
fn account_usage_payload() -> Value {
    let (claude, claude_error) = match crate::account::fetch_account_info_blocking() {
        Ok(info) => (Some(claude_account_json(&info)), None),
        Err(e) => (None, Some(e)),
    };
    // Claude is handled above (its AccountInfo carries the previous-period
    // marker that `usage_summary` drops); the rest come through the same
    // normalised summary the tray menu uses.
    let sources: Vec<crate::ui_types::SourceUsageSummary> = crate::agent_source::build_sources()
        .iter()
        .filter(|s| s.api_name() != "claude" && s.is_available())
        .filter_map(|s| s.usage_summary())
        .collect();
    json!({ "claude": claude, "claudeError": claude_error, "sources": sources })
}

// ── WebSocket client (outbound connection + run loop) ───────────────────────

/// Convert the configured https relay URL into the ws endpoint.
fn ws_url(relay_url: &str) -> String {
    let base = relay_url.trim_end_matches('/');
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{ws_base}/ws")
}

/// Upper bound on a single relay connect attempt (TCP + TLS + HTTP upgrade).
/// Without a bound a peer that accepts the TCP connection and then goes silent
/// mid-TLS-handshake parks the connect future forever, which strands the whole
/// reconnect loop: `WS_STARTED` stays `true`, so `ensure_ws_client` refuses to
/// start a replacement and the desktop never rejoins the channel until the
/// process is restarted. Observed 2026-08-01: the agent left the channel at
/// 21:39 and the desktop logged nothing after 21:44 while still holding one
/// idle ESTABLISHED socket to the relay.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);

type RelayWs =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

/// Open the relay WebSocket, giving up after `connect_timeout` so a stalled
/// handshake can never park the reconnect loop.
async fn connect_ws(url: &str, connect_timeout: Duration) -> Result<RelayWs, String> {
    let attempt = tokio_tungstenite::connect_async(url);
    match tokio::time::timeout(connect_timeout, attempt).await {
        Ok(Ok((ws, _))) => Ok(ws),
        Ok(Err(e)) => Err(format!("connect {url}: {e}")),
        // Timing out is reported like any other connect failure so `ws_run_loop`
        // logs it and retries after its usual backoff.
        Err(_) => Err(format!(
            "connect {url}: timed out after {}s",
            connect_timeout.as_secs_f32()
        )),
    }
}

/// Why this process must not join the pairing channel as an agent, or `None`
/// when it may. Pure so both answers are testable; the caller supplies
/// `cfg!(test)` and the live `FLEET_HOME`.
///
/// The relay hands every client frame to **all** agents in the channel and the
/// phone keeps whichever reply lands first, so any extra agent holding the real
/// pairing secret can answer in the desktop's place — out of a filesystem that
/// may hold none of its pending cards. Caught in the wild 2026-08-21: a
/// `cargo test --workspace` in a sibling worktree put two of them on the
/// channel, ~20s each, and blanked the phone's card list.
fn join_block_reason(
    is_test_build: bool,
    fleet_home: Option<&std::ffi::OsStr>,
) -> Option<&'static str> {
    if is_test_build {
        return Some("test build");
    }
    // `FLEET_HOME` exists purely to isolate tests (every setter in the tree is
    // inside a `#[cfg(test)]` mod), so a process running under one is a test
    // fixture no matter how it was built — including the `fleet serve` children
    // integration tests spawn. Empty means "unset" here exactly as it does in
    // `real_home_dir`, which falls through to the passwd entry.
    if fleet_home.is_some_and(|h| !h.is_empty()) {
        return Some("FLEET_HOME is set (test isolation)");
    }
    None
}

/// Opt-in for end-to-end runs against a local relay: a `FLEET_HOME`-isolated
/// `fleet serve`/`webui` may join when `FLEET_RELAY_ISOLATED_E2E=1` *and* its
/// own pairing secret differs from the one in the real `$HOME/.fleet` config.
/// The secret check keeps the original guarantee — a fixture never sits on the
/// user's real channel — even if the variable leaks into a test environment.
fn isolated_e2e_join_allowed() -> bool {
    if cfg!(test) || std::env::var("FLEET_RELAY_ISOLATED_E2E").as_deref() != Ok("1") {
        return false;
    }
    let real_secret = std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".fleet").join(CONFIG_FILE_NAME))
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|s| serde_json::from_str::<MobileRelayConfig>(&s).ok())
        .map(|c| c.secret)
        .unwrap_or_default();
    isolated_secret_is_distinct(&load_config().secret, &real_secret)
}

fn isolated_secret_is_distinct(isolated: &str, real: &str) -> bool {
    !isolated.is_empty() && isolated != real
}

/// Ensure the outbound relay WebSocket is running. Idempotent; no-op when
/// the feature is disabled or no secret is set.
pub fn ensure_ws_client() {
    if let Some(reason) = join_block_reason(cfg!(test), std::env::var_os("FLEET_HOME").as_deref()) {
        if isolated_e2e_join_allowed() {
            crate::log_debug("[mobile-relay] FLEET_RELAY_ISOLATED_E2E=1: joining with the isolated secret");
        } else {
            // Logged rather than silent: if this ever fires for a real desktop the
            // line is the only thing that would explain a phone that never pairs.
            crate::log_debug(&format!("[mobile-relay] not joining channel: {reason}"));
            return;
        }
    }
    let cfg = load_config();
    if !cfg.enabled || cfg.secret.is_empty() {
        return;
    }
    if WS_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    // Started alongside the socket, not at module init: it only has anything to
    // watch once handlers can arrive, and this path already excludes test
    // fixtures (see the gate above).
    start_stall_watchdog();
    let spawned = std::thread::Builder::new()
        .name("mobile-relay-ws".into())
        .spawn(|| {
            match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt.block_on(ws_run_loop()),
                Err(e) => {
                    eprintln!("mobile-relay ws: runtime build failed: {e}");
                    WS_STARTED.store(false, Ordering::SeqCst);
                }
            }
        });
    if let Err(e) = spawned {
        eprintln!("mobile-relay ws: spawn failed: {e}");
        WS_STARTED.store(false, Ordering::SeqCst);
    }
}

async fn ws_run_loop() {
    // Logged once per yield/resume transition, not per retry — this loop wakes
    // every 15s while yielding.
    let mut yielding = false;
    loop {
        let cfg = load_config();
        if !cfg.enabled || cfg.secret.is_empty() {
            WS_STARTED.store(false, Ordering::SeqCst);
            return;
        }
        // Only one process per machine may hold the agent role. The relay hands
        // every client frame to *all* agents in the channel, so a second local
        // agent runs every phone-side write a second time — see `relay_role`.
        if !crate::relay_role::claim(agent_kind()) {
            if !yielding {
                yielding = true;
                crate::log_debug(
                    "[mobile-relay] another local Fleet process holds the agent role; \
                     staying out of the channel",
                );
            }
            tokio::time::sleep(Duration::from_secs(15)).await;
            continue;
        }
        if yielding {
            yielding = false;
            crate::log_debug("[mobile-relay] agent role is ours; joining the channel");
        }
        let gen = CONFIG_GEN.load(Ordering::SeqCst);
        match ws_connect_once(&cfg, gen).await {
            Ok(()) => crate::log_debug("[mobile-relay] disconnected; reconnecting in 5s"),
            Err(e) => crate::log_debug(&format!("[mobile-relay] error: {e}")),
        }
        CONNECTED.store(false, Ordering::SeqCst);
        CLIENTS.store(0, Ordering::SeqCst);
        *OUT_TX.lock().unwrap() = None;
        *ENC_KEY.lock().unwrap() = None;
        tokio::time::sleep(Duration::from_secs(5)).await;
    }
}

/// Run one decoded inbound payload's handler and ship its reply.
///
/// Called from the ws `select!` loop's inbound arm, which means whatever this
/// awaits also stalls reading the next frame, the heartbeat ping, and the
/// outbound flush — all three live in the same `select!`. Slow handlers therefore
/// starve the connection: on 2026-08-01 a single `today_usage` held the loop for
/// 163s (and `tail` for 92s, `guard_analyze` for 60s), the ping never went out,
/// the relay dropped the socket, and every answer frame buffered behind it was
/// lost unread — while decision cards, which only need one momentary push, kept
/// arriving. Hence the handler must not be awaited inline.
// ── Stall capture: what a stuck handler is actually waiting on ───────────────
//
// The three-way split in `dispatch_inbound` says *which phase* ate the wall
// clock; when that phase is `exec_ms` it still can't say what the handler was
// blocked on, because by the time the line is logged the stack is gone. So
// handlers register while they run and a watchdog snapshots the process stacks
// while one is still stuck — the only artifact that names the lock / syscall.

/// Handlers currently running: `id → (method, started)`.
static INFLIGHT: Mutex<Option<HashMap<u64, (String, std::time::Instant)>>> = Mutex::new(None);
static INFLIGHT_SEQ: AtomicU64 = AtomicU64::new(0);

/// A handler still running this long past its start is stalled: replaying every
/// session on one machine kept the slowest handler under 2s, so 10s is already
/// far outside anything the work itself explains.
const STALL_AFTER: Duration = Duration::from_secs(10);
/// Minimum gap between two captures. Sampling is not free (it walks every
/// thread), and a stall that lasts minutes would otherwise be re-captured on
/// every sweep.
const STALL_CAPTURE_COOLDOWN: Duration = Duration::from_secs(120);
/// Lifetime cap on captures per process, so a permanently wedged handler can't
/// fill the disk with near-identical dumps.
const STALL_CAPTURE_MAX: usize = 20;
/// How often the watchdog looks for a stalled handler.
const STALL_SWEEP_INTERVAL: Duration = Duration::from_secs(2);

/// Register a running handler; the returned id must be handed to
/// [`inflight_exit`] when it finishes.
fn inflight_enter(method: &str) -> u64 {
    let id = INFLIGHT_SEQ.fetch_add(1, Ordering::Relaxed);
    if let Ok(mut guard) = INFLIGHT.lock() {
        guard
            .get_or_insert_with(HashMap::new)
            .insert(id, (method.to_string(), std::time::Instant::now()));
    }
    id
}

fn inflight_exit(id: u64) {
    if let Ok(mut guard) = INFLIGHT.lock() {
        if let Some(map) = guard.as_mut() {
            map.remove(&id);
        }
    }
}

/// Handlers in `table` that have been running longer than `after`, as
/// `(method, elapsed_ms)` — split out from the sweep so the "is anything
/// stuck?" rule is testable without a live socket or a real clock.
fn stalled_entries(
    table: &HashMap<u64, (String, std::time::Instant)>,
    now: std::time::Instant,
    after: Duration,
) -> Vec<(String, u128)> {
    let mut out: Vec<(String, u128)> = table
        .values()
        .filter(|(_, started)| now.saturating_duration_since(*started) >= after)
        .map(|(method, started)| {
            (
                method.clone(),
                now.saturating_duration_since(*started).as_millis(),
            )
        })
        .collect();
    // Longest-stuck first: that is the one whose stack is worth reading.
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out
}

/// Write a stack snapshot of *this* process next to the other Fleet
/// diagnostics. macOS-only: `sample` ships with the OS and needs no
/// entitlement to inspect its own process. Elsewhere the stall is still logged,
/// just without the stacks.
fn capture_stall_stacks(label: &str, detail: &str) {
    let Some(home) = crate::session::real_home_dir() else {
        return;
    };
    let dir = home.join(".fleet").join("diagnostics");
    if fs::create_dir_all(&dir).is_err() {
        return;
    }
    let out = dir.join(format!("stall-{}-{}.txt", now_ms(), label));
    crate::log_debug(&format!(
        "[stall] {detail} → sampling into {}",
        out.display()
    ));

    #[cfg(target_os = "macos")]
    {
        let status = std::process::Command::new("/usr/bin/sample")
            .arg(std::process::id().to_string())
            .arg("3") // seconds of sampling
            .arg("-file")
            .arg(&out)
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status();
        match status {
            Ok(s) if s.success() => crate::log_debug("[stall] sample written"),
            Ok(s) => crate::log_debug(&format!("[stall] sample exited {s}")),
            Err(e) => crate::log_debug(&format!("[stall] sample failed: {e}")),
        }
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = &out;
        crate::log_debug("[stall] stack capture unavailable on this platform");
    }
}

/// Start the single sweeper thread that watches [`INFLIGHT`]. Idempotent.
fn start_stall_watchdog() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        let spawned = std::thread::Builder::new()
            .name("relay-stall-watchdog".into())
            .spawn(|| {
                let mut captures = 0usize;
                let mut last_capture: Option<std::time::Instant> = None;
                loop {
                    std::thread::sleep(STALL_SWEEP_INTERVAL);
                    if captures >= STALL_CAPTURE_MAX {
                        continue; // keep draining, stop dumping
                    }
                    let now = std::time::Instant::now();
                    let stalled = match INFLIGHT.lock() {
                        Ok(guard) => guard
                            .as_ref()
                            .map(|t| stalled_entries(t, now, STALL_AFTER))
                            .unwrap_or_default(),
                        Err(_) => continue,
                    };
                    let Some((method, elapsed_ms)) = stalled.first().cloned() else {
                        continue;
                    };
                    if last_capture.is_some_and(|t| now.duration_since(t) < STALL_CAPTURE_COOLDOWN)
                    {
                        continue;
                    }
                    last_capture = Some(now);
                    captures += 1;
                    let others = stalled.len().saturating_sub(1);
                    capture_stall_stacks(
                        &method,
                        &format!("method={method} stuck_ms={elapsed_ms} other_stalled={others}"),
                    );
                }
            });
        if let Err(e) = spawned {
            crate::log_debug(&format!("[stall] watchdog spawn failed: {e}"));
        }
    });
}

/// Stamp how long this desktop spent handling a request onto its reply, so the
/// phone can split the round trip it measures into "the link was slow" vs "the
/// desktop was slow" — the total alone can't tell those apart.
///
/// A duration, not a timestamp: the two clocks are never synchronised, and a
/// timestamp would need them to be. Only correlated replies (`req_id` present)
/// are stamped; unsolicited pushes carry no request to attribute the time to.
fn stamp_handle_ms(reply: &mut Value, handle_ms: u128) {
    let Some(obj) = reply.as_object_mut() else {
        return;
    };
    if !obj.contains_key("req_id") {
        return;
    }
    obj.insert("handle_ms".to_string(), json!(handle_ms as u64));
}

async fn dispatch_inbound<F>(payload: Value, handler: F)
where
    F: FnOnce(&Value) -> Option<Value> + Send + 'static,
{
    let method = payload
        .get("method")
        .and_then(Value::as_str)
        .or_else(|| payload.get("event").and_then(Value::as_str))
        .unwrap_or("?")
        .to_string();
    // Kept out of the closure so a panicking handler can still be answered —
    // the payload itself is moved into the blocking task. Absent on the
    // unsolicited events the phone sends without expecting a reply.
    let req_id = payload.get("req_id").cloned().filter(|v| !v.is_null());
    // Detached: the loop returns to `select!` immediately, so a slow handler can
    // no longer starve the ping or the frame reads. Replies go out through the
    // `OUT_TX` channel, which is already order-independent (every reply carries
    // its own `req_id`), so handlers completing out of order is fine.
    //
    // Concurrency is now real, which is why the dedup windows that used to lean on
    // "frames are serial" are held under `dedup_key_guard` / claimed atomically —
    // see `claim_decision_answer` and `serve_spawn_session`.
    tokio::spawn(async move {
        let started = std::time::Instant::now();
        // Blocking file IO (write_response / pending scans) must not run on the ws
        // runtime thread.
        //
        // `handle_ms` alone can't explain a slow reply, which is why it is split
        // three ways here. A `tail` that replays in 1.7s on the same machine has
        // been logged at 379s, so the wall clock is spent somewhere outside the
        // handler body — and each of the three has a different fix:
        //   queue_ms — submitted, waiting for a blocking worker (pool starved by
        //              long-running handlers, e.g. `guard_analyze`)
        //   exec_ms  — the handler body itself (real work, or a lock/IO stall)
        //   wake_ms  — handler done, waiting for the single-threaded ws runtime to
        //              poll the continuation (the `select!` loop is blocked)
        let watched = method.clone();
        let blocking = tokio::task::spawn_blocking(move || {
            let queue_ms = started.elapsed().as_millis();
            let t = std::time::Instant::now();
            // Registered for the handler's whole body so the watchdog can catch
            // it mid-stall — after it returns, the stack that mattered is gone.
            let inflight = inflight_enter(&watched);
            let reply = handler(&payload);
            inflight_exit(inflight);
            (reply, queue_ms, t.elapsed().as_millis())
        });
        let (reply, queue_ms, exec_ms) = match blocking.await {
            Ok(measured) => measured,
            // A panicking handler used to answer with nothing at all: the join
            // error collapsed to `None`, no frame went out, and the phone had no
            // way to tell that apart from a dead link — it just sat on the
            // request until its own 15s timeout fired. Answer with an error
            // frame instead, so the failure surfaces where it happened.
            Err(e) => {
                crate::log_debug(&format!(
                    "[relay] method={method} handler failed to join: {e}"
                ));
                let reply = req_id.map(|req_id| {
                    json!({
                        "event": "reply",
                        "req_id": req_id,
                        "ok": false,
                        "error": format!("desktop handler for `{method}` panicked"),
                    })
                });
                (reply, 0, 0)
            }
        };
        let handle_ms = started.elapsed().as_millis();
        // Whatever the two measured phases don't account for is time the finished
        // task spent waiting to be polled again.
        let wake_ms = handle_ms.saturating_sub(queue_ms.saturating_add(exec_ms));
        let phases = format!("queue_ms={queue_ms} exec_ms={exec_ms} wake_ms={wake_ms}");
        if let Some(mut reply) = reply {
            // Ride the B segment out with the reply. Stamped after the phases are
            // computed so it covers everything this side spent, and before
            // `encode_payload` so it travels inside the sealed envelope — the
            // relay must not learn how busy this desktop is.
            stamp_handle_ms(&mut reply, handle_ms);
            let out = encode_payload(&reply);
            let Outbound::Text(ref wire) = out;
            crate::log_debug(&format!(
                "[relay-timing] method={method} handle_ms={handle_ms} {phases} wire_bytes={}",
                wire.len()
            ));
            send_out(out);
        } else if handle_ms >= 50 {
            crate::log_debug(&format!(
                "[relay-timing] method={method} handle_ms={handle_ms} {phases} no-reply"
            ));
        }
    });
}

async fn ws_connect_once(cfg: &MobileRelayConfig, gen: u64) -> Result<(), String> {
    use futures::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;

    let url = ws_url(&cfg.relay_url);
    let ws = connect_ws(&url, CONNECT_TIMEOUT).await?;
    let (mut sink, mut stream) = ws.split();

    // auth as agent. We send the HKDF-derived channel token, NOT the raw
    // pairing secret: the relay routes by a one-way function of the secret and
    // can no longer recover it (and thus can't derive `enc_key`). The AEAD key
    // is cached for `encode_payload`/`decode_inbound_payload` to seal/open with.
    let keys = crate::relay_crypto::derive_keys(&cfg.secret);
    *ENC_KEY.lock().unwrap() = Some(keys.enc_key);
    let auth = json!({ "type": "auth", "role": "agent", "secret": keys.channel_token }).to_string();
    sink.send(Message::Text(auth.into()))
        .await
        .map_err(|e| format!("auth send: {e}"))?;
    // Between here and the `authed` frame the socket is up but unroutable, and
    // pongs keep refreshing `last_inbound` — a relay that accepts the socket
    // but never auths would otherwise stall silently with no log line at all.
    crate::log_debug("[mobile-relay] socket open, auth sent");

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
    *OUT_TX.lock().unwrap() = Some(tx);

    let mut ping = tokio::time::interval(Duration::from_secs(30));
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut config_check = tokio::time::interval(Duration::from_secs(5));
    let mut last_inbound = std::time::Instant::now();

    loop {
        tokio::select! {
            inbound = stream.next() => {
                let Some(Ok(msg)) = inbound else {
                    return Ok(()); // closed / errored → reconnect
                };
                last_inbound = std::time::Instant::now();
                let Message::Text(text) = msg else { continue };
                let Ok(frame) = serde_json::from_str::<Value>(&text) else { continue };
                match frame.get("type").and_then(Value::as_str) {
                    Some("authed") => {
                        CONNECTED.store(true, Ordering::SeqCst);
                        if let Some(n) = frame.get("clients").and_then(Value::as_u64) {
                            CLIENTS.store(n as usize, Ordering::SeqCst);
                        }
                        // Fresh socket — drop any stale device registry; clients
                        // re-announce themselves on their next heartbeat.
                        clear_clients();
                        reset_sessions_dedup();
                        crate::log_debug("[mobile-relay] connected");
                        // Reconnected with clients already on the channel: they
                        // get the current state on their next hello (≤15s)
                        // instead of the next scan-driven change, which may be
                        // minutes away when every session is idle. Not now: the
                        // registry was just cleared, so it would ship unzipped.
                        if frame.get("clients").and_then(Value::as_u64).unwrap_or(0) > 0 {
                            SNAPSHOT_AWAITS_HELLO.store(true, Ordering::SeqCst);
                        }
                    }
                    Some("presence") => {
                        if let Some(n) = frame.get("clients").and_then(Value::as_u64) {
                            let prev = CLIENTS.swap(n as usize, Ordering::SeqCst);
                            // A client just joined: drop the dedup hash so the next
                            // push is a full snapshot, and send it on the client's
                            // hello, even when nothing changed for existing
                            // clients. Without this a phone connecting mid-idle
                            // would sit on a blank task list until some session
                            // file next changed (see `SNAPSHOT_AWAITS_HELLO`).
                            if n as usize > prev {
                                reset_sessions_dedup();
                                SNAPSHOT_AWAITS_HELLO.store(true, Ordering::SeqCst);
                            }
                            // Everyone's gone: forget the device list immediately
                            // rather than waiting out the stale timeout.
                            if n == 0 {
                                clear_clients();
                            }
                        }
                    }
                    Some("msg") => {
                        // Every `msg` payload is a sealed `{enc:"box",…}` envelope;
                        // open it (and inflate if it was gzipped) before dispatch. A
                        // payload we can't open is dropped — there is no plaintext
                        // path under the hard cutover.
                        if let Some(payload) = frame.get("payload").and_then(decode_inbound_payload)
                        {
                            dispatch_inbound(payload, handle_client_payload).await;
                        } else {
                            // A dropped envelope is invisible to the phone (it just
                            // times out) — make version/key mismatches greppable.
                            crate::log_debug("[relay-timing] undecodable msg payload dropped");
                        }
                    }
                    Some("error") => {
                        return Err(format!("relay error: {frame}"));
                    }
                    _ => {}
                }
            }
            outbound = rx.recv() => {
                let Some(out) = outbound else { return Ok(()) };
                let Outbound::Text(s) = out;
                sink.send(Message::Text(s.into())).await.map_err(|e| format!("send: {e}"))?;
            }
            _ = ping.tick() => {
                if sink.send(Message::Ping(Vec::new().into())).await.is_err() {
                    return Ok(());
                }
                if last_inbound.elapsed() > Duration::from_secs(90) {
                    return Err("heartbeat timeout".into());
                }
            }
            _ = config_check.tick() => {
                if CONFIG_GEN.load(Ordering::SeqCst) != gen {
                    return Err("config changed; reconnecting".into());
                }
                // The desktop app just claimed the agent role out from under us
                // (see `relay_role`): drop the socket now rather than doubling
                // every phone write until the next reconnect.
                if crate::relay_role::is_preempted() {
                    return Err("relay role taken over by another local Fleet process".into());
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::fleet_home_lock;

    // ── tail_delta for sources with no transcript file (agy, dsh) ───────────

    /// A source with no file on disk: only the trait defaults for
    /// `tail_incremental` / `tail_cursor` stand behind it.
    struct FilelessSource(std::sync::Mutex<Vec<Value>>);

    impl crate::agent_source::AgentSource for FilelessSource {
        fn name(&self) -> &'static str {
            "fileless"
        }
        fn uri_prefix(&self) -> &'static str {
            "fileless://"
        }
        fn is_available(&self) -> bool {
            true
        }
        fn scan_sessions(&self) -> Vec<crate::session::SessionInfo> {
            Vec::new()
        }
        fn get_messages(&self, _path: &str) -> Result<Vec<Value>, String> {
            Ok(self.0.lock().unwrap().clone())
        }
        fn watch_strategy(&self) -> crate::agent_source::WatchStrategy {
            crate::agent_source::WatchStrategy::Poll(std::time::Duration::from_secs(5))
        }
        fn resolve_file_path(&self, _path: &str) -> Option<std::path::PathBuf> {
            None
        }
    }

    #[test]
    fn tail_delta_follows_a_source_without_a_file() {
        let src = FilelessSource(std::sync::Mutex::new(vec![
            json!({"uuid": "u1", "type": "user", "message": {"content": "hi"}}),
        ]));
        let path = "fileless://s1";

        // Bootstrap (no offset): a cursor, not "cannot resolve path".
        let boot = tail_delta_from(&src, path, &json!({ "path": path })).unwrap();
        assert_eq!(boot["lines"], json!([]));
        let cursor = boot["newOffset"].as_u64().expect("numeric cursor");
        assert!(cursor > 0 && cursor < (1u64 << 53), "cursor must be JS-safe: {cursor}");

        // Nothing changed: an empty delta at the same cursor.
        let idle =
            tail_delta_from(&src, path, &json!({ "path": path, "offset": cursor })).unwrap();
        assert_eq!(idle["lines"], json!([]));
        assert_eq!(idle["newOffset"].as_u64(), Some(cursor));

        // Growth: the window comes back (clients dedup by uuid) with a new cursor.
        src.0.lock().unwrap().push(
            json!({"uuid": "u2", "type": "assistant", "message": {"content": "hello"}}),
        );
        let grown =
            tail_delta_from(&src, path, &json!({ "path": path, "offset": cursor })).unwrap();
        let uuids: Vec<&str> = grown["lines"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|m| m["uuid"].as_str())
            .collect();
        assert!(uuids.contains(&"u2"), "new message must be delivered: {grown}");
        let next = grown["newOffset"].as_u64().unwrap();
        assert_ne!(next, cursor);

        // And it settles again at the new cursor.
        let settled =
            tail_delta_from(&src, path, &json!({ "path": path, "offset": next })).unwrap();
        assert_eq!(settled["lines"], json!([]));
    }

    // ── write idempotency keys (resume_session / enqueue_message) ───────────

    /// Unique per test run so the process-wide map can't leak between tests.
    fn idem_params(key: &str) -> Value {
        json!({ "idempotencyKey": format!("{key}-{}", now_ms()) })
    }

    #[test]
    fn same_idempotency_key_runs_the_write_once() {
        let params = idem_params("dup-resume");
        let runs = std::cell::Cell::new(0);
        let once = || {
            runs.set(runs.get() + 1);
            Ok(json!({"pid": 4242}))
        };
        let first = idempotent_write("resume_session", &params, once).unwrap();
        let second = idempotent_write("resume_session", &params, once).unwrap();
        assert_eq!(runs.get(), 1, "the duplicate must not spawn a second turn");
        assert_eq!(first, second, "the duplicate gets the first reply verbatim");
    }

    #[test]
    fn different_idempotency_keys_both_run() {
        let runs = std::cell::Cell::new(0);
        let run_once = |k: &str| {
            let p = idem_params(k);
            idempotent_write("resume_session", &p, || {
                runs.set(runs.get() + 1);
                Ok(json!(null))
            })
            .unwrap();
        };
        run_once("distinct-a");
        run_once("distinct-b");
        assert_eq!(runs.get(), 2);
    }

    #[test]
    fn missing_idempotency_key_always_runs() {
        let params = json!({ "sessionId": "s" });
        let runs = std::cell::Cell::new(0);
        let bump = || {
            runs.set(runs.get() + 1);
            Ok(json!(null))
        };
        idempotent_write("resume_session", &params, bump).unwrap();
        idempotent_write("resume_session", &params, bump).unwrap();
        assert_eq!(runs.get(), 2, "no key = no dedup (older client builds)");
    }

    #[test]
    fn a_failed_write_stays_retryable() {
        let params = idem_params("failed-resume");
        let runs = std::cell::Cell::new(0);
        let boom = || {
            runs.set(runs.get() + 1);
            Err::<Value, String>("workspace gone".into())
        };
        assert!(idempotent_write("resume_session", &params, boom).is_err());
        assert!(idempotent_write("resume_session", &params, boom).is_err());
        assert_eq!(runs.get(), 2);
    }

    #[test]
    fn the_same_key_on_a_different_method_is_a_different_write() {
        let params = idem_params("shared-key");
        let runs = std::cell::Cell::new(0);
        let bump = || {
            runs.set(runs.get() + 1);
            Ok(json!(null))
        };
        idempotent_write("resume_session", &params, bump).unwrap();
        idempotent_write("enqueue_message", &params, bump).unwrap();
        assert_eq!(runs.get(), 2);
    }

    // ── spawn_session idempotent-resend dedup (Plan C desktop dedup) ──────────────

    #[test]
    fn dedup_unknown_id_is_none() {
        assert_eq!(spawned_session_pid("dedup-never-spawned-xyz"), None);
    }

    #[test]
    fn dedup_records_claude_but_not_codex() {
        // claude honors the phone-preassigned id (resp id == preassigned) → a
        // resend of the same id must find the prior pid and be deduped.
        record_if_dedupable(Some("dedup-claude-id"), Some("dedup-claude-id"), 111);
        assert_eq!(spawned_session_pid("dedup-claude-id"), Some(111));

        // codex mints its own thread id and ignores the preassigned one (resp id
        // != preassigned) → NOT dedupable, so a resend of the preassigned id must
        // not find a cached pid (it would return the wrong session otherwise).
        record_if_dedupable(
            Some("dedup-phone-preassigned"),
            Some("dedup-codex-real"),
            222,
        );
        assert_eq!(spawned_session_pid("dedup-phone-preassigned"), None);
    }

    // ── Plan A early submit-ack ──────────────────────────────────────────────────

    #[test]
    fn session_explain_reads_answer_for_unknown_ids() {
        // Malformed / unknown ids never touch the store: list is empty, get is
        // an error the phone can show, ask rejects before forking anything.
        let list = serve_request("session_explain_list", &json!({"sessionId": "../nope"})).unwrap();
        assert_eq!(list, json!([]));
        let err =
            serve_request("session_explain", &json!({"sessionId": "s", "id": "nope"})).unwrap_err();
        assert!(err.contains("no such explanation"), "{err}");
        let err = serve_request(
            "session_explain_ask",
            &json!({"sessionId": "s", "sessionPath": "/x.jsonl", "quote": "   ", "preset": "explain"}),
        )
        .unwrap_err();
        assert!(err.contains("nothing selected"), "{err}");
        assert!(serve_request("session_explain", &json!({}))
            .unwrap_err()
            .contains("sessionId"));
    }

    #[test]
    fn ackable_covers_writes_not_reads() {
        for m in [
            "spawn_session",
            "resume_session",
            "enqueue_message",
            "cancel_pending_message",
            "interrupt",
            "stop",
            "session_mark",
            "accept_tasks",
            "reopen_tasks",
            "task_profile_set",
            "subtasks_resume",
            "set_resume_settings",
            "session_explain_ask",
            "upload_attachment",
            "decision_answer",
        ] {
            assert!(is_ackable_method(m), "{m} should be ackable");
        }
        for m in ["pending_snapshot", "tail", "tail_delta", "wiki_list", "subtasks_recovery", ""] {
            assert!(!is_ackable_method(m), "{m} should not be ackable");
        }
    }

    #[test]
    fn sources_config_returns_source_list() {
        // The mobile launcher restricts its tool selector to these entries, so
        // the method must return an array of {name, enabled, available}.
        let v = serve_request("sources_config", &serde_json::json!({})).unwrap();
        let arr = v.as_array().expect("sources_config returns an array");
        assert!(
            arr.iter().any(|s| s["name"] == serde_json::json!("codex")),
            "codex source must be present in the config: {v}"
        );
        for s in arr {
            assert!(s["name"].is_string(), "each entry has a name: {s}");
            assert!(s["enabled"].is_boolean(), "each entry has enabled: {s}");
            assert!(s["available"].is_boolean(), "each entry has available: {s}");
        }
    }

    #[test]
    fn ack_frame_carries_event_and_req_id() {
        let f = ack_frame(&json!("abc-7"));
        assert_eq!(f["event"], "ack");
        assert_eq!(f["req_id"], "abc-7");
    }

    // ── decision_answer idempotent-resend dedup (weak network answer resend dedup) ──

    #[test]
    fn decision_answer_dedup_primitive_records_and_isolates() {
        // Before recording, an id is not a dedup hit; after recording it is, and an
        // unrelated id is unaffected. This is the primitive the resend safety rests
        // on — a no-op stub (record does nothing) fails the middle assertion.
        let id = "dedup-decision-primitive-1";
        assert!(!decision_already_answered(id));
        record_decision_answered(id);
        assert!(decision_already_answered(id));
        assert!(!decision_already_answered(
            "dedup-decision-primitive-unrelated"
        ));
    }

    // ── resume_session idempotent-resend dedup (weak network double-run resend dedup) ──

    #[test]
    fn resume_dedup_primitive_records_and_isolates() {
        // A `resume_session` is an ackable write; on a lost ack the phone resends
        // it, and without dedup the second resend launches a *second* `claude`
        // turn on the same session (the two-roots double-submit we diagnosed).
        // Before recording, a session is not a dedup hit; after recording it is,
        // and an unrelated session is unaffected. The P1 no-op stub fails the
        // middle assertion (it always reports "not recently dispatched").
        let id = "dedup-resume-primitive-1";
        assert!(!resume_recently_dispatched(id));
        record_resume_dispatched(id);
        assert!(
            resume_recently_dispatched(id),
            "a resume dispatched this window must be a dedup hit"
        );
        assert!(!resume_recently_dispatched(
            "dedup-resume-primitive-unrelated"
        ));
    }

    #[test]
    fn resume_dedup_key_distinguishes_prompt_not_just_session() {
        // The key must catch an identical resend (same session + same prompt) yet
        // let a genuine follow-up (same session, different prompt) through — else
        // a fast second message would be silently swallowed. Guards against a
        // regression that keys on session_id alone.
        let sess = "resume-key-sess-A";
        let resend = resume_dedup_key(sess, "同样的内容");
        let same = resume_dedup_key(sess, "同样的内容");
        let follow_up = resume_dedup_key(sess, "另一条不同的消息");
        record_resume_dispatched(&resend);
        assert!(
            resume_recently_dispatched(&same),
            "an identical resend must be deduped"
        );
        assert!(
            !resume_recently_dispatched(&follow_up),
            "a different follow-up prompt on the same session is a new turn, not a resend"
        );
    }

    #[test]
    fn decision_answer_resend_short_circuits_to_ok() {
        // The phone resends the answer req when a reply frame is lost. Once the
        // first answer was delivered (recorded), the resend must short-circuit to
        // Ok — NOT fall through to deliver → write_response's "no pending request"
        // Err (which a no-op dedup stub would surface, failing this test).
        let id = "dedup-decision-resend-2";
        record_decision_answered(id);
        let params = json!({ "kind": "elicitation", "id": id, "answers": {} });
        assert!(
            serve_decision_answer(&params).is_ok(),
            "a resend of an already-delivered answer must be an idempotent Ok"
        );
    }

    #[test]
    fn dedup_ignores_blank_preassigned() {
        record_if_dedupable(Some("   "), Some("whatever"), 333);
        record_if_dedupable(None, Some("whatever"), 333);
        // Nothing recorded under a blank/None key — spawned_session_pid("") stays None.
        assert_eq!(spawned_session_pid(""), None);
    }

    #[test]
    fn tail_delta_stops_offset_at_last_newline() {
        // Watcher/poll fires mid-flush: "A\n" is complete, record 2 is partial.
        // newOffset must stop at the newline (8), not jump to EOF, or the client
        // resumes past the half-written record and loses it forever.
        let tmp = std::env::temp_dir().join(format!(
            "fleet-tail-delta-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::write(&tmp, b"{\"i\":1}\n{\"i\":2,\"partia").unwrap();
        let p = tmp.to_str().unwrap();

        let out = serve_tail_delta(&json!({ "path": p, "offset": 0 })).unwrap();
        assert_eq!(
            out["lines"].as_array().unwrap().len(),
            1,
            "only complete line"
        );
        let new_offset = out["newOffset"].as_u64().unwrap();
        assert_eq!(new_offset, 8, "offset stops at last newline, not EOF");

        // Rest of record 2 plus record 3 land; resuming from new_offset recovers both.
        fs::write(&tmp, b"{\"i\":1}\n{\"i\":2,\"partial\":true}\n{\"i\":3}\n").unwrap();
        let out2 = serve_tail_delta(&json!({ "path": p, "offset": new_offset })).unwrap();
        assert_eq!(
            out2["lines"].as_array().unwrap().len(),
            2,
            "record 2 recovered and record 3 read"
        );
        fs::remove_file(&tmp).ok();
    }

    #[test]
    fn tail_delta_annotates_fleet_events() {
        // A watch fire appended while the session is open must arrive already
        // tagged, or the live view draws the whole capture as a user bubble.
        let tmp = std::env::temp_dir().join(format!(
            "fleet-tail-event-{}-{}.jsonl",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let prompt = "你注册的 Fleet watch `w9` 触发了——等待的条件已满足。\n\n---\nRUNNING\n\n---\n（这是 Fleet watch 在后台轮询到条件后自动 resume 本会话的，不是用户消息。）";
        let line = json!({"type":"user","message":{"role":"user","content":prompt}});
        fs::write(&tmp, format!("{line}\n")).unwrap();
        let out = serve_tail_delta(&json!({ "path": tmp.to_str().unwrap(), "offset": 0 })).unwrap();
        let lines = out["lines"].as_array().unwrap();
        assert_eq!(lines[0]["fleetEvent"]["kind"], json!("watch"));
        assert_eq!(lines[0]["fleetEvent"]["id"], json!("w9"));
        fs::remove_file(&tmp).ok();
    }

    fn with_temp_home<F: FnOnce()>(f: F) {
        // `_with`, so the name is minted under the lock: `{pid}-{nanos}` is
        // only unique because the lock serialises the two tests racing to
        // build it. And a guard rather than a hand-rolled restore, because an
        // assert inside `f` unwinds past any restore written after the call.
        let guard = crate::paths::fleet_home_guard_with(|| {
            let tmp = std::env::temp_dir().join(format!(
                "fleet-mobile-relay-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_nanos()
            ));
            let _ = fs::create_dir_all(&tmp);
            tmp
        });
        let tmp = guard.home().to_path_buf();
        f();
        drop(guard);
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn resource_methods_list_and_refuse_vanished_ids() {
        with_temp_home(|| {
            crate::resource_queue::set_capacity("gpu", 2).unwrap();
            let snap = serve_request("resource_list", &json!({})).unwrap();
            assert_eq!(snap["resources"][0]["name"], "gpu");
            assert_eq!(snap["resources"][0]["capacity"], 2);
            assert_eq!(snap["queue"], json!([]));

            // A request that already ran or was cancelled by another agent in
            // the channel: an error the phone can show, never a panic.
            let err = serve_request("resource_cancel", &json!({ "id": "gone" })).unwrap_err();
            assert!(err.contains("gone"), "{err}");
            let err = serve_request(
                "resource_move",
                &json!({ "id": "gone", "target": { "index": 1 } }),
            )
            .unwrap_err();
            assert!(err.contains("gone"), "{err}");

            assert!(serve_request("resource_cancel", &json!({})).is_err());
            assert!(serve_request("resource_move", &json!({ "id": "x" })).is_err());
            let err = serve_request(
                "resource_move",
                &json!({ "id": "x", "target": { "sideways": 1 } }),
            )
            .unwrap_err();
            assert!(err.contains("bad resource_move target"), "{err}");

            let h = serve_request("resource_history", &json!({ "resource": "gpu" })).unwrap();
            assert_eq!(h["events"][0]["kind"], "capacity_set");
            assert_eq!(h["events"][0]["capacity"], 2);
            assert!(serve_request("resource_history", &json!({ "limit": "x" })).is_err());
        });
    }

    #[test]
    fn resource_lease_release_frees_a_lease_and_refuses_anything_else() {
        with_temp_home(|| {
            use crate::resource_queue::lease::{self, LeaseSpec};
            let spec = |session: &str| LeaseSpec {
                session_id: session.into(),
                needs: [("board".to_string(), 1)].into_iter().collect(),
                priority: Default::default(),
                after_ms: None,
                note: Some("flash firmware".into()),
                workspace: None,
            };
            let held = lease::take(&spec("sess-a")).unwrap();
            let lease::LeaseStatus::Held { lease: a, .. } = held else { panic!("{held:?}") };
            let queued = lease::queue(&spec("sess-b")).unwrap();
            assert!(matches!(queued, lease::LeaseStatus::Queued { .. }), "{queued:?}");

            // Released on A's behalf: the board goes straight to B.
            let snap = serve_request("resource_lease_release", &json!({ "id": a.id })).unwrap();
            assert_eq!(snap["holders"].as_array().unwrap().len(), 1, "{snap}");
            assert_eq!(snap["holders"][0]["sessionId"], "sess-b");
            assert_eq!(snap["holders"][0]["kind"], "lease");
            let h = serve_request("resource_history", &json!({ "requestId": a.id })).unwrap();
            assert_eq!(h["events"][0]["kind"], "kicked", "{h}");

            // Not a lease (or gone): refused, nothing changes.
            let err = serve_request("resource_lease_release", &json!({ "id": a.id })).unwrap_err();
            assert!(err.contains("no lease"), "{err}");
            assert!(serve_request("resource_lease_release", &json!({})).is_err());
        });
    }

    /// Park a fleet__ask card for a session whose transcript says Fleet launched
    /// it, and point the CLI resolution at a recorder — so a resume, if one
    /// happens, is observable and lands on a harmless binary instead of a real
    /// `claude`.
    fn park_a_card(home: &std::path::Path, id: &str, resume_log: &std::path::Path) {
        let workspace = home.join("ws");
        let projects = home.join(".claude").join("projects").join("p");
        fs::create_dir_all(&workspace).unwrap();
        fs::create_dir_all(&projects).unwrap();
        fs::write(
            projects.join("sess-mob.jsonl"),
            format!(
                "{{\"type\":\"user\",\"entrypoint\":\"{}\",\"cwd\":\"{}\"}}\n",
                crate::session_launch::NEW_SESSION_ENTRYPOINT,
                workspace.display()
            ),
        )
        .unwrap();

        let recorder = home.join("claude-recorder");
        fs::write(
            &recorder,
            format!("#!/bin/sh\necho resumed >> {}\n", resume_log.display()),
        )
        .unwrap();
        #[cfg(unix)]
        {
            let mut perms = fs::metadata(&recorder).unwrap().permissions();
            std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
            fs::set_permissions(&recorder, perms).unwrap();
        }
        fs::create_dir_all(home.join(".fleet")).unwrap();
        fs::write(
            home.join(".fleet").join("claude-binary.json"),
            serde_json::json!({ "override_path": recorder.to_string_lossy() }).to_string(),
        )
        .unwrap();

        let req = crate::mcp_ipc::FleetAskRequest {
            id: id.to_string(),
            session_id: "sess-mob".into(),
            workspace_name: "ws".into(),
            ai_title: None,
            task: None,
            timestamp: "2026-07-14T00:00:00Z".into(),
            parked: false,
            review_docs: vec![],
            task_complete: false,
            questions: vec![crate::mcp_ipc::FleetAskQuestion {
                question: "保留兼容？".into(),
                header: "兼容".into(),
                multi_select: false,
                options: vec![],
                html: None,
                form_fields: vec![],
                images: vec![],
            }],
        };
        crate::parked::park(
            id,
            crate::parked::ParkedKind::FleetAsk,
            "sess-mob",
            workspace.to_str().unwrap(),
            &req,
        )
        .unwrap();
    }

    /// Answering a parked card **from the phone** has to do what answering it on
    /// the desktop does: wake the session up. The mobile relay used to write the
    /// response straight into the channel's `<id>.response.json` — but a parked
    /// card has no producer left polling that file, so the answer would land in
    /// an orphan file, the session would never resume, and the card would sit on
    /// the phone forever looking answered-but-stuck.
    #[test]
    fn a_phone_answer_to_a_parked_card_resumes_the_session() {
        let _guard = fleet_home_lock();
        let home = std::env::temp_dir().join(format!(
            "fleet-mobile-parked-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&home).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by fleet_home_lock.
        unsafe { std::env::set_var("FLEET_HOME", &home) };

        let resume_log = home.join("resumed.txt");
        park_a_card(&home, "card-mob", &resume_log);

        handle_answer(&serde_json::json!({
            "kind": "fleet-ask",
            "id": "card-mob",
            "answers": { "保留兼容？": "保留" },
            "cancelled": false
        }))
        .unwrap();

        // The session was woken up...
        let resumed = (0..50).any(|_| {
            if resume_log.is_file() {
                return true;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            false
        });
        assert!(resumed, "a phone answer must resume the parked session");

        // ...the card is resolved...
        assert!(
            !crate::parked::is_parked("card-mob"),
            "an answered card must not stay parked, or it would resume twice"
        );

        // ...and no orphan response file was left behind for nobody to read.
        let orphan = home
            .join(".fleet")
            .join("fleet-ask")
            .join("card-mob.response.json");
        assert!(
            !orphan.is_file(),
            "the answer must not be filed for a producer that no longer exists"
        );

        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = fs::remove_dir_all(&home);
    }

    /// A download must not be refused for being big. The whole-file form keeps
    /// its single-frame ceiling — that one feeds previews, which have to fit in
    /// memory anyway — but asking by `offset` walks the file in bounded chunks,
    /// which is the only way a phone ever gets a rendered video.
    #[test]
    fn ranged_artifact_blob_serves_a_file_over_the_whole_file_ceiling() {
        let _guard = crate::session::fleet_home_lock();
        let home =
            std::env::temp_dir().join(format!("fleet-artifact-range-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        fs::create_dir_all(&home).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by fleet_home_lock.
        unsafe { std::env::set_var("FLEET_HOME", &home) };

        let total = MAX_ARTIFACT_FRAME_BYTES + 4096;
        let src = home.join("render.mp4");
        fs::write(&src, vec![7u8; total as usize]).unwrap();
        let artifact = crate::artifacts::add(&src, None, None, &home, None).unwrap();

        // Whole-file: still refused, and the message points at the way out.
        let err = serve_artifact_blob(&json!({ "id": artifact.id })).unwrap_err();
        assert!(
            err.contains("offset"),
            "the refusal must name the ranged form: {err}"
        );

        // Ranged: served, clamped to the store's chunk cap, and self-describing
        // enough to drive the next request without consulting `artifact_list`.
        let first = serve_artifact_blob(&json!({ "id": artifact.id, "offset": 0 })).unwrap();
        assert_eq!(first["offset"], json!(0));
        assert_eq!(first["totalSize"], json!(total));
        let served = first["length"].as_u64().unwrap();
        assert_eq!(served, crate::artifacts::MAX_RANGE_CHUNK);

        // The tail chunk closes the file out exactly — no short read, no overrun.
        let mut at = served;
        while at < total {
            let next = serve_artifact_blob(&json!({ "id": artifact.id, "offset": at })).unwrap();
            assert_eq!(next["offset"].as_u64().unwrap(), at);
            at += next["length"].as_u64().unwrap();
        }
        assert_eq!(at, total);

        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = fs::remove_dir_all(&home);
    }

    /// The phone's snapshot *replaces* its card list (see `refreshPending` in
    /// mobile-web's App.tsx), so a card missing from it is a card that vanishes
    /// from the phone on the next reconcile. A parked card is still pending —
    /// it just lives in the parked store — and must show up here, flagged, or
    /// the timeout would still make the question disappear, only on mobile.
    #[test]
    fn the_phone_snapshot_carries_parked_cards_flagged() {
        let _guard = fleet_home_lock();
        let home = std::env::temp_dir().join(format!(
            "fleet-mobile-snap-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&home).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by fleet_home_lock.
        unsafe { std::env::set_var("FLEET_HOME", &home) };

        park_a_card(&home, "card-snap", &home.join("unused.txt"));
        let snap = serve_request("pending_snapshot", &serde_json::json!({})).unwrap();

        let asks = snap["fleetAsk"].as_array().expect("fleetAsk list");
        assert_eq!(
            asks.len(),
            1,
            "the parked card must still be pending: {snap}"
        );
        assert_eq!(asks[0]["id"], serde_json::json!("card-snap"));
        assert_eq!(
            asks[0]["parked"],
            serde_json::json!(true),
            "the phone needs the flag to badge the card as paused"
        );
        assert_eq!(
            asks[0]["questions"][0]["question"],
            serde_json::json!("保留兼容？"),
            "the question itself has to survive the trip"
        );

        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = fs::remove_dir_all(&home);
    }

    /// Every snapshot must say who served it. The relay broadcasts each client
    /// request to every agent in the channel and the phone keeps the first
    /// reply, so without this stamp a stray agent's empty list is
    /// indistinguishable from the desktop's — which is exactly how the phone's
    /// cards got blanked (see `agent_fingerprint`). `home` is the field that
    /// exposes the impostor, so assert it points at the home in force.
    #[test]
    fn the_phone_snapshot_says_which_agent_served_it() {
        with_temp_home(|| {
            let snap = serve_request("pending_snapshot", &serde_json::json!({})).unwrap();
            let agent = &snap["agent"];
            assert!(
                agent.is_object(),
                "the reply must carry an agent fingerprint: {snap}"
            );
            assert_eq!(agent["pid"], serde_json::json!(std::process::id()));
            assert_eq!(agent["ver"], serde_json::json!(env!("CARGO_PKG_VERSION")));
            assert!(
                agent["host"].as_str().is_some_and(|h| !h.is_empty()),
                "host must be populated: {agent}"
            );
            assert_eq!(
                agent["home"],
                serde_json::json!(crate::session::real_home_dir()
                    .unwrap()
                    .display()
                    .to_string()),
                "home has to be the tree this process actually reads — that is what \
                 identifies a serve running on a redirected FLEET_HOME"
            );
        });
    }

    /// A test process must never present the user's real pairing secret to the
    /// relay. Two shapes did exactly that on 2026-08-21, both out of one
    /// `cargo test --workspace`:
    ///
    /// * the lib test binary itself — `config_roundtrip_and_default` saves an
    ///   enabled config under a temp `FLEET_HOME`, `save_config` spawns the ws
    ///   thread, and that thread outlives the temp home. `ws_run_loop` reloads
    ///   the config each pass, so its next pass read the *real*
    ///   `~/.fleet/mobile-relay.json` and joined the production channel for the
    ///   rest of the binary's life (~20s, matching the relay's join/left log).
    /// * `fleet serve` started as an integration-test child — `hooks_server`
    ///   calls `ensure_ws_client` unconditionally.
    ///
    /// Hence two conditions, not one: `cfg!(test)` catches the first shape, and
    /// `FLEET_HOME` (set only ever by test isolation — verified across the repo)
    /// catches the second, which is a plain non-test build.
    #[test]
    fn isolated_e2e_join_requires_a_secret_distinct_from_the_real_one() {
        assert!(isolated_secret_is_distinct("abc", "def"));
        assert!(isolated_secret_is_distinct("abc", ""));
        assert!(!isolated_secret_is_distinct("abc", "abc"));
        assert!(!isolated_secret_is_distinct("", "def"));
        assert!(!isolated_e2e_join_allowed(), "test builds never take the e2e opt-in");
    }

    #[test]
    fn a_test_process_must_never_join_the_pairing_channel() {
        use std::ffi::OsStr;
        assert!(
            join_block_reason(true, None).is_some(),
            "a lib test binary must be refused even with no FLEET_HOME — that is \
             the shape whose ws thread outlived its temp home and reconnected \
             with the user's real secret"
        );
        assert!(
            join_block_reason(false, Some(OsStr::new("/tmp/fleet-home-xyz"))).is_some(),
            "a non-test build running under a redirected FLEET_HOME is test \
             isolation (integration tests spawn `fleet serve` that way), so it \
             must not present itself as the desktop"
        );
        assert_eq!(
            join_block_reason(false, None),
            None,
            "the real desktop / a real `fleet serve` must still join"
        );
        assert_eq!(
            join_block_reason(false, Some(OsStr::new(""))),
            None,
            "an empty FLEET_HOME means 'unset' everywhere else (real_home_dir \
             falls through to the passwd entry), so it must not block here either"
        );
    }

    #[test]
    fn config_roundtrip_and_default() {
        with_temp_home(|| {
            let cfg = load_config();
            assert!(!cfg.enabled);
            // Region-derived: the mainland host in CN, DEFAULT_RELAY_URL elsewhere.
            assert_eq!(
                cfg.relay_url,
                crate::relay_region::region_default_relay_url()
            );
            assert!(cfg.secret.is_empty());

            let cfg = MobileRelayConfig {
                enabled: true,
                relay_url: "https://relay.example.com".into(),
                secret: generate_secret(),
            };
            save_config(&cfg).unwrap();
            let loaded = load_config();
            assert_eq!(loaded, cfg);

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = fs::metadata(config_path().unwrap())
                    .unwrap()
                    .permissions()
                    .mode();
                assert_eq!(mode & 0o777, 0o600, "secret file must be 0600");
            }
        });
    }

    #[test]
    fn stored_relay_url_survives_the_region_default() {
        with_temp_home(|| {
            // A user-set host must never be rewritten by region detection — the
            // region only decides what an *absent* value defaults to.
            let cfg = MobileRelayConfig {
                enabled: true,
                relay_url: crate::relay_region::RELAY_URL_CN.into(),
                secret: generate_secret(),
            };
            save_config(&cfg).unwrap();
            assert_eq!(load_config().relay_url, crate::relay_region::RELAY_URL_CN);

            // A config file predating the field falls back to the region default.
            let p = config_path().unwrap();
            fs::write(&p, r#"{"enabled":true,"secret":"s"}"#).unwrap();
            assert_eq!(
                load_config().relay_url,
                crate::relay_region::region_default_relay_url()
            );
        });
    }

    #[test]
    fn secret_generation_and_pairing_url() {
        let a = generate_secret();
        let b = generate_secret();
        assert_eq!(a.len(), 64);
        assert_ne!(a, b);
        let cfg = MobileRelayConfig {
            enabled: true,
            relay_url: "https://relay.example.com/".into(),
            secret: "s".repeat(64),
        };
        assert_eq!(
            pairing_url(&cfg, None),
            format!("https://relay.example.com/#k={}", "s".repeat(64))
        );
        // A valid lang rides in the fragment after the secret.
        assert_eq!(
            pairing_url(&cfg, Some("zh")),
            format!("https://relay.example.com/#k={}&lang=zh", "s".repeat(64))
        );
        // Unknown languages are dropped rather than trusted verbatim.
        assert_eq!(
            pairing_url(&cfg, Some("fr")),
            format!("https://relay.example.com/#k={}", "s".repeat(64))
        );
    }

    #[test]
    fn ws_url_derivation() {
        assert_eq!(
            ws_url("https://relay.example.com"),
            "wss://relay.example.com/ws"
        );
        assert_eq!(
            ws_url("https://relay.example.com/"),
            "wss://relay.example.com/ws"
        );
        assert_eq!(ws_url("http://127.0.0.1:18080"), "ws://127.0.0.1:18080/ws");
    }

    fn fleet_subdir(name: &str) -> PathBuf {
        let d = crate::session::get_fleet_dir().unwrap().join(name);
        fs::create_dir_all(&d).unwrap();
        d
    }

    /// Seed a live pending request file so `write_response`'s existence
    /// precheck passes — mirrors a real decision whose producer is still
    /// waiting. Content is irrelevant (the precheck only tests existence).
    fn seed_request(dir: &std::path::Path, id: &str) {
        fs::write(dir.join(format!("{id}.json")), "{}").unwrap();
    }

    fn read_json(p: &std::path::Path) -> Value {
        let raw = fs::read_to_string(p)
            .unwrap_or_else(|e| panic!("expected response file at {}: {e}", p.display()));
        serde_json::from_str(&raw).unwrap()
    }

    #[test]
    fn answer_guard_writes_response_file() {
        with_temp_home(|| {
            let dir = fleet_subdir("guard");
            seed_request(&dir, "g1");
            seed_request(&dir, "g2");
            handle_client_payload(&json!({
                "event": "answer", "kind": "guard", "id": "g1",
                "allow": false, "reason": "危险命令"
            }));
            let v = read_json(&dir.join("g1.response.json"));
            assert_eq!(v["decision"], "block");
            assert_eq!(v["reason"], "危险命令");

            handle_client_payload(&json!({
                "event": "answer", "kind": "guard", "id": "g2", "allow": true
            }));
            let v = read_json(&dir.join("g2.response.json"));
            assert_eq!(v["decision"], "allow");
        });
    }

    #[test]
    fn answer_unknown_id_writes_no_orphan_response() {
        // Regression: answering an id with no live pending request must not
        // write an orphan response file (and the HTTP layer maps the resulting
        // "no pending request" error to 404, not a raw 500). See the
        // `write_response` existence precheck across the six decision channels.
        with_temp_home(|| {
            let dir = fleet_subdir("guard");
            // Deliberately NOT seeded — no request file for "ghost".
            handle_client_payload(&json!({
                "event": "answer", "kind": "guard", "id": "ghost", "allow": true
            }));
            assert!(
                !dir.join("ghost.response.json").exists(),
                "responding to an unknown id must not write an orphan response file"
            );
        });
    }

    #[test]
    fn answer_elicitation_writes_response_file() {
        with_temp_home(|| {
            let dir = fleet_subdir("elicitation");
            seed_request(&dir, "e1");
            handle_client_payload(&json!({
                "event": "answer", "kind": "elicitation", "id": "e1",
                "declined": false,
                "answers": { "选哪个？": "方案 A" }
            }));
            let v = read_json(&dir.join("e1.response.json"));
            assert_eq!(v["declined"], false);
            assert_eq!(v["answers"]["选哪个？"], "方案 A");
        });
    }

    #[test]
    fn answer_fleet_ask_writes_response_file() {
        with_temp_home(|| {
            let dir = fleet_subdir("fleet-ask");
            seed_request(&dir, "f1");
            handle_client_payload(&json!({
                "event": "answer", "kind": "fleet-ask", "id": "f1",
                "cancelled": false,
                "answers": { "q": "opt", "field_a": "42" }
            }));
            let v = read_json(&dir.join("f1.response.json"));
            assert_eq!(v["cancelled"], false);
            assert_eq!(v["answers"]["field_a"], "42");
        });
    }

    #[test]
    fn answer_plan_approval_writes_response_file() {
        with_temp_home(|| {
            let dir = fleet_subdir("plan-approval");
            seed_request(&dir, "p1");
            handle_client_payload(&json!({
                "event": "answer", "kind": "plan-approval", "id": "p1",
                "decision": "reject", "feedback": "改一下再来"
            }));
            let v = read_json(&dir.join("p1.response.json"));
            assert_eq!(v["decision"], "reject");
            assert_eq!(v["feedback"], "改一下再来");
        });
    }

    #[test]
    fn answer_permission_prompt_writes_response_file() {
        with_temp_home(|| {
            let dir = fleet_subdir("permission-prompt");
            seed_request(&dir, "pp1");
            handle_client_payload(&json!({
                "event": "answer", "kind": "permission-prompt", "id": "pp1",
                "allow": true
            }));
            let v = read_json(&dir.join("pp1.response.json"));
            assert_eq!(v["decision"], "allow");
        });
    }

    #[test]
    fn answer_permission_prompt_always_allow_writes_always_allow() {
        with_temp_home(|| {
            let dir = fleet_subdir("permission-prompt");
            seed_request(&dir, "pp2");
            handle_client_payload(&json!({
                "event": "answer", "kind": "permission-prompt", "id": "pp2",
                "allow": true, "alwaysAllow": true
            }));
            let v = read_json(&dir.join("pp2.response.json"));
            assert_eq!(v["decision"], "always_allow");
            assert!(v.get("alwaysAllowServer").is_none(), "one tool by default: {v}");

            seed_request(&dir, "pp3");
            handle_client_payload(&json!({
                "event": "answer", "kind": "permission-prompt", "id": "pp3",
                "allow": true, "alwaysAllow": true, "alwaysAllowServer": true
            }));
            let v = read_json(&dir.join("pp3.response.json"));
            assert_eq!(v["decision"], "always_allow");
            assert_eq!(v["alwaysAllowServer"], true);
        });
    }

    #[test]
    fn answer_a2ui_render_writes_response_file() {
        with_temp_home(|| {
            let dir = fleet_subdir("fleet-render-a2ui");
            seed_request(&dir, "a1");
            seed_request(&dir, "a2");
            handle_client_payload(&json!({
                "event": "answer", "kind": "a2ui-render", "id": "a1",
                "cancelled": false, "actionName": "submit",
                "actionContext": { "score": "7" }
            }));
            let v = read_json(&dir.join("a1.response.json"));
            assert_eq!(v["cancelled"], false);
            assert_eq!(v["actionName"], "submit");
            assert_eq!(v["actionContext"]["score"], "7");

            handle_client_payload(&json!({
                "event": "answer", "kind": "a2ui-render", "id": "a2",
                "cancelled": true
            }));
            let v = read_json(&dir.join("a2.response.json"));
            assert_eq!(v["cancelled"], true);
            assert!(v.get("actionName").is_none());
        });
    }

    #[test]
    fn pending_snapshot_includes_a2ui_render() {
        with_temp_home(|| {
            let dir = fleet_subdir("fleet-render-a2ui");
            fs::write(
                dir.join("a9.json"),
                serde_json::to_string(&json!({
                    "id": "a9", "sessionId": "s1", "workspaceName": "demo",
                    "timestamp": "2026-07-12T10:00:00Z",
                    "messageTree": { "surfaceUpdate": { "surfaceId": "x" } }
                }))
                .unwrap(),
            )
            .unwrap();
            let reply = handle_client_payload(&json!({
                "event": "req", "req_id": "r2", "method": "pending_snapshot"
            }))
            .expect("pending_snapshot must produce a reply");
            let list = reply["data"]["a2uiRender"]
                .as_array()
                .expect("a2uiRender list");
            assert_eq!(list.len(), 1);
            assert_eq!(list[0]["id"], "a9");
        });
    }

    #[test]
    fn request_pending_snapshot_returns_reply() {
        with_temp_home(|| {
            let dir = fleet_subdir("guard");
            fs::write(
                dir.join("g9.json"),
                serde_json::to_string(&json!({
                    "id": "g9", "sessionId": "s1", "workspaceName": "demo",
                    "toolName": "Bash", "command": "rm -rf /tmp/x",
                    "commandSummary": "rm", "riskTags": [], "timestamp": "2026-07-12T10:00:00Z"
                }))
                .unwrap(),
            )
            .unwrap();
            let reply = handle_client_payload(&json!({
                "event": "req", "req_id": "r1", "method": "pending_snapshot"
            }))
            .expect("pending_snapshot must produce a reply");
            assert_eq!(reply["event"], "reply");
            assert_eq!(reply["req_id"], "r1");
            assert_eq!(reply["ok"], true);
            let guards = reply["data"]["guard"].as_array().expect("guard list");
            assert_eq!(guards.len(), 1);
            assert_eq!(guards[0]["id"], "g9");
        });
    }

    /// Issue a `req` payload and unwrap the ok reply's `data`.
    fn request_ok(method: &str, params: Value) -> Value {
        let reply = handle_client_payload(&json!({
            "event": "req", "req_id": "r", "method": method, "params": params
        }))
        .unwrap_or_else(|| panic!("{method} must produce a reply"));
        assert_eq!(reply["ok"], true, "{method} failed: {}", reply["error"]);
        reply["data"].clone()
    }

    /// Write a jsonl transcript under the temp FLEET_HOME and return its path.
    fn write_jsonl(name: &str, lines: &[Value]) -> String {
        let dir = crate::session::real_home_dir().unwrap().join("transcripts");
        fs::create_dir_all(&dir).unwrap();
        let p = dir.join(name);
        let body: String = lines.iter().map(|l| format!("{l}\n")).collect();
        fs::write(&p, body).unwrap();
        p.to_string_lossy().to_string()
    }

    #[test]
    fn request_tail_returns_last_n_messages() {
        with_temp_home(|| {
            let path = write_jsonl(
                "t1.jsonl",
                &[
                    json!({"type":"user","message":{"content":"one"}}),
                    json!({"type":"assistant","message":{"content":"two"}}),
                    json!({"type":"user","message":{"content":"three"}}),
                ],
            );
            let data = request_ok("tail", json!({"path": path, "n": 2}));
            let msgs = data.as_array().expect("array");
            assert_eq!(msgs.len(), 2);
            assert_eq!(msgs[0]["message"]["content"], "two");
            assert_eq!(msgs[1]["message"]["content"], "three");

            // n larger than the file returns everything.
            let data = request_ok("tail", json!({"path": path, "n": 99}));
            assert_eq!(data.as_array().unwrap().len(), 3);
        });
    }

    /// A record carrying an embedded screenshot and a whole file's contents —
    /// the shape that made one real session's `tail` reply 2.4 MB (1.7 MB even
    /// after gzip, because base64 doesn't compress). The mobile client renders
    /// none of it: `toolUseResult` isn't in its `RawMessage` at all, and an
    /// `image` block renders as the literal string "[Image]".
    fn fat_record() -> Value {
        let blob = "A".repeat(4096); // stands in for base64 image data
        json!({
            "type": "user",
            "uuid": "u-fat",
            "timestamp": "2026-07-13T00:00:00Z",
            "parentUuid": "u-prev",
            "sessionId": "s-1",
            "cwd": "/some/very/long/workspace/path",
            "entrypoint": "cli",
            "message": {
                "role": "user",
                "content": [
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png",
                                                 "data": blob.clone()}},
                    {"type": "text", "text": "look at this"},
                    {"type": "tool_use", "id": "tu1", "name": "Read",
                     "input": {"file_path": "/a/b.rs", "offset": 1, "limit": 2000,
                               "junk": blob.clone()}}
                ],
                "usage": {"input_tokens": 1, "output_tokens": 2}
            },
            "toolUseResult": { "file": { "content": blob.clone() }, "stdout": blob }
        })
    }

    /// The `tail` reply must carry only what the mobile `RawMessage` declares.
    /// Shipping the raw records means the phone downloads megabytes of base64
    /// it decodes and then throws away — the "task detail takes forever / times
    /// out" bug (mobile `tail` runs on the default 15s timeout).
    #[test]
    fn request_tail_slims_payload_to_rendered_fields() {
        with_temp_home(|| {
            let path = write_jsonl("fat.jsonl", &[fat_record()]);
            let data = request_ok("tail", json!({"path": path, "n": 10}));
            let msgs = data.as_array().expect("array");
            assert_eq!(msgs.len(), 1);
            let m = &msgs[0];

            // Dropped: never referenced by the mobile client.
            assert!(
                m.get("toolUseResult").is_none(),
                "toolUseResult must be stripped"
            );
            assert!(m.get("cwd").is_none(), "cwd must be stripped");
            assert!(m.get("sessionId").is_none(), "sessionId must be stripped");
            assert!(m.get("parentUuid").is_none(), "parentUuid must be stripped");
            // usage survives trimmed to the two rendered counters (per-turn line).
            assert_eq!(
                m["message"]["usage"],
                json!({"input_tokens": 1, "output_tokens": 2})
            );

            // Kept: the RawMessage field set the UI actually reads.
            assert_eq!(m["type"], "user");
            assert_eq!(m["uuid"], "u-fat", "uuid drives appendUnique dedup");
            assert_eq!(m["timestamp"], "2026-07-13T00:00:00Z");
            assert_eq!(m["message"]["role"], "user");

            let blocks = m["message"]["content"].as_array().expect("content blocks");
            assert_eq!(blocks.len(), 3, "block count preserved");
            // image: type kept (renders as "[Image]"), base64 payload dropped
            assert_eq!(blocks[0]["type"], "image");
            assert!(
                blocks[0].get("source").is_none(),
                "image base64 must be stripped"
            );
            // text: kept verbatim
            assert_eq!(blocks[1]["text"], "look at this");
            // tool_use: only the fields the tool chip shows
            assert_eq!(blocks[2]["name"], "Read");
            assert_eq!(blocks[2]["input"]["file_path"], "/a/b.rs");
            assert!(
                blocks[2]["input"].get("junk").is_none(),
                "unused input must be stripped"
            );

            // The whole point: the fat record collapses to a fraction of its size.
            let raw = fat_record().to_string().len();
            let slim = m.to_string().len();
            assert!(
                slim * 20 < raw,
                "slim ({slim}B) must be far smaller than raw ({raw}B)"
            );
        });
    }

    /// The collapsed tool chip labels `Bash` / `Agent` from the model-written
    /// `description` (mobile `toolSummary`, mirroring the desktop's
    /// `ToolUseBlock`: "Bash's raw command is often a long escaped grep, and
    /// Agent has no compact field"). `description` is not one of the
    /// `TOOL_SUMMARY_FIELDS` the loop falls back on, so it has to ride the input
    /// whitelist explicitly — without it every Agent chip in a session reads the
    /// same bare "Agent" and the reader cannot tell the subagents apart.
    ///
    /// The Agent tool's bulky siblings (`prompt`, and any other unlisted key)
    /// must still be stripped: the point is a chip label, not the task brief.
    #[test]
    fn request_tail_keeps_the_description_that_labels_the_chip() {
        with_temp_home(|| {
            let path = write_jsonl(
                "agentcall.jsonl",
                &[json!({
                    "type": "assistant",
                    "uuid": "u-agent",
                    "timestamp": "2026-08-28T00:00:00Z",
                    "message": {
                        "role": "assistant",
                        "content": [
                            {"type": "tool_use", "id": "t1", "name": "Agent",
                             "input": {"description": "审计 issuer 读取点",
                                       "subagent_type": "Explore",
                                       "prompt": "x".repeat(50_000)}},
                            {"type": "tool_use", "id": "t2", "name": "Bash",
                             "input": {"description": "Show working tree status",
                                       "command": "git status --short"}}
                        ]
                    }
                })],
            );
            let data = request_ok("tail", json!({"path": path, "n": 10}));
            let blocks = data[0]["message"]["content"].as_array().expect("blocks");

            assert_eq!(
                blocks[0]["input"]["description"], "审计 issuer 读取点",
                "the Agent chip's label must survive slimming"
            );
            assert!(
                blocks[0]["input"].get("prompt").is_none(),
                "the task brief must stay stripped — it is what made tail replies megabytes"
            );
            assert_eq!(
                blocks[1]["input"]["description"], "Show working tree status",
                "Bash labels from description too (desktop ToolUseBlock parity)"
            );
            assert_eq!(
                blocks[1]["input"]["command"], "git status --short",
                "command still ships: it is the fallback for transcripts with no description"
            );
        });
    }

    /// `tail_delta` feeds the same `RawMessage` list (appendUnique by uuid), so
    /// it must slim identically — otherwise one new fat record re-inflates the
    /// transcript the initial `tail` just slimmed.
    #[test]
    fn request_tail_delta_slims_payload_too() {
        with_temp_home(|| {
            let path = write_jsonl("fat2.jsonl", &[fat_record()]);
            let data = request_ok("tail_delta", json!({"path": path, "offset": 0}));
            let lines = data["lines"].as_array().expect("lines");
            assert_eq!(lines.len(), 1);
            assert!(
                lines[0].get("toolUseResult").is_none(),
                "delta must strip toolUseResult"
            );
            assert!(
                lines[0]["message"]["content"][0].get("source").is_none(),
                "delta must strip image base64"
            );
            assert_eq!(lines[0]["uuid"], "u-fat", "uuid preserved for dedup");
        });
    }

    /// base64-decode a `wiki_file` reply's payload back to bytes.
    fn decode_b64(data: &Value) -> Vec<u8> {
        use base64::Engine as _;
        base64::engine::general_purpose::STANDARD
            .decode(data["base64"].as_str().expect("base64 string"))
            .expect("valid base64")
    }

    #[test]
    fn request_wiki_list_and_markdown_file() {
        with_temp_home(|| {
            // Publish a markdown doc into the temp-home wiki root.
            let src = crate::session::real_home_dir().unwrap().join("wiki-src");
            fs::create_dir_all(&src).unwrap();
            let file = src.join("note.md");
            fs::write(&file, "# 标题\n\n正文内容 body").unwrap();
            let doc =
                crate::wiki::publish(&file, None, None, std::path::Path::new("/ws/demo")).unwrap();

            // wiki_list surfaces it.
            let data = request_ok("wiki_list", Value::Null);
            let docs = data.as_array().expect("array");
            assert!(
                docs.iter().any(|d| d["slug"] == doc.slug),
                "listed docs miss the publish"
            );

            // wiki_file returns the entry, base64-framed; decode back to text.
            let data = request_ok("wiki_file", json!({"slug": doc.slug, "relpath": doc.entry}));
            let text = String::from_utf8(decode_b64(&data)).unwrap();
            assert!(
                text.contains("正文内容"),
                "entry text not round-tripped: {text}"
            );
            assert!(data["mime"].as_str().unwrap().contains("markdown"));
        });
    }

    #[test]
    fn request_wiki_file_serves_asset_and_blocks_traversal() {
        with_temp_home(|| {
            // htmlDir doc: index.html plus a css asset in a subdir.
            let root = crate::session::real_home_dir().unwrap().join("wiki-site");
            fs::create_dir_all(root.join("assets")).unwrap();
            fs::write(root.join("index.html"), "<link href=\"assets/app.css\">").unwrap();
            fs::write(root.join("assets/app.css"), "body{color:red}").unwrap();
            let doc =
                crate::wiki::publish(&root, None, None, std::path::Path::new("/ws/demo")).unwrap();
            assert_eq!(doc.kind, "htmlDir");

            // A referenced asset is served with its own mime.
            let data = request_ok(
                "wiki_file",
                json!({"slug": doc.slug, "relpath": "assets/app.css"}),
            );
            assert_eq!(
                String::from_utf8(decode_b64(&data)).unwrap(),
                "body{color:red}"
            );
            assert!(data["mime"].as_str().unwrap().contains("css"));

            // Path traversal is rejected (get_file's canonicalize guard).
            let reply = handle_client_payload(&json!({
                "event": "req", "req_id": "r", "method": "wiki_file",
                "params": {"slug": doc.slug, "relpath": "../../../etc/passwd"}
            }))
            .expect("reply");
            assert_eq!(reply["ok"], false, "traversal must be rejected");
        });
    }

    #[test]
    fn request_wiki_search_matches_body_and_guards_short_query() {
        with_temp_home(|| {
            let src = crate::session::real_home_dir().unwrap().join("wiki-src");
            fs::create_dir_all(&src).unwrap();
            let file = src.join("note.md");
            fs::write(&file, "# 标题\n\n独特关键词 xyzzy 在正文里").unwrap();
            let doc =
                crate::wiki::publish(&file, None, None, std::path::Path::new("/ws/demo")).unwrap();

            // A body-only term (not in title/slug) is found with a content snippet.
            let data = request_ok("wiki_search", json!({"query": "xyzzy"}));
            let hits = data.as_array().expect("array");
            assert_eq!(hits.len(), 1);
            assert_eq!(hits[0]["slug"], doc.slug);
            assert_eq!(hits[0]["field"], "content");
            assert!(hits[0]["snippet"].as_str().unwrap().contains("xyzzy"));

            // <2-char queries short-circuit to an empty list (no scan).
            let data = request_ok("wiki_search", json!({"query": "x"}));
            assert_eq!(data.as_array().unwrap().len(), 0);
        });
    }

    #[test]
    fn request_wiki_export_frames_markdown_and_zips_htmldir() {
        with_temp_home(|| {
            // markdown doc → single-file export, filename from the slug basename.
            let src = crate::session::real_home_dir().unwrap().join("wiki-src");
            fs::create_dir_all(&src).unwrap();
            let file = src.join("guide.md");
            fs::write(&file, "# 指南\n\n正文").unwrap();
            let md =
                crate::wiki::publish(&file, None, None, std::path::Path::new("/ws/demo")).unwrap();
            let data = request_ok("wiki_export", json!({"slug": md.slug}));
            assert_eq!(data["filename"], "guide.md");
            assert!(data["mime"].as_str().unwrap().contains("markdown"));
            assert!(String::from_utf8(decode_b64(&data))
                .unwrap()
                .contains("正文"));

            // htmlDir doc → a zip (PK\x03\x04 magic), filename ends in .zip.
            let dir = crate::session::real_home_dir().unwrap().join("site");
            fs::create_dir_all(&dir).unwrap();
            fs::write(dir.join("index.html"), "<h1>hi</h1>").unwrap();
            let hd =
                crate::wiki::publish(&dir, None, None, std::path::Path::new("/ws/demo")).unwrap();
            let data = request_ok("wiki_export", json!({"slug": hd.slug}));
            assert!(data["filename"].as_str().unwrap().ends_with(".zip"));
            assert_eq!(data["mime"], "application/zip");
            let bytes = decode_b64(&data);
            assert_eq!(&bytes[0..4], b"PK\x03\x04", "zip magic");
        });
    }

    #[test]
    fn request_live_thinking_reads_fresh_sidecar() {
        with_temp_home(|| {
            let dir = fleet_subdir("live-thinking");
            fs::write(
                dir.join("pid-1.jsonl"),
                concat!(
                    r#"{"type":"system","session_id":"abc"}"#, "\n",
                    r#"{"type":"stream_event","event":{"type":"message_start"},"session_id":"abc"}"#, "\n",
                    r#"{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}},"session_id":"abc"}"#, "\n",
                    r#"{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"深思熟虑"}},"session_id":"abc"}"#, "\n",
                ),
            )
            .unwrap();
            let data = request_ok("live_thinking", json!({"sessionId": "abc"}));
            assert_eq!(data["sessionId"], "abc");
            assert_eq!(data["thinking"], "深思熟虑");

            // Unknown session → null, not an error.
            let data = request_ok("live_thinking", json!({"sessionId": "nope"}));
            assert!(data.is_null());
        });
    }

    #[test]
    fn request_handoff_chain_finds_chain() {
        with_temp_home(|| {
            let dir = crate::session::real_home_dir()
                .unwrap()
                .join(".fleet")
                .join("handoffs")
                .join("chain");
            fs::create_dir_all(&dir).unwrap();
            fs::write(
                dir.join("c1.json"),
                json!({
                    "chainId": "c1",
                    "workspacePath": "/ws",
                    "goal": "把读路径切到 v2",
                    "goalHistory": [
                        {"hop": 1, "sessionId": "s1", "to": "把读路径切到 v2", "at": 1},
                        {
                            "hop": 2, "sessionId": "s2",
                            "from": "把读路径切到 v2", "to": "把读路径切到 v2 并观察 24h",
                            "reason": "老板追加了验收闸门", "at": 2
                        }
                    ],
                    "links": [{
                        "fromSessionId": "s1", "toSessionId": "s2",
                        "note": "交接", "handedAt": 1
                    }]
                })
                .to_string(),
            )
            .unwrap();
            let data = request_ok("handoff_chain", json!({"sessionId": "s2"}));
            assert_eq!(data["chainId"], "c1");
            assert_eq!(data["links"][0]["fromSessionId"], "s1");
            // The phone renders the chain's goal, so the relay has to carry it
            // through — including the revision history with its reasons.
            assert_eq!(data["goal"], "把读路径切到 v2");
            assert_eq!(data["goalHistory"][1]["from"], "把读路径切到 v2");
            assert_eq!(data["goalHistory"][1]["reason"], "老板追加了验收闸门");

            let data = request_ok("handoff_chain", json!({"sessionId": "unknown"}));
            assert!(data.is_null());
        });
    }

    #[test]
    fn request_workflow_trees_reads_journal() {
        with_temp_home(|| {
            let path = write_jsonl("wf-main.jsonl", &[json!({"type":"user"})]);
            // Session dir = jsonl path minus extension; workflows live under
            // <session-dir>/subagents/workflows/wf_*/journal.jsonl.
            let wf_dir = crate::session::real_home_dir()
                .unwrap()
                .join("transcripts")
                .join("wf-main")
                .join("subagents")
                .join("workflows")
                .join("wf_r1");
            fs::create_dir_all(&wf_dir).unwrap();
            fs::write(
                wf_dir.join("journal.jsonl"),
                r#"{"type":"started","key":"v2:aaa","agentId":"agentA"}"#,
            )
            .unwrap();
            let data = request_ok("workflow_trees", json!({"path": path}));
            let trees = data.as_array().expect("array");
            assert_eq!(trees.len(), 1);
            assert_eq!(trees[0]["runId"], "wf_r1");
            assert_eq!(trees[0]["agents"].as_array().unwrap().len(), 1);

            // A session with no workflow dir yields an empty list.
            let bare = write_jsonl("bare.jsonl", &[json!({"type":"user"})]);
            let data = request_ok("workflow_trees", json!({"path": bare}));
            assert_eq!(data.as_array().unwrap().len(), 0);
        });
    }

    #[test]
    fn request_token_breakdown_aggregates_usage() {
        with_temp_home(|| {
            let path = write_jsonl(
                "tok.jsonl",
                &[
                    json!({"type":"user","message":{"role":"user","content":[{"type":"text","text":"hi"}]}}),
                    json!({"type":"assistant","message":{
                        "model":"claude-opus-4-7",
                        "stop_reason":"end_turn",
                        "content":[{"type":"text","text":"hello"}],
                        "usage":{"input_tokens":1,"output_tokens":10,
                                 "cache_creation_input_tokens":15000,"cache_read_input_tokens":0}
                    }}),
                ],
            );
            let data = request_ok("token_breakdown", json!({"path": path}));
            assert_eq!(data["totalsUsage"]["outputTokens"], 10);
            assert!(data["main"].is_object());
            assert_eq!(data["subagents"].as_array().unwrap().len(), 0);
        });
    }

    #[test]
    fn request_skill_history_extracts_invocations() {
        with_temp_home(|| {
            let path = write_jsonl(
                "sk.jsonl",
                &[json!({
                    "type": "assistant",
                    "timestamp": "2026-07-12T10:00:00Z",
                    "message": {"content": [{
                        "type": "tool_use", "name": "Skill",
                        "input": {"skill": "code-review", "args": "--fix"}
                    }]}
                })],
            );
            let data = request_ok("skill_history", json!({"path": path}));
            let items = data.as_array().expect("array");
            assert_eq!(items.len(), 1);
            assert_eq!(items[0]["skill"], "code-review");
            assert_eq!(items[0]["args"], "--fix");
            assert_eq!(items[0]["isSubagent"], false);
        });
    }

    /// Issue a `req` payload and return the full reply (ok or error).
    fn request_raw(method: &str, params: Value) -> Value {
        handle_client_payload(&json!({
            "event": "req", "req_id": "r", "method": method, "params": params
        }))
        .unwrap_or_else(|| panic!("{method} must produce a reply"))
    }

    #[test]
    fn request_session_mark_sets_and_clears() {
        with_temp_home(|| {
            let data = request_ok(
                "session_mark",
                json!({"sessionId": "s1", "workspacePath": "/ws", "mark": "pending"}),
            );
            assert_eq!(data["ok"], true);
            assert_eq!(
                crate::session_mark::read("s1"),
                Some(crate::session_mark::SessionMark::Pending)
            );

            request_ok(
                "session_mark",
                json!({"sessionId": "s1", "workspacePath": "/ws", "mark": "done"}),
            );
            assert_eq!(
                crate::session_mark::read("s1"),
                Some(crate::session_mark::SessionMark::Done)
            );

            // Omitting `mark` clears the record.
            request_ok(
                "session_mark",
                json!({"sessionId": "s1", "workspacePath": "/ws"}),
            );
            assert_eq!(crate::session_mark::read("s1"), None);
        });
    }

    #[test]
    fn request_accept_tasks_marks_each_task_completed() {
        with_temp_home(|| {
            let data = request_ok("accept_tasks", json!({"sessionIds": ["s1", "s2", "s1", ""]}));
            assert_eq!(data["ok"], true);
            assert_eq!(data["accepted"], 2);
            for id in ["s1", "s2"] {
                assert_eq!(
                    crate::task_outcome::read(id).map(|r| r.outcome),
                    Some(crate::task_outcome::TaskOutcome::Completed),
                    "{id}"
                );
            }
        });
    }

    #[test]
    fn request_task_profile_set_then_get_round_trips_and_refuses_a_silent_goal_change() {
        with_temp_home(|| {
            let data = request_ok("task_profile_get", json!({"sessionId": "t1"}));
            assert_eq!(data["taskId"], "t1");
            assert_eq!(data["type"], "general");
            let data = request_ok(
                "task_profile_set",
                json!({"sessionId": "t1", "type": "research", "goal": "答清 X"}),
            );
            assert_eq!((data["type"].as_str(), data["setBy"].as_str()), (Some("research"), Some("boss")));
            let data = request_ok("task_profile_get", json!({"sessionId": "t1"}));
            assert_eq!(data["goal"], "答清 X");
            assert!(serve_request("task_profile_set", &json!({"sessionId": "t1", "goal": "别的"})).is_err());
            let data = request_ok(
                "task_profile_set",
                json!({"sessionId": "t1", "goal": "别的", "goalReason": "老板改了"}),
            );
            assert_eq!(data["goal"], "别的");
        });
    }

    #[test]
    fn request_subtasks_recovery_and_resume_answer_per_id() {
        with_temp_home(|| {
            // No launch specs on record: nothing spawned, nothing to list.
            let data = request_ok("subtasks_recovery", json!({"sessionId": "coord"}));
            assert_eq!(data, json!([]));
            // An unknown id is refused per id rather than failing the batch.
            let data = request_ok("subtasks_resume", json!({"sessionIds": ["nope", "", "nope"]}));
            let rows = data.as_array().expect("array of outcomes");
            assert_eq!(rows.len(), 1);
            assert_eq!(rows[0]["sessionId"], "nope");
            assert_eq!(rows[0]["ok"], false);
            assert!(!rows[0]["message"].as_str().unwrap_or("").is_empty());
            assert!(serve_request("subtasks_recovery", &json!({})).is_err());
        });
    }

    #[test]
    fn request_reopen_tasks_clears_what_accept_stamped() {
        with_temp_home(|| {
            request_ok("accept_tasks", json!({"sessionIds": ["s1", "s2"]}));
            assert_eq!(
                crate::session_mark::read("s1"),
                Some(crate::session_mark::SessionMark::Done)
            );
            let data = request_ok("reopen_tasks", json!({"sessionIds": ["s1", "s1", ""]}));
            assert_eq!(data["ok"], true);
            assert_eq!(data["reopened"], 1);
            assert_eq!(crate::task_outcome::read("s1"), None);
            assert_eq!(crate::session_mark::read("s1"), None);
            assert!(crate::task_outcome::read("s2").is_some(), "only the named task reopens");
        });
    }

    #[test]
    fn request_session_search_finds_indexed_content() {
        with_temp_home(|| {
            // Index a transcript into the on-disk FTS db under the temp home
            // (SearchIndex::open resolves to <temp>/.fleet/fleet-search.db).
            let path = write_jsonl(
                "searchable.jsonl",
                &[
                    json!({"type": "ai-title", "aiTitle": "peculiar zebra migration"}),
                    json!({"type": "user", "message": {"content": "hello world"}}),
                ],
            );
            let index = crate::search_index::SearchIndex::open().unwrap();
            index.index_session(&path, "sess-search").unwrap();

            // A hit is returned as a SearchHit row keyed by jsonlPath.
            let data = request_ok(
                "session_search",
                json!({"query": "peculiar zebra", "limit": 10}),
            );
            let hits = data.as_array().expect("hits array");
            assert_eq!(hits.len(), 1, "distinctive phrase should match one session");
            assert_eq!(hits[0]["sessionId"], "sess-search");
            assert_eq!(hits[0]["jsonlPath"], path);

            // What the indexer has parked is indexed before the search.
            let parked = write_jsonl(
                "parked.jsonl",
                &[json!({"type": "user", "message": {"content": "quixotic walrus"}})],
            );
            crate::search_index::defer(&[(parked.clone(), "sess-parked".to_string())]);
            let data = request_ok("session_search", json!({"query": "quixotic walrus"}));
            assert_eq!(data[0]["jsonlPath"], parked);

            // Queries shorter than 2 chars short-circuit to an empty list
            // (the client-side substring filter handles those).
            let short = request_ok("session_search", json!({"query": "z"}));
            assert_eq!(short.as_array().expect("array").len(), 0);
        });
    }

    #[test]
    fn request_interrupt_and_stop_reject_bad_pid() {
        with_temp_home(|| {
            // pid 0 would signal the caller's own process group — must be
            // rejected in the relay layer before reaching kill().
            for method in ["interrupt", "stop"] {
                let reply = request_raw(method, json!({"pid": 0}));
                assert_eq!(reply["ok"], false, "{method} must reject pid 0");
                assert!(
                    reply["error"].as_str().unwrap().contains("pid"),
                    "{method} error must mention pid: {}",
                    reply["error"]
                );
                let reply = request_raw(method, json!({}));
                assert_eq!(reply["ok"], false, "{method} must reject missing pid");
            }
        });
    }

    #[cfg(unix)]
    #[test]
    fn request_stop_kills_spawned_process() {
        with_temp_home(|| {
            let mut child = std::process::Command::new("sleep")
                .arg("30")
                .spawn()
                .expect("spawn sleep");
            let pid = child.id();
            let data = request_ok("stop", json!({"pid": pid, "force": true}));
            assert_eq!(data["ok"], true);
            // The tree kill is synchronous, but give the OS a beat to deliver.
            let mut waited = 0u64;
            loop {
                match child.try_wait().expect("try_wait") {
                    Some(_) => break,
                    None if waited >= 5000 => panic!("sleep child survived stop"),
                    None => {
                        std::thread::sleep(Duration::from_millis(50));
                        waited += 50;
                    }
                }
            }
        });
    }

    /// The phone filters chat sessions out of its tasks list by comparing each
    /// session's `workspacePath` against this reply, so it must be the very same
    /// path the scanner stamps on a chat session — not merely "some path".
    #[test]
    fn request_chat_workspace_returns_the_scanner_path() {
        with_temp_home(|| {
            let data = request_ok("chat_workspace", json!({}));
            let path = data["path"].as_str().expect("reply must carry a path");
            assert!(
                crate::chat_workspace::is_chat_workspace(path),
                "relay handed back a path the scanner won't recognise as chat: {path}"
            );
        });
    }

    #[test]
    fn request_spawn_session_validates_before_spawning() {
        with_temp_home(|| {
            // Empty prompt fails validation before any CLI/filesystem access.
            let reply = request_raw(
                "spawn_session",
                json!({"workspacePath": "/ws", "prompt": "   "}),
            );
            assert_eq!(reply["ok"], false);
            assert!(reply["error"].as_str().unwrap().contains("prompt"));

            let reply = request_raw("spawn_session", json!({"prompt": "hi"}));
            assert_eq!(reply["ok"], false, "missing workspacePath must fail");

            let reply = request_raw(
                "spawn_session",
                json!({"workspacePath": "/ws", "prompt": "hi", "permissionMode": "yolo"}),
            );
            assert_eq!(reply["ok"], false);
            assert!(reply["error"].as_str().unwrap().contains("permission mode"));
        });
    }

    #[test]
    fn request_resume_session_validates_before_spawning() {
        with_temp_home(|| {
            let reply = request_raw("resume_session", json!({"workspacePath": "/ws"}));
            assert_eq!(reply["ok"], false, "missing sessionId must fail");

            let reply = request_raw(
                "resume_session",
                json!({"sessionId": "s1", "workspacePath": "/ws", "permissionMode": "yolo"}),
            );
            assert_eq!(reply["ok"], false);
            assert!(reply["error"].as_str().unwrap().contains("permission mode"));
        });
    }

    #[test]
    fn request_upload_attachment_ingests_bytes() {
        use base64::Engine as _;
        with_temp_home(|| {
            let bytes = b"fake image bytes \xe6\x88\xaa\xe5\x9b\xbe";
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            let data = request_ok(
                "upload_attachment",
                json!({"name": "screenshot.png", "base64": b64}),
            );
            let path = data["path"].as_str().expect("path string");
            let stored = std::path::Path::new(path);
            assert!(stored.is_file(), "attachment must land on disk");
            assert_eq!(fs::read(stored).unwrap(), bytes);
            let store_root = crate::user_attachments::user_attachments_dir().unwrap();
            assert!(
                stored.starts_with(&store_root),
                "must live under the user-attachments store: {path}"
            );
            assert!(path.ends_with("screenshot.png"));

            // Content-addressed: identical bytes → identical path.
            let again = request_ok(
                "upload_attachment",
                json!({"name": "screenshot.png", "base64": b64}),
            );
            assert_eq!(again["path"], data["path"]);
        });
    }

    #[test]
    fn request_attachments_exist_returns_only_present_paths() {
        use base64::Engine as _;
        with_temp_home(|| {
            let b64 = base64::engine::general_purpose::STANDARD.encode(b"real bytes");
            let uploaded = request_ok("upload_attachment", json!({"name": "a.png", "base64": b64}));
            let real = uploaded["path"].as_str().unwrap().to_string();
            let store_root = crate::user_attachments::user_attachments_dir().unwrap();
            let ghost = store_root.join("deadbeef").join("gone.png");

            let data = request_ok(
                "attachments_exist",
                json!({"paths": [real, ghost.to_string_lossy(), "/etc/passwd"]}),
            );
            let existing: Vec<String> = data["existing"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_str().unwrap().to_string())
                .collect();
            // Only the genuinely-present in-store file survives; the cleared one
            // and the out-of-store probe are dropped.
            assert_eq!(existing.len(), 1);
            assert!(existing[0].ends_with("a.png"));
        });
    }

    /// The read-back counterpart of `upload_attachment`: a thumbnail by default
    /// (that is what a chat bubble renders), the stored bytes on `full` (that is
    /// what tapping it enlarges).
    #[test]
    fn request_user_attachment_serves_thumb_and_full() {
        use base64::Engine as _;
        with_temp_home(|| {
            let mut buf = image::RgbImage::new(900, 600);
            for (x, y, px) in buf.enumerate_pixels_mut() {
                *px = image::Rgb([(x / 4) as u8, (y / 3) as u8, ((x + y) / 8) as u8]);
            }
            let png = png_of(buf);
            let uploaded = request_ok(
                "upload_attachment",
                json!({
                    "name": "shot.png",
                    "base64": base64::engine::general_purpose::STANDARD.encode(&png),
                }),
            );
            // The client derives key/name from the stored path exactly as the
            // desktop's `userAttachmentUrl` does.
            let path = std::path::PathBuf::from(uploaded["path"].as_str().unwrap());
            let name = path.file_name().unwrap().to_string_lossy().to_string();
            let key = path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();

            let thumb = request_ok("user_attachment", json!({"key": key, "name": name}));
            assert_eq!(thumb["mime"], json!("image/jpeg"));
            let thumb_bytes = base64::engine::general_purpose::STANDARD
                .decode(thumb["base64"].as_str().expect("thumb base64"))
                .expect("thumb decodes");
            assert!(
                thumb_bytes.len() <= ATTACHMENT_THUMB_HARD_CAP_BYTES,
                "thumb ({}B) must respect the hard cap",
                thumb_bytes.len()
            );
            image::load_from_memory(&thumb_bytes).expect("thumb is a valid image");

            let full = request_ok(
                "user_attachment",
                json!({"key": key, "name": name, "full": true}),
            );
            assert_eq!(
                full["mime"],
                json!("image/png"),
                "full keeps the stored type"
            );
            let full_bytes = base64::engine::general_purpose::STANDARD
                .decode(full["base64"].as_str().expect("full base64"))
                .unwrap();
            assert_eq!(full_bytes, png, "full ships the stored bytes untouched");
        });
    }

    /// Traversal and non-image reads are refused: the method hands out pictures
    /// from inside one store key, nothing else.
    #[test]
    fn request_user_attachment_rejects_traversal_and_non_images() {
        use base64::Engine as _;
        with_temp_home(|| {
            let uploaded = request_ok(
                "upload_attachment",
                json!({
                    "name": "notes.txt",
                    "base64": base64::engine::general_purpose::STANDARD.encode(b"plain text"),
                }),
            );
            let path = std::path::PathBuf::from(uploaded["path"].as_str().unwrap());
            let key = path
                .parent()
                .unwrap()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .to_string();

            let reply = request_raw("user_attachment", json!({"key": key, "name": "notes.txt"}));
            assert_eq!(reply["ok"], false, "a text file is not previewable");
            assert!(reply["error"].as_str().unwrap().contains("not an image"));

            for (k, n) in [
                (key.as_str(), "../../etc/passwd"),
                ("../..", "passwd"),
                (key.as_str(), "missing.png"),
            ] {
                let reply = request_raw("user_attachment", json!({"key": k, "name": n}));
                assert_eq!(reply["ok"], false, "key={k} name={n} must be refused");
            }

            let reply = request_raw("user_attachment", json!({"key": key}));
            assert_eq!(reply["ok"], false, "missing name must fail");
        });
    }

    #[test]
    fn request_attachments_exist_requires_paths_array() {
        with_temp_home(|| {
            let reply = request_raw("attachments_exist", json!({}));
            assert_eq!(reply["ok"], false, "missing paths must fail");
        });
    }

    #[test]
    fn request_upload_attachment_sanitizes_hostile_name() {
        use base64::Engine as _;
        with_temp_home(|| {
            let b64 = base64::engine::general_purpose::STANDARD.encode(b"x");
            let data = request_ok(
                "upload_attachment",
                json!({"name": "../../evil.sh", "base64": b64}),
            );
            let path = std::path::PathBuf::from(data["path"].as_str().unwrap());
            let store_root = crate::user_attachments::user_attachments_dir().unwrap();
            assert!(
                path.canonicalize()
                    .unwrap()
                    .starts_with(store_root.canonicalize().unwrap()),
                "sanitized path must stay inside the store: {}",
                path.display()
            );
        });
    }

    #[test]
    fn request_upload_attachment_rejects_bad_input() {
        with_temp_home(|| {
            let reply = request_raw("upload_attachment", json!({"name": "a.png"}));
            assert_eq!(reply["ok"], false, "missing base64 must fail");

            let reply = request_raw(
                "upload_attachment",
                json!({"name": "a.png", "base64": "!!!"}),
            );
            assert_eq!(reply["ok"], false, "invalid base64 must fail");
            assert!(reply["error"].as_str().unwrap().contains("base64"));
        });
    }

    #[test]
    fn request_upload_attachment_rejects_oversize() {
        use base64::Engine as _;
        with_temp_home(|| {
            let bytes = vec![0u8; (MAX_UPLOAD_BYTES + 1) as usize];
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            let reply = request_raw(
                "upload_attachment",
                json!({"name": "big.bin", "base64": b64}),
            );
            assert_eq!(reply["ok"], false);
            assert!(reply["error"].as_str().unwrap().contains("too large"));
        });
    }

    #[test]
    fn answer_guard_always_allow_persists_rule() {
        with_temp_home(|| {
            let dir = fleet_subdir("guard");
            seed_request(&dir, "g10");
            seed_request(&dir, "g11");
            handle_client_payload(&json!({
                "event": "answer", "kind": "guard", "id": "g10",
                "allow": true,
                "alwaysAllow": { "prefix": "git push", "sourceTag": "eval-exec" }
            }));
            let v = read_json(&dir.join("g10.response.json"));
            assert_eq!(v["decision"], "allow");
            let rules = crate::audit::list_guard_allow_rules();
            assert!(
                rules.iter().any(|r| r.prefix == "git push"),
                "always-allow rule must be persisted: {rules:?}"
            );

            // Block + alwaysAllow is nonsensical — must NOT persist a rule.
            handle_client_payload(&json!({
                "event": "answer", "kind": "guard", "id": "g11",
                "allow": false,
                "alwaysAllow": { "prefix": "rm -rf" }
            }));
            let v = read_json(&dir.join("g11.response.json"));
            assert_eq!(v["decision"], "block");
            let rules = crate::audit::list_guard_allow_rules();
            assert!(
                !rules.iter().any(|r| r.prefix == "rm -rf"),
                "block must not persist an allow rule: {rules:?}"
            );
        });
    }

    #[test]
    fn request_guard_analyze_respects_disabled_provider() {
        with_temp_home(|| {
            let prev = crate::llm_provider::shared_config();
            crate::llm_provider::set_shared_config(crate::llm_provider::LlmConfig {
                provider: "none".into(),
                ..Default::default()
            });
            let reply = request_raw(
                "guard_analyze",
                json!({"command": "rm -rf /tmp/x", "context": "", "lang": "zh"}),
            );
            crate::llm_provider::set_shared_config(prev);
            assert_eq!(reply["ok"], false);
            assert!(
                reply["error"].as_str().unwrap().contains("disabled"),
                "must surface the disabled provider: {}",
                reply["error"]
            );

            let reply = request_raw("guard_analyze", json!({}));
            assert_eq!(reply["ok"], false, "missing command must fail");
        });
    }

    #[test]
    fn request_tail_delta_incremental_reads() {
        with_temp_home(|| {
            let path = write_jsonl(
                "delta.jsonl",
                &[
                    json!({"type":"user","uuid":"u1"}),
                    json!({"type":"assistant","uuid":"a1"}),
                ],
            );

            // No offset → locate the current end without reading the body.
            let data = request_ok("tail_delta", json!({"path": path}));
            assert_eq!(data["lines"].as_array().unwrap().len(), 0);
            let end = data["newOffset"].as_u64().expect("newOffset");
            assert!(end > 0);

            // offset 0 → everything, newOffset = file size.
            let data = request_ok("tail_delta", json!({"path": path, "offset": 0}));
            assert_eq!(data["lines"].as_array().unwrap().len(), 2);
            assert_eq!(data["newOffset"].as_u64().unwrap(), end);

            // Append one line; polling from `end` returns only the new line.
            {
                use std::io::Write as _;
                let mut f = fs::OpenOptions::new().append(true).open(&path).unwrap();
                writeln!(f, r#"{{"type":"assistant","uuid":"a2"}}"#).unwrap();
            }
            let data = request_ok("tail_delta", json!({"path": path, "offset": end}));
            let lines = data["lines"].as_array().unwrap();
            assert_eq!(lines.len(), 1);
            assert_eq!(lines[0]["uuid"], "a2");
            let end2 = data["newOffset"].as_u64().unwrap();
            assert!(end2 > end);

            // Caught up: no new bytes → empty, offset unchanged.
            let data = request_ok("tail_delta", json!({"path": path, "offset": end2}));
            assert_eq!(data["lines"].as_array().unwrap().len(), 0);
            assert_eq!(data["newOffset"].as_u64().unwrap(), end2);

            // Offset beyond the file (truncated/rotated) → resync to real size.
            let data = request_ok("tail_delta", json!({"path": path, "offset": end2 + 999}));
            assert_eq!(data["lines"].as_array().unwrap().len(), 0);
            assert_eq!(data["newOffset"].as_u64().unwrap(), end2);
        });
    }

    #[test]
    fn slim_snapshot_cap_never_drops_open_tasks() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let n = SNAPSHOT_MAX_SESSIONS as u64 + 10;
        // Newer closed tasks that alone overflow the cap.
        let mut rows: Vec<Value> = (0..n)
            .map(|i| {
                json!({
                    "id": format!("done-{i}"), "taskId": format!("done-{i}"),
                    "isSubagent": false, "lastActivityMs": 1_000 + i,
                    "taskOutcome": "completed", "entrypoint": NEW_SESSION_ENTRYPOINT
                })
            })
            .collect();
        // An old open task: two relay hops plus a sub-task (whose own outcome
        // does not close the parent), and an old hop of a closed task.
        rows.push(json!({"id": "open-1", "taskId": "open", "isSubagent": false,
            "lastActivityMs": 1, "entrypoint": NEW_SESSION_ENTRYPOINT}));
        rows.push(json!({"id": "open-2", "taskId": "open", "isSubagent": false,
            "lastActivityMs": 2, "entrypoint": NEW_SESSION_ENTRYPOINT}));
        rows.push(json!({"id": "open-sub", "taskId": "open-sub", "parentTaskId": "open",
            "isSubagent": false, "lastActivityMs": 3, "taskOutcome": "completed",
            "entrypoint": NEW_SESSION_ENTRYPOINT}));
        rows.push(json!({"id": "old-done", "taskId": "old-done", "isSubagent": false,
            "lastActivityMs": 4, "taskOutcome": "abandoned",
            "entrypoint": NEW_SESSION_ENTRYPOINT}));
        let slim = slim_sessions_snapshot(&Value::Array(rows));
        let ids: Vec<&str> = slim
            .as_array()
            .unwrap()
            .iter()
            .map(|s| s["id"].as_str().unwrap())
            .collect();
        for id in ["open-1", "open-2", "open-sub"] {
            assert!(ids.contains(&id), "open task row {id} was cropped");
        }
        assert!(!ids.contains(&"old-done"), "closed tasks must still be capped");
        assert_eq!(ids.len(), SNAPSHOT_MAX_SESSIONS);
        // Still most-recent first.
        assert_eq!(ids[0], format!("done-{}", n - 1));
        assert_eq!(*ids.last().unwrap(), "open-1");
    }

    /// `SessionsMirror` must pick and slim exactly what the whole-list
    /// `slim_sessions_snapshot` does — across the cap, subagents, external
    /// sessions and closed tasks — before and after a row changes or goes.
    #[test]
    fn sessions_mirror_matches_whole_list_snapshot() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let mut rows: Vec<Value> = (0..SNAPSHOT_MAX_SESSIONS as u64 + 20)
            .map(|i| {
                json!({
                    "id": format!("s{i}"), "taskId": format!("t{i}"), "isSubagent": false,
                    "lastActivityMs": 1_000 + i, "entrypoint": NEW_SESSION_ENTRYPOINT,
                    "taskOutcome": if i % 3 == 0 { Value::from("completed") } else { Value::Null },
                    "lastMessagePreview": "x".repeat(200),
                })
            })
            .collect();
        rows.push(json!({"id": "agent-a", "isSubagent": true, "parentSessionId": "s510",
            "lastActivityMs": 5, "entrypoint": NEW_SESSION_ENTRYPOINT}));
        rows.push(json!({"id": "agent-orphan", "isSubagent": true, "parentSessionId": "gone",
            "lastActivityMs": 6, "entrypoint": NEW_SESSION_ENTRYPOINT}));
        rows.push(json!({"id": "ext", "isSubagent": false, "lastActivityMs": 9_999,
            "entrypoint": "vscode"}));
        rows.push(json!({"id": "old-open", "taskId": "old-open", "isSubagent": false,
            "lastActivityMs": 1, "entrypoint": NEW_SESSION_ENTRYPOINT}));

        let hashed = |rows: &[Value]| -> Vec<(String, u64, Value)> {
            rows.iter()
                .map(|r| (r["id"].as_str().unwrap().to_string(), snapshot_hash(r), r.clone()))
                .collect()
        };
        let mut mirror = SessionsMirror::new();
        let check = |mirror: &mut SessionsMirror, rows: &[Value]| {
            let h = hashed(rows);
            let pick = mirror.sync(h.iter().map(|(id, hash, v)| (id.as_str(), *hash, v)));
            let want = slim_sessions_snapshot(&Value::Array(rows.to_vec()));
            assert_eq!(Value::Array(pick.slim_rows()), want);
            assert_eq!(pick.baseline(), per_id_hashes(&want));
            pick.hash()
        };
        let h0 = check(&mut mirror, &rows);
        assert!(h0 != 0);

        // One row changes: it moves to the top and its preview changes.
        rows[3]["lastActivityMs"] = json!(50_000);
        rows[3]["lastMessagePreview"] = json!("fresh");
        let h1 = check(&mut mirror, &rows);
        assert_ne!(h0, h1);
        {
            let h = hashed(&rows);
            let base = per_id_hashes(&slim_sessions_snapshot(&Value::Array(rows.clone())));
            // A diff against its own baseline is empty.
            let pick = mirror.sync(h.iter().map(|(id, hash, v)| (id.as_str(), *hash, v)));
            let (up, rm) = pick.diff(&base);
            assert!(up.is_empty() && rm.is_empty());
        }

        // A kept parent goes away: it and its subagent drop out.
        rows.retain(|r| r["id"] != "s510");
        check(&mut mirror, &rows);
        let h = hashed(&rows);
        let pick = mirror.sync(h.iter().map(|(id, hash, v)| (id.as_str(), *hash, v)));
        let ids: Vec<String> = pick.slim_rows().iter().map(|r| r["id"].as_str().unwrap().to_string()).collect();
        assert!(!ids.iter().any(|i| i == "s510" || i == "agent-a"));
        assert!(ids.iter().any(|i| i == "old-open"));
    }

    #[test]
    fn slim_snapshot_filters_and_whitelists() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let sessions = json!([
            {
                "id": "old", "isSubagent": false, "lastActivityMs": 100,
                "workspaceName": "w", "tokenSpeed": 42.0, "rateLimit": {"until": 1},
                "lastMessagePreview": "短预览", "userMark": "done", "aiTitle": null,
                "titleOverride": "手动重命名", "effort": "high",
                "outOfCredits": "Your workspace is out of credits.",
                "incognito": true,
                "entrypoint": NEW_SESSION_ENTRYPOINT
            },
            {
                "id": "sub", "isSubagent": true, "lastActivityMs": 300,
                "workspaceName": "w", "entrypoint": NEW_SESSION_ENTRYPOINT
            },
            {
                "id": "ext", "isSubagent": false, "lastActivityMs": 250,
                "workspaceName": "w", "entrypoint": "vscode"
            },
            {
                "id": "new", "isSubagent": false, "lastActivityMs": 200,
                "workspaceName": "w",
                "lastMessagePreview": "长".repeat(500),
                "entrypoint": NEW_SESSION_ENTRYPOINT
            },
        ]);
        let slim = slim_sessions_snapshot(&sessions);
        let list = slim.as_array().expect("array");
        // Subagent + non-Fleet dropped; remainder sorted most-recent first.
        assert_eq!(list.len(), 2);
        assert_eq!(list[0]["id"], "new");
        assert_eq!(list[1]["id"], "old");
        // Desktop-only fields are gone, whitelisted ones survive, nulls dropped.
        assert!(list[1].get("tokenSpeed").is_none());
        assert!(list[1].get("rateLimit").is_none());
        assert!(list[1].get("aiTitle").is_none());
        // A human/agent title override must survive slimming — for Codex
        // sessions (no local ai_title) it's the *only* real title the phone
        // can show. Regression guard for the mobile "override title missing"
        // bug where titleOverride was absent from SNAPSHOT_FIELDS.
        assert_eq!(list[1]["titleOverride"], "手动重命名");
        assert_eq!(list[1]["userMark"], "done");
        // The phone's info panel has a "reasoning effort" row; a field missing from
        // the whitelist never crosses the relay, so the row would silently never
        // appear (which is how `model` shipped alone in the first place).
        assert_eq!(list[1]["effort"], "high");
        assert_eq!(list[1]["lastMessagePreview"], "短预览");
        // An exhausted account has NO status of its own (no reset time → no
        // RateLimited, no auto-resume), so this field is the only thing that
        // says the row was stopped by a dry account. Trimmed by the whitelist,
        // the phone shows a row that looks like it simply finished — and the
        // phone is where the refill happens.
        assert_eq!(list[1]["outOfCredits"], "Your workspace is out of credits.");
        // The phone's incognito badge reads this; trimmed, the row looks regular.
        assert_eq!(list[1]["incognito"], true);
        // Long previews are truncated with an ellipsis.
        let preview = list[0]["lastMessagePreview"].as_str().unwrap();
        assert_eq!(preview.chars().count(), SNAPSHOT_PREVIEW_CHARS + 1);
        assert!(preview.ends_with('…'));
    }

    #[test]
    fn slim_snapshot_rounds_agent_speed_and_drops_zero() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let row = |id: &str, ms: u64, speed: f64| {
            json!({
                "id": id, "isSubagent": false, "lastActivityMs": ms,
                "agentTokenSpeed": speed, "entrypoint": NEW_SESSION_ENTRYPOINT
            })
        };
        let sessions = json!([
            row("fast", 300, 57.62),
            row("decayed", 200, 0.4),
            row("idle", 100, 0.0),
        ]);
        let slim = slim_sessions_snapshot(&sessions);
        let list = slim.as_array().expect("array");
        // Whole tok/s only: fractional jitter would change the row's bytes
        // on every tick and re-push it to the phone for nothing.
        assert_eq!(list[0]["agentTokenSpeed"], json!(58));
        // Below 1 tok/s rounds to nothing and is omitted, like any other
        // empty field; the phone reads absent as 0.
        assert!(list[1].get("agentTokenSpeed").is_none());
        assert!(list[2].get("agentTokenSpeed").is_none());
    }

    #[test]
    fn slim_snapshot_keeps_subagent_of_kept_parent() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let sessions = json!([
            {
                "id": "main", "isSubagent": false, "lastActivityMs": 100,
                "workspaceName": "w", "entrypoint": NEW_SESSION_ENTRYPOINT
            },
            // Subagent of a kept main → survives, carries the drill-down fields.
            {
                "id": "agent-abc", "isSubagent": true, "parentSessionId": "main",
                "agentType": "Explore", "runningSubagentCount": 0,
                "lastActivityMs": 90, "jsonlPath": "/p/subagents/agent-abc.jsonl",
                "workspaceName": "w", "entrypoint": NEW_SESSION_ENTRYPOINT
            },
            // Subagent whose parent is absent → dropped (no orphan rows).
            {
                "id": "agent-orphan", "isSubagent": true, "parentSessionId": "gone",
                "lastActivityMs": 95, "workspaceName": "w",
                "entrypoint": NEW_SESSION_ENTRYPOINT
            },
        ]);
        let slim = slim_sessions_snapshot(&sessions);
        let list = slim.as_array().expect("array");
        let ids: Vec<&str> = list.iter().filter_map(|s| s["id"].as_str()).collect();
        assert!(ids.contains(&"main"));
        assert!(
            ids.contains(&"agent-abc"),
            "subagent of kept parent survives"
        );
        assert!(!ids.contains(&"agent-orphan"), "orphan subagent dropped");
        let sub = list.iter().find(|s| s["id"] == "agent-abc").unwrap();
        assert_eq!(sub["parentSessionId"], "main");
        assert_eq!(sub["agentType"], "Explore");
        assert_eq!(sub["jsonlPath"], "/p/subagents/agent-abc.jsonl");
    }

    /// Subagent rows ride along only for the most recent mains: past the
    /// window the main row stays in the task list but its subagents are dropped.
    #[test]
    fn slim_snapshot_caps_subagents_to_recent_parents() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let n = SNAPSHOT_SUBAGENT_PARENTS as u64 + 1;
        let mut rows = Vec::new();
        for i in 0..n {
            // Main `m0` is the most recent; `m{n-1}` falls just past the window.
            let activity = 10_000 - i;
            rows.push(json!({
                "id": format!("m{i}"), "isSubagent": false,
                "lastActivityMs": activity, "entrypoint": NEW_SESSION_ENTRYPOINT
            }));
            rows.push(json!({
                "id": format!("agent-{i}"), "isSubagent": true,
                "parentSessionId": format!("m{i}"),
                "lastActivityMs": activity, "entrypoint": NEW_SESSION_ENTRYPOINT
            }));
        }
        let slim = slim_sessions_snapshot(&Value::Array(rows));
        let ids: Vec<&str> = slim
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        let last = n - 1;
        assert!(ids.contains(&format!("m{last}").as_str()), "the main row stays");
        assert!(ids.contains(&"agent-0"), "a recent parent keeps its subagent");
        assert!(
            !ids.contains(&format!("agent-{last}").as_str()),
            "a parent past the window loses its subagent rows"
        );
        assert_eq!(ids.len() as u64, n + SNAPSHOT_SUBAGENT_PARENTS as u64);
    }

    #[test]
    fn tool_result_digest_carries_agent_id() {
        // The Agent toolUseResult shape: status + the subagent's agentId, which
        // the phone's "open subagent" button needs to look the subagent up.
        let meta = json!({
            "status": "completed",
            "agentId": "abc-123",
            "totalToolUseCount": 7
        });
        let d = tool_result_digest(&meta).expect("digest");
        assert_eq!(d["agentStatus"], "completed");
        assert_eq!(d["agentId"], "abc-123");
        assert_eq!(d["toolUses"], 7);
    }

    #[test]
    fn tool_result_digest_carries_stopped_command() {
        // TaskStop's input is only `{task_id}`; the command it killed lives in
        // the result, so the phone's row has nothing to show without this.
        let meta = json!({
            "message": "Successfully stopped task: b3t (until ! pgrep -f go; do sleep 5; done)",
            "task_id": "b3t",
            "task_type": "local_bash",
            "command": "until ! pgrep -f go; do sleep 5; done\necho done"
        });
        let d = tool_result_digest(&meta).expect("digest");
        assert_eq!(d["stoppedCommand"], "until ! pgrep -f go; do sleep 5; done");
        // An agent task carries no command → no field (the phone shows the
        // plain "stop background task" label).
        let agent = json!({"task_id": "b5v", "task_type": "local_agent"});
        assert!(tool_result_digest(&agent).is_none());
    }

    #[test]
    fn tool_result_digest_carries_task_description() {
        // TaskOutput: the readable handle is nested under `task`.
        let meta = json!({
            "retrieval_status": "success",
            "task": {
                "task_id": "byf", "task_type": "local_bash",
                "status": "completed", "description": "Run core test suite"
            }
        });
        let d = tool_result_digest(&meta).expect("digest");
        assert_eq!(d["taskDescription"], "Run core test suite");
    }

    #[test]
    fn slim_snapshot_caps_session_count() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let total = SNAPSHOT_MAX_SESSIONS + 100;
        let many: Vec<Value> = (0..total)
            .map(|i| {
                json!({
                    "id": format!("s{i}"), "isSubagent": false, "lastActivityMs": i,
                    "taskOutcome": "completed", "entrypoint": NEW_SESSION_ENTRYPOINT
                })
            })
            .collect();
        // The cap applies to closed tasks; open ones are covered by
        // `slim_snapshot_cap_never_drops_open_tasks`.
        let slim = slim_sessions_snapshot(&Value::Array(many));
        let list = slim.as_array().unwrap();
        assert_eq!(list.len(), SNAPSHOT_MAX_SESSIONS);
        // Kept the MOST recent ones (highest lastActivityMs).
        assert_eq!(list[0]["id"], format!("s{}", total - 1));
        assert_eq!(
            list.last().unwrap()["id"],
            format!("s{}", total - SNAPSHOT_MAX_SESSIONS)
        );
    }

    #[test]
    fn slim_snapshot_drops_non_fleet_and_keeps_all_fleet() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        // 130 Fleet-owned sessions (> the old 120 cap, < the new 500 cap) plus
        // 10 non-Fleet sessions given the MOST-recent activity so that, under the
        // buggy filter-after-truncate order, they would steal the top slots.
        let mut sessions: Vec<Value> = (0..130)
            .map(|i| {
                json!({
                    "id": format!("fleet{i}"),
                    "isSubagent": false,
                    "lastActivityMs": i,
                    "entrypoint": NEW_SESSION_ENTRYPOINT,
                })
            })
            .collect();
        sessions.extend((0..10).map(|i| {
            json!({
                "id": format!("ext{i}"),
                "isSubagent": false,
                "lastActivityMs": 100_000 + i, // most recent
                "entrypoint": "vscode",
            })
        }));
        let slim = slim_sessions_snapshot(&Value::Array(sessions));
        let list = slim.as_array().expect("array");
        // Every Fleet-owned session survives (cap raised above 130) and no
        // non-Fleet session is present (filter applied before truncation).
        assert_eq!(list.len(), 130);
        assert!(
            list.iter()
                .all(|s| s["id"].as_str().unwrap().starts_with("fleet")),
            "non-Fleet sessions must not appear in the mobile snapshot"
        );
    }

    /// Encode `buf` as a PNG — the fixture format decision assets arrive in.
    fn png_of(buf: image::RgbImage) -> Vec<u8> {
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(buf)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        png
    }

    #[test]
    fn transcript_image_lookup_matches_tail_thumb_indexing() {
        use base64::Engine as _;
        let b64 = |w: u32| {
            base64::engine::general_purpose::STANDARD
                .encode(png_of(image::RgbImage::from_pixel(w, 8, image::Rgb([9, 9, 9]))))
        };
        let img = |data: &str| {
            json!({"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": data}})
        };
        let messages = vec![
            json!({"uuid": "u1", "message": {"content": [
                {"type": "text", "text": "look"},
                img(&b64(40)),
            ]}}),
            json!({"uuid": "u2", "message": {"content": [
                {"type": "tool_result", "tool_use_id": "t1", "content": [
                    img("not-an-image"),
                    img(&b64(50)),
                    img(&b64(60)),
                ]},
            ]}}),
        ];
        let width_of = |block: Value| {
            let (_, bytes) = image_block_bytes(&block).unwrap();
            image::load_from_memory(&bytes).unwrap().width()
        };

        // The undecodable first image is absent from `_thumbs`, so thumb #0 is
        // the 50px one, not the broken one.
        let p = json!({"tool_use_id": "t1", "index": 0});
        assert_eq!(width_of(find_transcript_image_block(&messages, &p).unwrap()), 50);
        let p = json!({"tool_use_id": "t1", "index": 1});
        assert_eq!(width_of(find_transcript_image_block(&messages, &p).unwrap()), 60);
        assert!(find_transcript_image_block(&messages, &json!({"tool_use_id": "t1", "index": 2})).is_none());

        let p = json!({"uuid": "u1", "block": 1});
        assert_eq!(width_of(find_transcript_image_block(&messages, &p).unwrap()), 40);
        // A non-image block at that index is not an image.
        assert!(find_transcript_image_block(&messages, &json!({"uuid": "u1", "block": 0})).is_none());
    }

    #[test]
    fn downscale_hits_target_for_typical_image() {
        // A large but smoothly-varying (highly compressible) image — the common
        // case for a screenshot or chart. JPEG should reach the ≤50 KB target.
        let (w, h) = (2000u32, 1500u32);
        let mut buf = image::RgbImage::new(w, h);
        for (x, y, px) in buf.enumerate_pixels_mut() {
            *px = image::Rgb([(x / 16) as u8, (y / 16) as u8, ((x + y) / 32) as u8]);
        }
        let png = png_of(buf);

        let (out, mime) = downscale_decision_asset(png, "image/png");
        assert_eq!(mime, "image/jpeg");
        assert!(
            out.len() <= DECISION_ASSET_TARGET_BYTES,
            "typical image must reach the target, got {}",
            out.len()
        );
        image::load_from_memory(&out).expect("output must decode");
    }

    #[test]
    fn downscale_stays_under_hard_cap_for_incompressible_noise() {
        // A high-frequency (poorly compressible) pattern is the worst case: the
        // quality ladder can't reach the target at full res, so the loop shrinks
        // resolution. The result must still land under the hard cap.
        let (w, h) = (2000u32, 1500u32);
        let mut buf = image::RgbImage::new(w, h);
        for (x, y, px) in buf.enumerate_pixels_mut() {
            *px = image::Rgb([
                (x ^ y) as u8,
                (x.wrapping_mul(31) ^ y) as u8,
                (x.wrapping_add(y)) as u8,
            ]);
        }
        let png = png_of(buf);

        let (out, mime) = downscale_decision_asset(png.clone(), "image/png");
        assert_eq!(mime, "image/jpeg");
        assert!(out.len() < png.len(), "must shrink vs the source PNG");
        assert!(
            out.len() <= DECISION_ASSET_HARD_CAP_BYTES,
            "even incompressible noise must stay under the hard cap, got {}",
            out.len()
        );
        image::load_from_memory(&out).expect("output must decode");
    }

    #[test]
    fn downscale_reencodes_small_image_keeping_resolution() {
        // "Compress every image" — a small image already under the target is
        // still re-encoded to JPEG, but at its original resolution (no upscaling,
        // no needless shrinking).
        let mut buf = image::RgbImage::new(100, 80);
        for (x, y, px) in buf.enumerate_pixels_mut() {
            *px = image::Rgb([(x * 2) as u8, (y * 2) as u8, 128]);
        }
        let png = png_of(buf);

        let (out, mime) = downscale_decision_asset(png, "image/png");
        assert_eq!(mime, "image/jpeg");
        assert!(out.len() <= DECISION_ASSET_TARGET_BYTES);
        let decoded = image::load_from_memory(&out).expect("output must decode");
        assert_eq!((decoded.width(), decoded.height()), (100, 80));
    }

    #[test]
    fn downscale_passes_through_undecodable_bytes() {
        // A non-image payload (e.g. an SVG) can't be re-encoded — it is returned
        // untouched with its original mime so the caller's frame guard applies.
        let svg = b"<svg xmlns='http://www.w3.org/2000/svg'></svg>".to_vec();
        let (out, mime) = downscale_decision_asset(svg.clone(), "image/svg+xml");
        assert_eq!(out, svg);
        assert_eq!(mime, "image/svg+xml");
    }

    #[test]
    fn downscale_passes_truncated_image_through_untouched() {
        // A PNG magic header followed by garbage can't be decoded, so it is
        // returned byte-for-byte with its original mime rather than mangled.
        let broken = vec![0x89, b'P', b'N', b'G', 1, 2, 3, 4];
        let (out, mime) = downscale_decision_asset(broken.clone(), "image/png");
        assert_eq!(out, broken);
        assert_eq!(mime, "image/png");
    }

    #[test]
    fn snapshot_hash_dedups_identical_content() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let ep = NEW_SESSION_ENTRYPOINT;
        let a =
            slim_sessions_snapshot(&json!([{"id": "x", "lastActivityMs": 1, "entrypoint": ep}]));
        let b =
            slim_sessions_snapshot(&json!([{"id": "x", "lastActivityMs": 1, "entrypoint": ep}]));
        let c =
            slim_sessions_snapshot(&json!([{"id": "x", "lastActivityMs": 2, "entrypoint": ep}]));
        assert_eq!(snapshot_hash(&a), snapshot_hash(&b));
        assert_ne!(snapshot_hash(&a), snapshot_hash(&c));
        assert_ne!(snapshot_hash(&a), 0, "hash must never equal the sentinel");
    }

    #[test]
    fn decision_frames_shape() {
        let payload = build_decision_created_payload("guard", serde_json::json!({"id": "g1"}));
        assert_eq!(payload["event"], "decision_created");
        assert_eq!(payload["kind"], "guard");
        assert_eq!(payload["request"]["id"], "g1");

        let payload = build_decision_resolved_payload("elicitation", "e1");
        assert_eq!(payload["event"], "decision_resolved");
        assert_eq!(payload["id"], "e1");

        let frame: Value =
            serde_json::from_str(&build_notify_frame("t", "b", "guard:g1", 3)).unwrap();
        assert_eq!(frame["type"], "notify");
        assert_eq!(frame["tag"], "guard:g1");
        // `url` is what every notification-click path routes on: the web service
        // worker opens it verbatim, and the relay forwards it into the
        // HarmonyOS clickAction. It used to be a hardcoded "/", so clicking any
        // notification landed on the home screen no matter which card fired it.
        assert_eq!(frame["url"], "/#d=guard:g1");
        // The launcher badge rides the same frame: the relay turns it into
        // Push Kit's notification.badge.setNum for HarmonyOS.
        assert_eq!(frame["badge"], 3);
    }

    #[test]
    fn notify_url_falls_back_to_home_without_a_tag() {
        // publish_decision_created degrades `tag` to the bare kind when the
        // request carries no id. A fragment is still fine, but an empty tag must
        // not produce a dangling "/#d=".
        let frame: Value = serde_json::from_str(&build_notify_frame("t", "b", "", 0)).unwrap();
        assert_eq!(frame["url"], "/");
    }

    fn hello(client_id: &str, label: &str, push: bool) -> Value {
        json!({
            "event": "client_hello",
            "clientId": client_id,
            "label": label,
            "platform": "ios",
            "pushSubscribed": push,
        })
    }

    // One combined test: CLIENTS_REGISTRY is a process-global static, so
    // splitting into several `#[test]`s would race them against each other.
    #[test]
    fn client_registry_lifecycle() {
        clear_clients();

        // appCommit from client_hello is surfaced per device; an empty or
        // "unknown" commit (a bundle built without a commit source, or the
        // Harmony client which omits the field) normalizes to None so the
        // desktop shows no version and raises no stale flag for it.
        handle_client_payload(&json!({
            "event": "client_hello", "clientId": "ver", "label": "iPhone",
            "platform": "ios", "pushSubscribed": false, "appCommit": "ea6c003",
        }));
        handle_client_payload(&json!({
            "event": "client_hello", "clientId": "nover", "label": "unknown-build",
            "platform": "ios", "pushSubscribed": false, "appCommit": "unknown",
        }));
        handle_client_payload(&hello("absent", "legacy", false)); // no appCommit key
        {
            let devs = live_devices();
            let commit = |id: &str| {
                devs.iter()
                    .find(|d| d.client_id == id)
                    .unwrap()
                    .app_commit
                    .clone()
            };
            assert_eq!(
                commit("ver"),
                Some("ea6c003".to_string()),
                "real commit parsed"
            );
            assert_eq!(commit("nover"), None, "\"unknown\" normalized to None");
            assert_eq!(commit("absent"), None, "missing appCommit → None");
        }
        clear_clients();

        // A hello registers a device; a repeat with the same id dedups and
        // refreshes metadata rather than adding a second entry.
        handle_client_payload(&hello("a", "iPhone · Safari", false));
        handle_client_payload(&hello("b", "Android · Chrome", true));
        handle_client_payload(&hello("a", "iPhone · Safari", true));
        let devices = live_devices();
        assert_eq!(devices.len(), 2, "same clientId must not duplicate");
        let a = devices.iter().find(|d| d.client_id == "a").unwrap();
        assert!(a.push_subscribed, "second hello refreshed pushSubscribed");
        assert!(
            a.connected_at_ms <= a.last_seen_ms,
            "connected_at is the earliest sighting"
        );

        // A hello without a clientId is ignored.
        handle_client_payload(&json!({ "event": "client_hello", "label": "x" }));
        assert_eq!(live_devices().len(), 2);

        // Stale entries (older than CLIENT_STALE_MS) are pruned on read.
        {
            let mut guard = CLIENTS_REGISTRY.lock().unwrap();
            let map = guard.as_mut().unwrap();
            map.get_mut("b").unwrap().last_seen_ms =
                now_ms().saturating_sub(CLIENT_STALE_MS + 5_000);
        }
        let devices = live_devices();
        assert_eq!(devices.len(), 1, "stale device pruned");
        assert_eq!(devices[0].client_id, "a");

        // A bye removes immediately; clear wipes everything.
        handle_client_payload(&json!({ "event": "client_bye", "clientId": "a" }));
        assert!(live_devices().is_empty(), "bye removed the last device");
        handle_client_payload(&hello("c", "HarmonyOS · ArkWeb", false));
        clear_clients();
        assert!(live_devices().is_empty(), "clear wiped the registry");

        // gzip compression gate — folded in here because it shares the global
        // CLIENTS_REGISTRY and would race a separate #[test].
        assert!(
            !all_clients_support_gzip(),
            "empty registry → never compress"
        );
        handle_client_payload(&hello_gzip("g1", true));
        assert!(
            all_clients_support_gzip(),
            "sole gzip-capable client → compress"
        );
        // A client that can't inflate (omits the flag → default false) vetoes
        // compression for the whole channel: the relay broadcasts one frame to
        // everyone, so we can't gzip for some clients only.
        handle_client_payload(&hello("g2", "old PWA", false));
        assert!(
            !all_clients_support_gzip(),
            "one non-gzip client forces uncompressed"
        );
        clear_clients();
    }

    #[test]
    fn status_devices_field_defaults_when_absent() {
        // A client of an older `fleet serve` gets JSON with no
        // `devices` key — it must still deserialize (serde default = empty).
        let old: MobileRelayStatus = serde_json::from_str(
            r#"{"enabled":true,"connected":true,"clients":1,"relayUrl":"x","secretSet":true}"#,
        )
        .expect("must deserialize without a devices field");
        assert!(old.devices.is_empty());
    }

    /// Open a sealed outbound frame the way a paired phone would: parse the
    /// `{type:msg,payload}` envelope and decrypt (and inflate) the payload. Used
    /// by tests that assert on what a phone actually receives.
    fn decode_out(text: &str) -> Value {
        let frame: Value = serde_json::from_str(text).expect("valid frame");
        assert_eq!(
            frame["type"], "msg",
            "outbound business frames are msg frames"
        );
        decode_inbound_payload(&frame["payload"]).expect("sealed payload opens")
    }

    fn hello_gzip(client_id: &str, supports_gzip: bool) -> Value {
        json!({
            "event": "client_hello",
            "clientId": client_id,
            "label": "x",
            "platform": "ios",
            "pushSubscribed": false,
            "supportsGzip": supports_gzip,
        })
    }

    /// Only the windows the API actually returned become bars, and the 0–1
    /// fraction is passed through untouched (the mobile page multiplies by 100).
    #[test]
    fn claude_account_json_emits_one_bar_per_present_window() {
        use crate::account::{AccountInfo, ScopedUsage, UsageStats};
        let info = AccountInfo {
            email: "boss@example.com".into(),
            plan: "Claude Max".into(),
            usage_source: "anthropic".into(),
            five_hour: Some(UsageStats {
                utilization: 0.42,
                resets_at: "2026-07-13T10:00:00Z".into(),
                prev_utilization: Some(0.31),
            }),
            // seven_day absent → must not produce a bar.
            seven_day_scoped: vec![ScopedUsage {
                model_label: "Fable".into(),
                utilization: 0.07,
                resets_at: "2026-07-19T00:00:00Z".into(),
                prev_utilization: None,
            }],
            ..Default::default()
        };

        let v = claude_account_json(&info);
        assert_eq!(v["email"], "boss@example.com");
        assert_eq!(v["plan"], "Claude Max");
        assert_eq!(v["usageSource"], "anthropic");

        let bars = v["bars"].as_array().expect("bars is an array");
        assert_eq!(bars.len(), 2, "only the two present windows become bars");
        assert_eq!(bars[0]["label"], "5h");
        assert_eq!(bars[0]["utilization"], 0.42);
        assert_eq!(bars[0]["prevUtilization"], 0.31);
        assert_eq!(bars[0]["resetsAt"], "2026-07-13T10:00:00Z");
        assert_eq!(bars[1]["label"], "7d Fable");
        assert_eq!(bars[1]["utilization"], 0.07);
        assert!(
            bars[1]["prevUtilization"].is_null(),
            "no previous period → null"
        );
    }

    /// The raw series runs at a ~10s cadence; the phone gets one point per
    /// bucket — the last reading in it — and an empty series stays empty.
    #[test]
    fn downsample_history_keeps_last_sample_per_bucket() {
        use crate::account::UsageHistoryPoint;
        let p = |ts: i64, v: f64| UsageHistoryPoint {
            ts,
            five_hour: Some(v),
            seven_day: None,
            seven_day_sonnet: None,
        };
        let bucket = 1_000;
        let raw = vec![
            p(0, 0.1),
            p(400, 0.2),
            p(999, 0.3), // same bucket as the two above → only this one survives
            p(1_000, 0.4),
            p(1_500, 0.5), // bucket 1 → 0.5 survives
            p(7_200, 0.9), // a gap of empty buckets must not invent points
        ];

        let got = downsample_history(&raw, bucket);
        let pairs: Vec<(i64, Option<f64>)> = got.iter().map(|q| (q.ts, q.five_hour)).collect();
        assert_eq!(
            pairs,
            vec![(999, Some(0.3)), (1_500, Some(0.5)), (7_200, Some(0.9))],
        );

        assert!(downsample_history(&[], bucket).is_empty());
    }

    /// A real-shaped 24h window (~10s cadence, 8k points) must come out small
    /// enough to ship to a phone: at most one point per 5-minute bucket.
    #[test]
    fn downsample_history_caps_a_24h_window() {
        use crate::account::UsageHistoryPoint;
        let raw: Vec<UsageHistoryPoint> = (0..8_640)
            .map(|i| UsageHistoryPoint {
                ts: i * 10_000, // every 10s over 24h
                five_hour: Some(0.5),
                seven_day: None,
                seven_day_sonnet: None,
            })
            .collect();

        let got = downsample_history(&raw, HISTORY_BUCKET_MS);
        assert_eq!(got.len(), 288, "24h / 5min buckets");
    }

    /// Boss's real snapshot file (~8k points in 24h) must come back small enough
    /// to ship: disk-only, so it's fast — but it reads the real home dir, hence
    /// #[ignore]. Run with `-- --ignored`.
    #[test]
    #[ignore = "reads the real ~/.fleet history file"]
    fn usage_history_reply_stays_small_on_real_data() {
        let v = serve_request("usage_history", &Value::Null).expect("usage_history returns rows");
        let rows = v.as_array().expect("an array");
        let bytes = serde_json::to_string(&v).unwrap().len();
        eprintln!("usage_history: {} rows, {} bytes", rows.len(), bytes);
        assert!(
            rows.len() <= 289,
            "24h must fit in 5-min buckets, got {}",
            rows.len()
        );
    }

    /// Pins the relay wiring for the codex occupancy frame: the method is
    /// dispatched and yields a JSON array, never an error. The store logic is
    /// tested in `codex_usage_history`; a `[0, 1]` window guarantees an empty
    /// array regardless of what's on disk, so this stays deterministic in CI.
    #[test]
    fn codex_usage_history_dispatch_returns_empty_array_for_ancient_window() {
        let v = serve_request("codex_usage_history", &json!({ "fromMs": 0, "toMs": 1 }))
            .expect("codex_usage_history dispatches");
        let rows = v.as_array().expect("an array");
        assert!(rows.is_empty(), "no codex points fall in [0, 1] ms");
    }

    /// The two dsh reads the phone cannot do for itself must be *dispatchable*.
    /// Whether they succeed depends on a `dsh web`, which this test must not
    /// start: a real one signs in to the user's own `~/.dsh`. So the assertion is only that the method is routed at all —
    /// "unknown method" is the regression this pins (the phone's dsh sessions
    /// silently fell back to Claude's model list and a jsonl token panel before
    /// these existed). The catalogue/breakdown parsing is tested in `dsh_source`.
    #[test]
    fn dsh_reads_are_dispatched_even_when_dsh_is_unreachable() {
        // These three methods reach `DshSource::with_client`, which starts and
        // *registers* a `dsh web` when it finds a binary — so this test writes to the dsh
        // registry under whatever FLEET_HOME is current. Without a home of its
        // own under the shared lock, that is a neighbouring test's temp
        // registry. Traced at `--test-threads=16` on 2026-09-13: this test
        // registered a live server (pid 9261, port 52573) into
        // `dsh_server::tests::a_restarted_server_comes_back_on_the_same_port`'s
        // home, and that test then failed asserting its registry was empty
        // after stopping its own server.
        let _lock = fleet_home_lock();
        let home = std::env::temp_dir().join(format!("fleet-relay-dsh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&home);
        std::fs::create_dir_all(&home).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        std::env::set_var("FLEET_HOME", &home);
        let prev_bin = std::env::var_os("FLEET_DSH_BIN");
        // It has to exist: a missing override falls back to the installed dsh.
        let inert = home.join("dsh");
        std::fs::write(&inert, "").unwrap();
        std::env::set_var("FLEET_DSH_BIN", &inert);

        for (method, params) in [
            ("dsh_models", json!({})),
            ("dsh_token_breakdown", json!({ "uri": "dsh://nonexistent" })),
            ("dsh_session_cost", json!({ "uri": "dsh://nonexistent" })),
        ] {
            if let Err(e) = serve_request(method, &params) {
                assert!(
                    !e.contains("unknown method"),
                    "{method} must be routed, got: {e}"
                );
            }
        }

        match prev_bin {
            Some(v) => std::env::set_var("FLEET_DSH_BIN", v),
            None => std::env::remove_var("FLEET_DSH_BIN"),
        }
        match prev {
            Some(v) => std::env::set_var("FLEET_HOME", v),
            None => std::env::remove_var("FLEET_HOME"),
        }
        let _ = std::fs::remove_dir_all(&home);
    }

    /// The phone's repo-level plan page needs the *forest*, not `task_plans`'s
    /// flat per-session list: only the forest carries `parent` links, done/total
    /// counters and the relay chains. Regression pin for the method table — it
    /// shipped without this entry, so the mobile view had no way to ask.
    #[test]
    fn plan_forest_is_dispatched_and_returns_the_repo_tree() {
        let _lock = fleet_home_lock();
        let dir = std::env::temp_dir().join(format!("fleet-relay-forest-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(
            dir.join("TASKS.md"),
            "# TASKS\n\n             <!-- fleet:prd:begin id=\"root-plan\" v=\"2\" -->\n\n             **Plan:** Root\n\n- [x] **P1** — done\n- [ ] **P2** — pending\n\n             <!-- fleet:prd:end id=\"root-plan\" -->\n\n             <!-- fleet:prd:begin id=\"kid-plan\" v=\"2\" parent=\"root-plan\" -->\n\n             **Plan:** Child\n\n- [ ] **P1** — side work\n\n             <!-- fleet:prd:end id=\"kid-plan\" -->\n",
        )
        .unwrap();

        let v = serve_request(
            "plan_forest",
            &json!({ "workspacePath": dir.to_string_lossy() }),
        )
        .expect("plan_forest must be routed");
        let roots = v["roots"].as_array().expect("roots array");
        assert_eq!(
            roots.len(),
            1,
            "the child must hang off the root, not sit beside it"
        );
        assert_eq!(roots[0]["id"], "root-plan");
        assert_eq!(roots[0]["done"], 1);
        assert_eq!(roots[0]["total"], 2);
        assert_eq!(roots[0]["children"][0]["id"], "kid-plan");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The real `account_usage` path, driven the way the ws loop drives it:
    /// inside `spawn_blocking` on a multi-thread runtime. This is the
    /// nested-runtime guard — `fetch_account_info_blocking` builds its own tokio
    /// runtime, which is why the handler hands the work to a plain thread. Hits
    /// the network / keychain, so it stays out of CI; run it locally with
    /// `cargo test -p claw-fleet-core account_usage_runs -- --ignored`.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "network + keychain"]
    async fn account_usage_runs_under_spawn_blocking() {
        let v = tokio::task::spawn_blocking(|| serve_request("account_usage", &Value::Null))
            .await
            .expect("handler must not panic (nested runtime)")
            .expect("account_usage always returns a payload");
        // Claude either resolved or reported why — never both missing.
        assert!(
            v["claude"].is_object() || v["claudeError"].is_string(),
            "expected a claude account or an error, got {v}"
        );
        assert!(v["sources"].is_array(), "sources is always an array");
    }

    /// Concurrent callers of one expensive read-only projection must collapse into
    /// a single computation, and a stale entry must expire. Both the phone and the
    /// desktop poll `today_usage` on timers, so without this every overlapping
    /// poll rescans every session on disk.
    #[test]
    fn cached_by_key_collapses_callers_and_expires() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Arc, Barrier};

        let key = format!("cache-test-{}", now_ms());
        let calls = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(6));

        let handles: Vec<_> = (0..6)
            .map(|_| {
                let (key, calls, barrier) = (key.clone(), Arc::clone(&calls), Arc::clone(&barrier));
                std::thread::spawn(move || {
                    barrier.wait();
                    cached_by_key(&key, Duration::from_secs(30), || {
                        calls.fetch_add(1, Ordering::SeqCst);
                        std::thread::sleep(Duration::from_millis(20));
                        Ok(json!({"v": 1}))
                    })
                    .expect("cached_by_key must succeed")
                })
            })
            .collect();
        for h in handles {
            let v = h.join().expect("cache thread must not panic");
            assert_eq!(v["v"], 1, "every caller gets the same value");
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "6 concurrent callers must trigger exactly one computation"
        );

        // A short TTL must expire, or the header would freeze on a stale number.
        let short = format!("cache-ttl-{}", now_ms());
        let ttl_calls = Arc::new(AtomicUsize::new(0));
        for _ in 0..2 {
            let c = Arc::clone(&ttl_calls);
            cached_by_key(&short, Duration::from_millis(10), || {
                c.fetch_add(1, Ordering::SeqCst);
                Ok(json!({"v": 2}))
            })
            .expect("ttl probe must succeed");
            std::thread::sleep(Duration::from_millis(25));
        }
        assert_eq!(
            ttl_calls.load(Ordering::SeqCst),
            2,
            "an expired entry is recomputed"
        );
    }

    /// The ws loop's inbound arm must hand a payload off and come straight back
    /// to `select!`, because that same `select!` owns reading the next frame, the
    /// 30s heartbeat ping and the outbound flush. Awaiting the handler inline is
    /// what let one 163s `today_usage` starve the ping, drop the socket, and lose
    /// every answer frame buffered behind it.
    ///
    /// A 300ms handler stands in for those slow methods; dispatch must return in a
    /// small fraction of that, and the handler must still actually run.
    #[tokio::test(flavor = "multi_thread")]
    async fn dispatch_inbound_does_not_wait_for_a_slow_handler() {
        use std::sync::atomic::AtomicBool;
        use std::sync::Arc;

        let ran = Arc::new(AtomicBool::new(false));
        let ran_in_handler = Arc::clone(&ran);
        let started = std::time::Instant::now();
        dispatch_inbound(json!({ "method": "slow_probe" }), move |_| {
            std::thread::sleep(Duration::from_millis(300));
            ran_in_handler.store(true, Ordering::SeqCst);
            None
        })
        .await;
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(100),
            "dispatch blocked the ws loop for {elapsed:?} — heartbeat and frame reads stall with it"
        );

        // Handing off must not mean dropping the work on the floor.
        for _ in 0..100 {
            if ran.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            ran.load(Ordering::SeqCst),
            "the handler must still run, just off the loop"
        );
    }

    // ── reply timing stamp ───────────────────────────────────────────────────

    /// The phone splits its measured round trip by subtracting what this desktop
    /// reports spending, so the stamp has to land on the reply it belongs to —
    /// and nowhere else. An unstamped reply degrades the phone to "total only".
    #[test]
    fn stamp_handle_ms_marks_only_correlated_replies() {
        let mut reply = json!({ "event": "reply", "req_id": "r1", "ok": true, "data": 42 });
        stamp_handle_ms(&mut reply, 380);
        assert_eq!(
            reply["handle_ms"], 380,
            "a reply carries the desktop's own cost"
        );
        assert_eq!(reply["data"], 42, "stamping must not disturb the payload");

        // An unsolicited push (sessions snapshot, decision_created) has no request
        // to attribute time to; stamping it would invite the phone to subtract a
        // duration from a round trip that was never measured.
        let mut push = json!({ "event": "sessions", "sessions": [] });
        stamp_handle_ms(&mut push, 380);
        assert!(push.get("handle_ms").is_none(), "pushes stay untouched");

        // Handlers are free to return any JSON; a non-object must not panic.
        let mut scalar = json!("ok");
        stamp_handle_ms(&mut scalar, 380);
        assert_eq!(scalar, json!("ok"));
    }

    // ── stall watchdog ───────────────────────────────────────────────────────

    /// Only handlers past the threshold count as stalled, and the longest-stuck
    /// one must come first — the watchdog captures for `first()`, so an ordering
    /// slip would dump the stack of a handler that had barely started.
    #[test]
    fn stalled_entries_reports_only_the_overdue_longest_first() {
        let now = std::time::Instant::now();
        let ago = |s: u64| {
            now.checked_sub(Duration::from_secs(s))
                .expect("clock has headroom")
        };

        let mut table = HashMap::new();
        table.insert(1u64, ("pending_snapshot".to_string(), ago(0)));
        table.insert(2u64, ("tail".to_string(), ago(30)));
        table.insert(3u64, ("today_usage".to_string(), ago(12)));

        let stalled = stalled_entries(&table, now, Duration::from_secs(10));
        let methods: Vec<&str> = stalled.iter().map(|(m, _)| m.as_str()).collect();
        assert_eq!(
            methods,
            vec!["tail", "today_usage"],
            "the fresh handler is not stalled; the 30s one outranks the 12s one"
        );
        assert!(stalled[0].1 >= 30_000, "elapsed is reported in ms");
    }

    /// A handler that finished must leave no trace, or the watchdog would keep
    /// sampling stacks for work that already replied.
    #[test]
    fn inflight_exit_clears_the_entry() {
        let id = inflight_enter("probe-method");
        {
            let guard = INFLIGHT.lock().unwrap();
            let table = guard.as_ref().expect("registry initialised on first enter");
            assert!(table.contains_key(&id), "a running handler is registered");
        }
        inflight_exit(id);
        let guard = INFLIGHT.lock().unwrap();
        assert!(
            !guard.as_ref().unwrap().contains_key(&id),
            "a finished handler must be deregistered"
        );
    }

    /// End-to-end check that the capture actually produces a stack dump, rather
    /// than only that the code compiles: a watchdog whose `sample` silently
    /// fails is worth nothing, and that failure mode is invisible from a unit
    /// test of the detection rule alone.
    ///
    /// `#[ignore]` + macOS-only on purpose — it shells out to `/usr/bin/sample`
    /// for 3 real seconds, which is neither cheap nor available on a Linux CI
    /// box. Run it by hand when touching the capture path:
    ///   cargo test -p claw-fleet-core -- --ignored capture_stall_stacks
    #[test]
    #[ignore]
    #[cfg(target_os = "macos")]
    fn capture_stall_stacks_writes_a_real_dump() {
        // Held for the whole test: repointing FLEET_HOME races every other test
        // that reads a Fleet home (enforced by tests/home_env_lock_guard.rs).
        let _lock = crate::session::fleet_home_lock();

        let tmp = std::env::temp_dir().join(format!("fleet-stall-probe-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        // real_home_dir honours FLEET_HOME, so the dump lands in the fixture.
        std::env::set_var("FLEET_HOME", &tmp);

        capture_stall_stacks("probe", "method=probe stuck_ms=99999 other_stalled=0");

        let dir = tmp.join(".fleet").join("diagnostics");
        let dumps: Vec<_> = fs::read_dir(&dir)
            .expect("diagnostics dir created")
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("stall-"))
            .collect();
        assert_eq!(dumps.len(), 1, "exactly one dump for one capture");

        let body = fs::read_to_string(dumps[0].path()).unwrap();
        assert!(
            body.contains("Analysis of sampling"),
            "the dump must be a real sample report, got {} bytes",
            body.len()
        );
        assert!(
            body.contains("Call graph"),
            "a sample report carries thread stacks"
        );

        std::env::remove_var("FLEET_HOME");
        fs::remove_dir_all(&tmp).ok();
    }

    /// Two holders of the same dedup key must never be inside the critical
    /// section at once, and different keys must not block each other. This is
    /// what replaces the "frames are serial" assumption that `spawn_session` and
    /// `resume_session` used to lean on: without it, two duplicate spawn frames
    /// both pass the "already dispatched?" check and launch two processes.
    #[test]
    fn dedup_key_guard_serializes_same_key_and_not_others() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtOrd};
        use std::sync::{Arc, Barrier};

        let key = format!("guard-{}", now_ms());
        let inside = Arc::new(AtomicUsize::new(0));
        let overlaps = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(8));

        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (key, inside, overlaps, barrier) = (
                    key.clone(),
                    Arc::clone(&inside),
                    Arc::clone(&overlaps),
                    Arc::clone(&barrier),
                );
                std::thread::spawn(move || {
                    barrier.wait();
                    let guard = dedup_key_guard(&key);
                    let _held = guard.lock().unwrap();
                    // Anyone else in here at the same time is a lost dedup.
                    if inside.fetch_add(1, AtOrd::SeqCst) != 0 {
                        overlaps.fetch_add(1, AtOrd::SeqCst);
                    }
                    std::thread::sleep(Duration::from_millis(5));
                    inside.fetch_sub(1, AtOrd::SeqCst);
                })
            })
            .collect();
        for h in handles {
            h.join().expect("guard thread must not panic");
        }
        assert_eq!(
            overlaps.load(AtOrd::SeqCst),
            0,
            "same-key holders overlapped — the check→spawn→record window is not serialized"
        );

        // Distinct keys must be independent, or one slow spawn would stall every
        // other session's.
        let a = dedup_key_guard("guard-independent-a");
        let _a_held = a.lock().unwrap();
        let b = dedup_key_guard("guard-independent-b");
        assert!(b.try_lock().is_ok(), "a different key must not be blocked");
    }

    /// Exactly one concurrent claimant may win a decision id. The ws loop used
    /// to handle one request at a time, so a check-then-record pair was safe;
    /// once handlers run concurrently, two duplicate answers (the phone's own
    /// resend racing the original) can both pass the check and get delivered
    /// twice — for a parked card that means two `claude --resume` turns.
    ///
    /// This is a race, so it is pinned by piling 32 threads onto one barrier
    /// rather than by construction; against the two-lock version it fails
    /// consistently, which is what makes it a real red light.
    #[test]
    fn only_one_concurrent_claimant_wins_a_decision_id() {
        use std::sync::atomic::AtomicUsize;
        use std::sync::{Arc, Barrier};

        // Distinct id per run so a previously claimed id can't mask the race.
        let id = format!("race-{}", now_ms());
        let threads = 32;
        let barrier = Arc::new(Barrier::new(threads));
        let winners = Arc::new(AtomicUsize::new(0));

        let handles: Vec<_> = (0..threads)
            .map(|_| {
                let barrier = Arc::clone(&barrier);
                let winners = Arc::clone(&winners);
                let id = id.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    if claim_decision_answer(&id) {
                        winners.fetch_add(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("claim thread must not panic");
        }

        assert_eq!(
            winners.load(Ordering::SeqCst),
            1,
            "a decision id may be delivered once; extra winners double-deliver the answer"
        );
    }

    /// Releasing a claim after a failed delivery lets a genuine retry through —
    /// otherwise a delivery that errored would be swallowed as an idempotent
    /// no-op forever and the card could never be answered.
    #[test]
    fn released_claim_can_be_reclaimed() {
        let id = format!("release-{}", now_ms());
        assert!(claim_decision_answer(&id), "first claim wins");
        assert!(!claim_decision_answer(&id), "second claim is a dedup hit");
        release_decision_answer(&id);
        assert!(
            claim_decision_answer(&id),
            "a released id is claimable again"
        );
    }

    /// A relay that accepts the TCP connection and then never speaks must not
    /// park the connect future forever: `connect_ws` has to honour its own
    /// deadline. Without it `ws_run_loop` is stranded inside this await — no
    /// reconnect, no log line, and `WS_STARTED` stuck `true` so nothing can
    /// take over — which is how the desktop silently left the relay channel on
    /// 2026-08-01 and every phone answer lost its receiver.
    ///
    /// The listener accepts and holds the connection without writing a byte,
    /// which is exactly the stalled-handshake shape. The outer bound only
    /// exists so a regression fails loudly instead of hanging the suite.
    #[tokio::test(flavor = "multi_thread")]
    async fn connect_ws_gives_up_on_a_silent_peer() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback listener");
        let addr = listener.local_addr().expect("listener addr");
        // Accept and hold: never write, never close.
        let _accepting = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((sock, _)) = listener.accept().await {
                held.push(sock);
            }
        });

        let url = format!("ws://{addr}/ws");
        let outcome = tokio::time::timeout(
            Duration::from_secs(3),
            connect_ws(&url, Duration::from_millis(300)),
        )
        .await;

        let inner = outcome.expect(
            "connect_ws must return on its own deadline; it parked instead, \
             which strands the reconnect loop forever",
        );
        assert!(
            inner.is_err(),
            "a peer that never completes the handshake is not a connection"
        );
    }

    /// A handler that panics must still produce a frame. Before this, the join
    /// error collapsed to "no reply" and the phone could not tell a crashed
    /// handler from a dead link — it sat on the request for its whole timeout.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_panicking_handler_answers_with_an_error_frame() {
        let _guard = fleet_home_lock();
        *ENC_KEY.lock().unwrap() = Some([7u8; 32]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
        *OUT_TX.lock().unwrap() = Some(tx);

        dispatch_inbound(
            json!({ "event": "req", "method": "tail", "req_id": "r-panic" }),
            |_| panic!("handler exploded"),
        )
        .await;

        let out = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("a panicking handler must answer, not go silent")
            .expect("outbound channel stays open");
        let Outbound::Text(text) = out;
        let reply = decode_out(&text);
        assert_eq!(reply["req_id"], "r-panic");
        assert_eq!(reply["ok"], false);
        assert!(
            reply["error"].as_str().unwrap_or_default().contains("tail"),
            "the error must name the method that panicked, got {:?}",
            reply["error"]
        );

        *OUT_TX.lock().unwrap() = None;
        *ENC_KEY.lock().unwrap() = None;
    }

    /// The pure gzip-gate decision — no global state, safe to run alone.
    #[test]
    fn should_gzip_matrix() {
        let big = SESSIONS_COMPRESS_MIN_BYTES;
        let small = SESSIONS_COMPRESS_MIN_BYTES - 1;
        // Below threshold → never gzip, regardless of client support.
        assert!(!should_gzip(small, true));
        // Large + all clients can inflate → gzip.
        assert!(should_gzip(big, true));
        // Large but a client can't inflate → seal uncompressed.
        assert!(!should_gzip(big, false));
    }

    /// A small payload seals into an opaque `{enc:"box"}` envelope that leaks no
    /// plaintext to the relay, yet a paired peer opens it back to the original.
    #[test]
    fn encode_payload_seals_and_roundtrips_small() {
        // ENC_KEY is a process global the ws thread owns in production; pin it
        // under the shared lock so parallel encode-exercising tests don't race
        // it between this test's seal and open.
        let _guard = fleet_home_lock();
        *ENC_KEY.lock().unwrap() = Some([7u8; 32]);
        let payload = json!({ "event": "reply", "req_id": "r1", "ok": true, "data": 42 });
        let Outbound::Text(text) = encode_payload(&payload);
        // The wire carries no business fields — only the sealed envelope.
        let frame: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(frame["payload"]["enc"], "box");
        assert!(
            frame["payload"].get("event").is_none(),
            "no plaintext event on the wire"
        );
        assert!(
            !text.contains("\"reply\""),
            "no plaintext leaks into the frame"
        );
        assert!(
            frame["payload"].get("z").is_none(),
            "small payload not gzipped"
        );
        // A peer with the same key opens it back to the original.
        assert_eq!(decode_out(&text), payload);
        *ENC_KEY.lock().unwrap() = None;
    }

    /// A large payload is gzipped before sealing (`z:true`) and still opens back
    /// to the exact original — proving compress-then-encrypt round-trips.
    #[test]
    fn encode_payload_gzips_then_seals_large() {
        let _guard = fleet_home_lock();
        *ENC_KEY.lock().unwrap() = Some([7u8; 32]);
        clear_clients();
        // A gzip-capable client on the channel unlocks compression.
        handle_client_payload(&hello_gzip("g1", true));

        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let many: Vec<Value> = (0..200)
            .map(|i| {
                json!({"id": format!("session-{i}"), "isSubagent": false,
                            "lastActivityMs": i, "workspaceName": "some-workspace-name",
                            "entrypoint": NEW_SESSION_ENTRYPOINT})
            })
            .collect();
        let slim = slim_sessions_snapshot(&Value::Array(many));
        let payload = json!({ "event": "sessions", "sessions": slim });
        assert!(
            payload.to_string().len() >= SESSIONS_COMPRESS_MIN_BYTES,
            "test data must exceed the gzip threshold"
        );

        let Outbound::Text(text) = encode_payload(&payload);
        let frame: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(frame["payload"]["enc"], "box");
        assert_eq!(
            frame["payload"]["z"], true,
            "large payload gzipped before sealing"
        );
        // Ciphertext is far smaller than the plaintext JSON despite base64.
        assert!(
            text.len() < payload.to_string().len(),
            "gzip-then-seal must shrink a large snapshot"
        );
        // Opens back to the exact original after inflate.
        assert_eq!(decode_out(&text), payload);
        clear_clients();
        *ENC_KEY.lock().unwrap() = None;
    }

    /// The gzip roundtrip helpers used by the transport layer round-trip bytes.
    #[test]
    fn gzip_bytes_roundtrips() {
        let raw = "x".repeat(10_000);
        let gz = gzip_bytes(raw.as_bytes()).expect("gzip");
        assert!(gz.len() < raw.len(), "gzip must shrink repetitive data");
        assert_eq!(gunzip_bytes(&gz).expect("gunzip"), raw.as_bytes());
    }

    /// `today_usage` is a projection of the session list, not a reason to walk
    /// the disk again. It is the phone's most expensive method by far — measured
    /// at 319–615ms per call on a host with ~400 recent transcripts, against
    /// 0–1ms for every other polled method — and the phone polls it every 20s
    /// while the 5s result cache is always stale by then. So when the host has
    /// already got the list, the handler must read *that* and never scan.
    #[test]
    fn today_usage_projects_the_provided_session_list_without_scanning() {
        let _guard = fleet_home_lock();
        // Today's usage is folded from the session's transcript, so the sentinel
        // needs a real one: a single today-stamped turn whose token figures no
        // scan of this machine could plausibly produce.
        let dir = std::env::temp_dir().join("fleet-relay-today-usage-sentinel");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("warm-sentinel.jsonl");
        std::fs::write(
            &path,
            serde_json::json!({
                "type": "assistant",
                "timestamp": chrono::Local::now().to_rfc3339(),
                "message": {
                    "id": "sentinel-turn",
                    "model": "claude-sonnet-4-5",
                    "stop_reason": "end_turn",
                    "usage": { "input_tokens": 4_242, "output_tokens": 777 }
                }
            })
            .to_string(),
        )
        .unwrap();
        let now_ms = chrono::Local::now().timestamp_millis().max(0) as u64;
        let sentinel = crate::session::SessionInfo {
            id: "warm-sentinel".to_string(),
            created_at_ms: now_ms,
            last_activity_ms: now_ms,
            jsonl_path: path.to_string_lossy().to_string(),
            agent_source: "claude-code".to_string(),
            ..Default::default()
        };
        set_sessions_provider(move || Some(vec![sentinel.clone()]));
        // The handler memoises per key; a sibling test's value would mask this one.
        *RESULT_CACHE.lock().unwrap() = None;

        let usage = serve_today_usage(&json!({})).expect("today_usage answers");

        assert_eq!(
            usage["outputTokens"], 777,
            "the provided list is the input — a rescan would report this host's real sessions"
        );
        assert_eq!(usage["inputTokens"], 4_242);
        assert_eq!(usage["sessionCount"], 1);

        *SESSIONS_PROVIDER.lock().unwrap() = None;
        *RESULT_CACHE.lock().unwrap() = None;
    }

    /// The on-connect push ran inline in the ws `select!` arm, so a slow
    /// provider — the desktop's waits on the `sessions` mutex a rescan holds —
    /// froze the read loop, the ping and every outbound frame along with it.
    /// Long enough and the connection times its own heartbeat out, reconnects,
    /// and lands right back here. It must hand the work off and return at once.
    #[tokio::test(flavor = "multi_thread")]
    async fn on_connect_push_does_not_block_the_ws_runtime() {
        let _guard = fleet_home_lock();
        set_sessions_provider(|| {
            std::thread::sleep(Duration::from_millis(150));
            Some(vec![crate::session::SessionInfo {
                id: "slow-provider".to_string(),
                ..Default::default()
            }])
        });

        let started = std::time::Instant::now();
        let push = push_snapshot_on_connect();
        let elapsed = started.elapsed();

        assert!(
            elapsed < Duration::from_millis(50),
            "the caller must not wait on the provider; it took {elapsed:?}"
        );

        // Wait the handed-off push out while still holding the lock. Clearing
        // the provider is not enough: the blocking task may not have started
        // yet, and the runtime is only dropped after `_guard` is released, so
        // the push used to run inside the next test — reading its provider,
        // arming its throttle and swallowing its frame.
        push.expect("a runtime is present, so the push is handed off")
            .await
            .expect("the handed-off push completes");
        *SESSIONS_PROVIDER.lock().unwrap() = None;
    }

    /// The access envelope six phone methods gate on is a projection of the
    /// session list too. Re-walking every transcript per call is what made the
    /// repository page outlast the phone's 15s request timeout on a real host.
    #[test]
    fn known_workspaces_projects_the_provided_session_list_without_scanning() {
        let _guard = fleet_home_lock();
        let sentinel = crate::session::SessionInfo {
            id: "warm-workspace-sentinel".to_string(),
            workspace_path: "/tmp/fleet-known-workspaces-sentinel".to_string(),
            ..Default::default()
        };
        set_sessions_provider(move || Some(vec![sentinel.clone()]));

        // The pre-memo build, so this asserts the projection rather than
        // racing whatever a sibling test left in the shared result cache.
        // `known_workspaces` puts the same value behind `cached_by_key`, whose
        // collapse is covered by `cached_by_key_collapses_callers_and_expires`.
        let paths = build_known_workspaces();

        // The provided list is the only session-derived input; the rest of the
        // envelope is this host's hand-added browse paths, same as the desktop.
        let expected = crate::file_explorer::browsable_workspaces(&[
            "/tmp/fleet-known-workspaces-sentinel".to_string(),
        ]);
        assert_eq!(
            paths, expected,
            "a rescan would report this host's real session workspaces, not the sentinel"
        );
        assert!(paths.contains(&"/tmp/fleet-known-workspaces-sentinel".to_string()));

        *SESSIONS_PROVIDER.lock().unwrap() = None;
    }

    /// Every host registers its provider before its first scan has filled the
    /// list, so an empty vec means "not scanned yet" and must not be served as
    /// an answer — see `provided_sessions`.
    #[test]
    fn an_empty_provided_list_is_not_an_authoritative_answer() {
        let _guard = fleet_home_lock();
        set_sessions_provider(|| Some(Vec::new()));
        assert!(
            provided_sessions().is_none(),
            "an unscanned host must fall back, not report zero"
        );
        *SESSIONS_PROVIDER.lock().unwrap() = None;
    }

    #[test]
    fn on_connect_push_emits_current_snapshot_via_provider() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;

        // Observable outbound channel so send_out's frames can be inspected.
        let _guard = fleet_home_lock();
        *ENC_KEY.lock().unwrap() = Some([7u8; 32]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
        *OUT_TX.lock().unwrap() = Some(tx);
        // Simulate an authed channel with one phone attached, freshly connected:
        // dedup hash reset and no prior push to throttle against.
        CONNECTED.store(true, Ordering::SeqCst);
        CLIENTS.store(1, Ordering::SeqCst);
        SESSIONS_LAST_HASH.store(0, Ordering::SeqCst);
        *SESSIONS_LAST_SENT.lock().unwrap() = None;

        // No provider (the `fleet serve` fallback, and the pre-fix desktop
        // behaviour): a connect pushes nothing — the phone would sit blank until
        // the next scan-driven change. This is exactly the bug being fixed.
        *SESSIONS_PROVIDER.lock().unwrap() = None;
        push_snapshot_on_connect();
        assert!(
            rx.try_recv().is_err(),
            "no provider → no on-connect push (pre-fix state)"
        );

        // With a provider registered (the desktop LocalBackend path), a joining
        // phone gets the current snapshot on its hello, no scan tick required.
        // Big enough to cross the gzip threshold.
        set_sessions_provider(|| {
            Some(
                (0..40)
                    .map(|i| crate::session::SessionInfo {
                        id: format!("s{i}"),
                        workspace_name: "w".to_string(),
                        last_activity_ms: i,
                        last_message_preview: Some("preview text ".repeat(10)),
                        entrypoint: Some(NEW_SESSION_ENTRYPOINT.to_string()),
                        ..Default::default()
                    })
                    .collect(),
            )
        });
        clear_clients();
        SNAPSHOT_AWAITS_HELLO.store(true, Ordering::SeqCst);

        // Presence alone pushes nothing: nobody's gzip support is known yet.
        push_snapshot_now();
        assert!(
            rx.try_recv().is_err(),
            "no hello yet → nothing ships (it would ship uncompressed)"
        );

        handle_client_payload(&hello_gzip("p1", true));
        let out = rx.try_recv().expect("the joining client's hello pushes a frame");
        let Outbound::Text(text) = out;
        let frame: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(
            frame["payload"]["z"], true,
            "the full snapshot is gzipped once the client's hello is on record"
        );
        // The payload crosses the relay sealed; a paired peer opens it.
        let payload = decode_out(&text);
        assert_eq!(payload["event"], "sessions");
        assert_eq!(payload["sessions"].as_array().unwrap().len(), 40);
        assert!(
            !SNAPSHOT_AWAITS_HELLO.load(Ordering::SeqCst),
            "the hello consumed the pending push"
        );

        // A later heartbeat from the same, still-fresh client pushes nothing more.
        handle_client_payload(&hello_gzip("p1", true));
        assert!(rx.try_recv().is_err(), "a routine heartbeat is not a join");

        // Reset shared globals so sibling tests start from a known state.
        clear_clients();
        *SESSIONS_PROVIDER.lock().unwrap() = None;
        *OUT_TX.lock().unwrap() = None;
        *ENC_KEY.lock().unwrap() = None;
        CONNECTED.store(false, Ordering::SeqCst);
        CLIENTS.store(0, Ordering::SeqCst);
        SESSIONS_LAST_HASH.store(0, Ordering::SeqCst);
        *SESSIONS_LAST_SENT.lock().unwrap() = None;
    }

    /// The pure per-id diff — new/changed sessions become `upsert`, vanished
    /// ids become `remove`, unchanged ones are omitted. No globals, safe alone.
    #[test]
    fn diff_snapshot_keys_upsert_and_remove_by_id() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let ep = NEW_SESSION_ENTRYPOINT;
        let base_list = slim_sessions_snapshot(&json!([
            {"id": "s1", "lastActivityMs": 3, "entrypoint": ep},
            {"id": "s2", "lastActivityMs": 2, "entrypoint": ep},
            {"id": "s3", "lastActivityMs": 1, "entrypoint": ep},
        ]));
        let baseline = per_id_hashes(&base_list);

        // s1 unchanged, s2 changed (activity bump), s4 new, s3 gone.
        let next = slim_sessions_snapshot(&json!([
            {"id": "s1", "lastActivityMs": 3, "entrypoint": ep},
            {"id": "s2", "lastActivityMs": 9, "entrypoint": ep},
            {"id": "s4", "lastActivityMs": 4, "entrypoint": ep},
        ]));
        let (upsert, mut remove) = diff_snapshot(&baseline, &next);

        let mut up_ids: Vec<&str> = upsert.iter().filter_map(|s| s["id"].as_str()).collect();
        up_ids.sort_unstable();
        assert_eq!(
            up_ids,
            vec!["s2", "s4"],
            "only changed + new ship as upsert"
        );
        remove.sort();
        assert_eq!(
            remove,
            vec!["s3".to_string()],
            "vanished id ships as remove"
        );

        // Identical snapshot → nothing to send.
        let (u2, r2) = diff_snapshot(&per_id_hashes(&next), &next);
        assert!(u2.is_empty() && r2.is_empty(), "no change → empty delta");
    }

    /// The delta capability gate mirrors the gzip gate: every live client must
    /// opt in, and an empty registry never deltas. Shares the global registry,
    /// so it runs under the home lock and cleans up.
    #[test]
    fn all_clients_support_delta_gate() {
        let _guard = fleet_home_lock();
        clear_clients();
        assert!(!all_clients_support_delta(), "empty registry → never delta");
        handle_client_payload(&hello_delta("d1", true));
        assert!(
            all_clients_support_delta(),
            "sole delta-capable client → delta"
        );
        // A legacy client (no flag → default false) vetoes deltas channel-wide.
        handle_client_payload(&hello("legacy", "old PWA", false));
        assert!(
            !all_clients_support_delta(),
            "one legacy client forces full snapshots"
        );
        clear_clients();
    }

    /// End-to-end through the sealed channel: the first push after a baseline
    /// reset is a full `sessions` snapshot; a following change ships as a
    /// `sessions_delta` carrying only the changed/added rows and removed ids;
    /// and a legacy client on the channel forces a full snapshot again.
    #[test]
    fn publish_sessions_emits_full_then_delta() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let ep = NEW_SESSION_ENTRYPOINT;
        let _guard = fleet_home_lock();
        *ENC_KEY.lock().unwrap() = Some([7u8; 32]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
        *OUT_TX.lock().unwrap() = Some(tx);
        CONNECTED.store(true, Ordering::SeqCst);
        CLIENTS.store(1, Ordering::SeqCst);
        clear_clients();
        reset_sessions_dedup();
        *SESSIONS_LAST_SENT.lock().unwrap() = None;
        handle_client_payload(&hello_delta("d1", true));

        // First push after a reset → full snapshot (no baseline to diff against).
        publish_sessions(&json!([
            {"id": "s1", "isSubagent": false, "lastActivityMs": 3, "entrypoint": ep},
            {"id": "s2", "isSubagent": false, "lastActivityMs": 2, "entrypoint": ep},
            {"id": "s3", "isSubagent": false, "lastActivityMs": 1, "entrypoint": ep},
        ]));
        let Outbound::Text(t1) = rx.try_recv().expect("first push emits a frame");
        let full = decode_out(&t1);
        assert_eq!(full["event"], "sessions", "first push is a full snapshot");
        assert_eq!(full["sessions"].as_array().unwrap().len(), 3);

        // Second push, one changed + one new + one gone → a delta with just those.
        *SESSIONS_LAST_SENT.lock().unwrap() = None; // bypass the 2s throttle in-test
        publish_sessions(&json!([
            {"id": "s1", "isSubagent": false, "lastActivityMs": 3, "entrypoint": ep},
            {"id": "s2", "isSubagent": false, "lastActivityMs": 9, "entrypoint": ep},
            {"id": "s4", "isSubagent": false, "lastActivityMs": 4, "entrypoint": ep},
        ]));
        let Outbound::Text(t2) = rx.try_recv().expect("second push emits a frame");
        let delta = decode_out(&t2);
        assert_eq!(delta["event"], "sessions_delta", "second push is a delta");
        let mut up_ids: Vec<&str> = delta["upsert"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|s| s["id"].as_str())
            .collect();
        up_ids.sort_unstable();
        assert_eq!(up_ids, vec!["s2", "s4"]);
        assert_eq!(delta["remove"].as_array().unwrap(), &vec![json!("s3")]);

        // A legacy client joins → the gate closes, next push is full again.
        handle_client_payload(&hello("legacy", "old PWA", false));
        *SESSIONS_LAST_SENT.lock().unwrap() = None;
        publish_sessions(&json!([
            {"id": "s2", "isSubagent": false, "lastActivityMs": 10, "entrypoint": ep},
        ]));
        let Outbound::Text(t3) = rx.try_recv().expect("third push emits a frame");
        assert_eq!(
            decode_out(&t3)["event"],
            "sessions",
            "legacy client forces full"
        );

        // Reset shared globals for sibling tests.
        clear_clients();
        reset_sessions_dedup();
        *OUT_TX.lock().unwrap() = None;
        *ENC_KEY.lock().unwrap() = None;
        CONNECTED.store(false, Ordering::SeqCst);
        CLIENTS.store(0, Ordering::SeqCst);
        *SESSIONS_LAST_SENT.lock().unwrap() = None;
    }

    /// The throttle must defer a snapshot, not discard it.
    ///
    /// The update that matters most — "the turn finished, this session is
    /// idle" — is the one after which nothing else is written, so when it lands
    /// inside the 2s window there is no later publish to carry it. Dropping it
    /// left the phone showing the previous state indefinitely.
    #[test]
    fn throttled_snapshot_is_republished_on_the_trailing_edge() {
        use crate::session_launch::NEW_SESSION_ENTRYPOINT;
        let ep = NEW_SESSION_ENTRYPOINT;
        let _guard = fleet_home_lock();
        *ENC_KEY.lock().unwrap() = Some([7u8; 32]);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
        *OUT_TX.lock().unwrap() = Some(tx);
        CONNECTED.store(true, Ordering::SeqCst);
        CLIENTS.store(1, Ordering::SeqCst);
        clear_clients();
        reset_sessions_dedup();
        *SESSIONS_LAST_SENT.lock().unwrap() = None;
        *SESSIONS_PENDING.lock().unwrap() = None;
        upsert_client(&hello_delta("d1", true));

        // First push goes out and arms the throttle.
        publish_sessions(&json!([
            {"id": "s1", "isSubagent": false, "lastActivityMs": 1, "entrypoint": ep},
        ]));
        rx.try_recv().expect("first push emits a frame");

        // Second push lands inside the window: held, not sent.
        publish_sessions(&json!([
            {"id": "s1", "isSubagent": false, "lastActivityMs": 2, "entrypoint": ep},
        ]));
        assert!(
            rx.try_recv().is_err(),
            "a throttled push must not go out immediately"
        );
        assert!(
            SESSIONS_PENDING.lock().unwrap().is_some(),
            "a throttled push must be held for the trailing edge, not dropped"
        );

        // A flush while the window is still open changes nothing.
        flush_pending_sessions();
        assert!(rx.try_recv().is_err(), "the window has not closed yet");
        assert!(SESSIONS_PENDING.lock().unwrap().is_some());

        // Window closes → the held snapshot is published, exactly once.
        *SESSIONS_LAST_SENT.lock().unwrap() = None;
        flush_pending_sessions();
        let Outbound::Text(t) = rx.try_recv().expect("the held snapshot is published");
        let frame = decode_out(&t);
        assert!(
            frame["event"] == "sessions" || frame["event"] == "sessions_delta",
            "unexpected frame: {frame}"
        );
        assert!(
            SESSIONS_PENDING.lock().unwrap().is_none(),
            "a published snapshot must be cleared, or it would be replayed"
        );
        flush_pending_sessions();
        assert!(
            rx.try_recv().is_err(),
            "nothing is held, so nothing is republished"
        );

        clear_clients();
        reset_sessions_dedup();
        *OUT_TX.lock().unwrap() = None;
        *ENC_KEY.lock().unwrap() = None;
        CONNECTED.store(false, Ordering::SeqCst);
        CLIENTS.store(0, Ordering::SeqCst);
        *SESSIONS_LAST_SENT.lock().unwrap() = None;
        *SESSIONS_PENDING.lock().unwrap() = None;
    }

    fn hello_delta(client_id: &str, supports_delta: bool) -> Value {
        json!({
            "event": "client_hello",
            "clientId": client_id,
            "label": "x",
            "platform": "harmony",
            "pushSubscribed": false,
            "supportsDelta": supports_delta,
        })
    }

    /// Regression: the repo handlers must NOT double-wrap their core `Result`.
    /// `serde_json::to_value(repo_detail(..))` serialises the `Result` itself as
    /// serde's externally-tagged enum (`{"Ok": {..}}` / `{"Err": ".."}`), so a
    /// core error was buried inside a *successful* `{"Err": ".."}` frame and a
    /// success arrived as `{"Ok": {..}}` — the client's `detail.worktrees` was
    /// then `undefined` and both mobile clients crashed on the detail page.
    /// A fake root is never a known workspace, so `repo_detail` errors; the
    /// handler must surface that as a protocol `Err`, not a wrapped `Ok`.
    #[test]
    fn repo_handlers_propagate_core_error_not_wrapped_ok() {
        let params = json!({ "root": "/nonexistent/fleet-repo-xyz" });
        assert!(
            serve_repo_detail(&params).is_err(),
            "repo_detail handler must propagate the core Err, not a wrapped Ok",
        );
        assert!(
            serve_repo_push(&params).is_err(),
            "repo_push handler must propagate the core Err, not a wrapped Ok",
        );
        assert!(
            serve_repo_pull(&params).is_err(),
            "repo_pull handler must propagate the core Err, not a wrapped Ok",
        );
    }

    // ── transcript slimming keeps the fields the redesigned detail view reads ──

    /// Regression: UI classification fields were missing from `TAIL_MSG_FIELDS`,
    /// so the phone's `isMetaRow` (which requires `msg.isMeta`) never matched over
    /// the relay — SKILL.md injections rendered as full-length user bubbles
    /// instead of folding into a MetaFoldCard.
    #[test]
    fn slim_tail_keeps_meta_flags() {
        let msgs = vec![json!({
            "type": "user",
            "uuid": "u1",
            "isMeta": true,
            "sourceToolUseID": "toolu_abc",
            "fleetEvent": { "kind": "watch", "status": "fired", "id": "w1" },
            "cwd": "/somewhere",
            "message": { "role": "user", "content": "injected SKILL.md body" }
        })];
        let slim = slim_tail_messages(msgs);
        assert_eq!(
            slim[0]["isMeta"],
            json!(true),
            "isMeta must survive slimming"
        );
        assert_eq!(
            slim[0]["sourceToolUseID"],
            json!("toolu_abc"),
            "sourceToolUseID must survive slimming"
        );
        assert_eq!(slim[0]["fleetEvent"]["kind"], json!("watch"));
        let pending = slim_tail_messages(vec![json!({"type": "user", "fleetPending": true})]);
        assert_eq!(pending[0]["fleetPending"], json!(true), "fleetPending must survive slimming");
        assert!(
            slim[0].get("cwd").is_none(),
            "bookkeeping fields stay stripped"
        );
    }

    /// The redesigned view shows one `↑in ↓out · model` line per turn and uses
    /// `stop_reason` to tell whether a work run terminated. Only the two token
    /// counters survive from `usage` — cache bookkeeping stays stripped.
    #[test]
    fn slim_tail_keeps_turn_usage_fields() {
        let msgs = vec![json!({
            "type": "assistant",
            "uuid": "a1",
            "message": {
                "role": "assistant",
                "model": "claude-opus-4-8",
                "stop_reason": "end_turn",
                "usage": {
                    "input_tokens": 1200,
                    "output_tokens": 340,
                    "cache_read_input_tokens": 99999,
                    "cache_creation_input_tokens": 5
                },
                "content": [{ "type": "text", "text": "done" }]
            }
        })];
        let slim = slim_tail_messages(msgs);
        let m = &slim[0]["message"];
        assert_eq!(m["model"], json!("claude-opus-4-8"));
        assert_eq!(m["stop_reason"], json!("end_turn"));
        assert_eq!(m["usage"]["input_tokens"], json!(1200));
        assert_eq!(m["usage"]["output_tokens"], json!(340));
        assert!(
            m["usage"].get("cache_read_input_tokens").is_none(),
            "cache counters are not rendered and must stay stripped"
        );
    }

    /// Error badges on tool chips need the `tool_result` block's `is_error` bit;
    /// the result `content` itself stays stripped (fetched on demand instead).
    #[test]
    fn slim_tail_keeps_tool_result_error_bit() {
        let msgs = vec![json!({
            "type": "user",
            "uuid": "u2",
            "message": {
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": "toolu_x",
                    "is_error": true,
                    "content": [{ "type": "text", "text": "boom stack trace ..." }]
                }]
            }
        })];
        let slim = slim_tail_messages(msgs);
        let block = &slim[0]["message"]["content"][0];
        assert_eq!(block["tool_use_id"], json!("toolu_x"));
        assert_eq!(
            block["is_error"],
            json!(true),
            "is_error must survive slimming"
        );
        assert!(
            block.get("content").is_none(),
            "tool_result bodies stay stripped from the skeleton stream"
        );
    }

    /// A `fleet__job run` result keeps its job id as `_job`, and the call keeps
    /// `command` / `need`: the phone's job card finds the job in the resource
    /// queue by that id and shows what it runs and queues for.
    #[test]
    fn slim_tail_keeps_a_job_runs_id_command_and_needs() {
        let slim = slim_tail_messages(vec![
            json!({
                "type": "assistant",
                "uuid": "a1",
                "message": { "role": "assistant", "content": [{
                    "type": "tool_use", "id": "toolu_j", "name": "mcp__fleet__fleet__job",
                    "input": { "action": "run", "command": "pnpm e2e", "need": ["test-db", "gpu:1"],
                               "note": "e2e suite", "cwd": "/tmp/x" }
                }]}
            }),
            json!({
                "type": "user",
                "uuid": "u1",
                "message": { "role": "user", "content": [{
                    "type": "tool_result", "tool_use_id": "toolu_j",
                    "content": "ok: job p1a1fc3d8e44 started in /w.\nlog: /l\nresources: test-db, gpu:1 — …"
                }]}
            }),
        ]);
        let input = &slim[0]["message"]["content"][0]["input"];
        assert_eq!(input["command"], json!("pnpm e2e"));
        assert_eq!(input["need"], json!(["test-db", "gpu:1"]));
        assert!(input.get("cwd").is_none(), "cwd is not something the card shows");
        assert_eq!(slim[1]["message"]["content"][0]["_job"], json!({ "id": "p1a1fc3d8e44" }));
    }

    #[test]
    fn job_digest_ignores_other_results() {
        for text in ["ok: checked P1 in plan", "job p1 stopped: wake failed: x", "ok: job  started"] {
            let block = json!({ "type": "tool_result", "content": text });
            assert!(job_run_summary(block.as_object().unwrap()).is_none(), "{text}");
        }
    }

    /// The two ingest confirmations survive the strip as a tiny `_ingest`, so
    /// the phone can show what a run actually produced instead of a bare
    /// "output" chip. Everything the card needs — id/slug and title — lives in
    /// text the tail otherwise drops.
    #[test]
    fn slim_tail_summarizes_an_ingest() {
        let record = |content: Value| {
            json!({
                "type": "user",
                "uuid": "u9",
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_i", "content": content }
                ]}
            })
        };

        let slim = slim_tail_messages(vec![record(json!(
            "Stored artifact 20260909-080326 — 9/8 对外更新日志 (markdown, 12345 bytes), \
             copied. It is now on the 产出 page."
        ))]);
        let g = &slim[0]["message"]["content"][0]["_ingest"];
        assert_eq!(g["kind"], json!("artifact"));
        assert_eq!(g["id"], json!("20260909-080326"));
        assert_eq!(g["title"], json!("9/8 对外更新日志"));
        assert_eq!(g["akind"], json!("markdown"));
        assert_eq!(g["bytes"], json!(12345));

        // A title with its own parenthesis: the LAST `(kind, n bytes)` wins.
        let slim = slim_tail_messages(vec![record(json!(
            "Stored artifact a1 — Q3 报表 (最终版) (xlsx, 9 bytes), hard-linked. It is now on the 产出 page.\n\
             Filed in NEW folder '报表' (reason: none fits (really))."
        ))]);
        let g = &slim[0]["message"]["content"][0]["_ingest"];
        assert_eq!(g["title"], json!("Q3 报表 (最终版)"));
        assert_eq!(g["akind"], json!("xlsx"));

        // The array form of a tool_result body parses the same.
        let slim = slim_tail_messages(vec![record(json!([
            { "type": "text", "text": "Published arch/overview (version v3, 3 total). title: 架构总览\nFiled in folder '架构'." }
        ]))]);
        let g = &slim[0]["message"]["content"][0]["_ingest"];
        assert_eq!(g["kind"], json!("wiki"));
        assert_eq!(g["slug"], json!("arch/overview"));
        assert_eq!(g["version"], json!("v3"));
        assert_eq!(g["title"], json!("架构总览"));

        // Anything else stays unsummarized — no card, rather than a wrong one.
        let slim = slim_tail_messages(vec![record(json!("Deleted artifact a1."))]);
        assert!(slim[0]["message"]["content"][0].get("_ingest").is_none());
    }

    /// The parser above reads a *sentence*, so a reworded format string in
    /// `mcp_control` would silently stop producing cards rather than fail to
    /// compile. Assert the two literals it depends on.
    #[test]
    fn ingest_wording_matches_mcp_control() {
        let src = include_str!("mcp_control.rs");
        assert!(src.contains("Stored artifact {} — {} ({}, {} bytes){}. It is now on the 产出 page.\\n{}"));
        assert!(src.contains("Published {} (version {}, {} total). title: {}\\n{}"));
    }

    /// `toolUseResult` is stripped as a whole, but its stats survive as a tiny
    /// `_digest` on the record's `tool_result` block — the phone's stat chips
    /// without the bodies.
    #[test]
    fn slim_tail_digests_tool_result_stats() {
        let record = |tool_use_result: Value| {
            json!({
                "type": "user",
                "uuid": "u3",
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_d", "content": "big blob" }
                ]},
                "toolUseResult": tool_use_result
            })
        };

        // Edit/Write → ± line counts from structuredPatch.
        let slim = slim_tail_messages(vec![record(json!({
            "filePath": "/a/b.rs",
            "originalFile": "fn main() {}\n",
            "structuredPatch": [
                { "oldStart": 1, "oldLines": 2, "newStart": 1, "newLines": 3,
                  "lines": [" ctx", "+new line", "+another", "-old line"] }
            ]
        }))]);
        let d = &slim[0]["message"]["content"][0]["_digest"];
        assert_eq!(d["added"], json!(2));
        assert_eq!(d["removed"], json!(1));
        assert!(
            slim[0].get("toolUseResult").is_none(),
            "raw toolUseResult still stripped"
        );

        // Bash → stdout/stderr line counts.
        let slim = slim_tail_messages(vec![record(json!({
            "stdout": "one\ntwo\n\n", "stderr": "", "interrupted": false
        }))]);
        let d = &slim[0]["message"]["content"][0]["_digest"];
        assert_eq!(d["stdoutLines"], json!(2));
        assert_eq!(d["stderrLines"], json!(0));
        assert!(d.get("interrupted").is_none(), "false flags stay omitted");

        // Bash → the harness's cwd-restore notice is not the command's output,
        // so it must not inflate stderrLines; a real line alongside it still counts.
        let slim = slim_tail_messages(vec![record(json!({
            "stdout": "",
            "stderr": "\nShell cwd was reset to /Users/h/workspace/foxy",
            "interrupted": false
        }))]);
        assert_eq!(
            slim[0]["message"]["content"][0]["_digest"]["stderrLines"],
            json!(0)
        );
        let slim = slim_tail_messages(vec![record(json!({
            "stdout": "",
            "stderr": "warning: unused\nShell cwd was reset to /Users/h/workspace/foxy",
            "interrupted": false
        }))]);
        assert_eq!(
            slim[0]["message"]["content"][0]["_digest"]["stderrLines"],
            json!(1)
        );

        // Agent → status + totals.
        let slim = slim_tail_messages(vec![record(json!({
            "status": "completed", "totalDurationMs": 120000,
            "totalTokens": 45000, "totalToolUseCount": 12, "prompt": "long ..."
        }))]);
        let d = &slim[0]["message"]["content"][0]["_digest"];
        assert_eq!(d["agentStatus"], json!("completed"));
        assert_eq!(d["durationMs"], json!(120000));
        assert_eq!(d["tokens"], json!(45000));
        assert_eq!(d["toolUses"], json!(12));

        // Grep → files/matches; TodoWrite → done/total.
        let slim = slim_tail_messages(vec![record(json!({
            "numFiles": 3, "numMatches": 17, "truncated": true, "filenames": ["a", "b", "c"]
        }))]);
        let d = &slim[0]["message"]["content"][0]["_digest"];
        assert_eq!(d["files"], json!(3));
        assert_eq!(d["matches"], json!(17));
        assert_eq!(d["truncated"], json!(true));

        let slim = slim_tail_messages(vec![record(json!({
            "oldTodos": [], "newTodos": [
                { "content": "x", "status": "completed" },
                { "content": "y", "status": "pending" }
            ]
        }))]);
        let d = &slim[0]["message"]["content"][0]["_digest"];
        assert_eq!(d["todoDone"], json!(1));
        assert_eq!(d["todoTotal"], json!(2));

        // Errored call: toolUseResult degrades to a bare string → no digest.
        let slim = slim_tail_messages(vec![record(json!("Error: something broke"))]);
        assert!(
            slim[0]["message"]["content"][0].get("_digest").is_none(),
            "string toolUseResult yields no digest"
        );
    }

    /// A Fleet control call keeps the `action` + target ids its rail label is
    /// built from, with free-text intent capped; a non-Fleet tool does not get
    /// the extra keys. Without them every `fleet__plan` row read "plan".
    #[test]
    fn slim_tail_keeps_fleet_control_tool_label_fields() {
        let tool_use = |name: &str, input: Value| {
            json!({
                "type": "assistant", "uuid": "a1",
                "message": { "role": "assistant", "content": [{
                    "type": "tool_use", "id": "toolu_1", "name": name, "input": input
                }]}
            })
        };
        let long_note = "x".repeat(500);
        let slim = slim_tail_messages(vec![tool_use(
            "mcp__fleet__fleet__plan",
            json!({ "action": "check", "plan_id": "evo-purple", "task": "P1",
                    "note": long_note, "goal": "dropped" }),
        )]);
        let input = &slim[0]["message"]["content"][0]["input"];
        assert_eq!(input["action"], "check");
        assert_eq!(input["plan_id"], "evo-purple");
        assert_eq!(input["task"], "P1");
        assert!(input.get("goal").is_none());
        let note = input["note"].as_str().unwrap();
        assert_eq!(note.chars().count(), ASK_SUMMARY_MAX_CHARS + 1);

        let slim = slim_tail_messages(vec![tool_use(
            "Write",
            json!({ "file_path": "/a", "action": "x", "text": "body" }),
        )]);
        let input = &slim[0]["message"]["content"][0]["input"];
        assert_eq!(input["file_path"], "/a");
        assert!(input.get("action").is_none());
        assert!(input.get("text").is_none());
    }

    /// A decision card (`AskUserQuestion` / `fleet__ask` / codex's
    /// `request_user_input`) keeps its whole card in `input.questions`, which
    /// the input whitelist drops — so without `_ask` every decision chip in a
    /// session reads the same bare "decision card" label. Ship the first question's
    /// opening line (the TTS summary line, above the `---` divider) plus the
    /// question count, and digest the chosen answer off `toolUseResult`.
    #[test]
    fn slim_tail_summarizes_decision_cards() {
        let ask_use = |name: &str| {
            json!({
                "type": "assistant", "uuid": "a1",
                "message": { "role": "assistant", "content": [{
                    "type": "tool_use", "id": "toolu_ask", "name": name,
                    "input": { "questions": [
                        { "question": "查清楚了，缺的是一个渲染器。\n\n---\n\n详细报告正文……\n\n按哪个范围做？",
                          "header": "渲染范围", "multiSelect": false,
                          "options": [
                            { "label": "展开体 + 折叠行 chip", "description": "…" },
                            { "label": "只做展开体", "description": "…" }
                          ] },
                        { "question": "第二题", "header": "其二", "multiSelect": false }
                    ]}
                }]}
            })
        };

        for name in [
            "mcp__fleet__fleet__ask",
            "AskUserQuestion",
            "request_user_input",
        ] {
            let slim = slim_tail_messages(vec![ask_use(name)]);
            let block = &slim[0]["message"]["content"][0];
            assert_eq!(
                block["_ask"]["q"],
                json!("查清楚了，缺的是一个渲染器。"),
                "{name}: the chip shows the first question's opening line"
            );
            assert_eq!(block["_ask"]["n"], json!(2), "{name}: question count");
            assert!(
                block["input"].get("questions").is_none(),
                "{name}: the full card body still stays stripped"
            );
        }

        // A non-decision tool grows no `_ask`.
        let slim = slim_tail_messages(vec![json!({
            "type": "assistant", "uuid": "a2",
            "message": { "role": "assistant", "content": [{
                "type": "tool_use", "id": "toolu_b", "name": "Bash",
                "input": { "command": "ls", "description": "list" }
            }]}
        })]);
        assert!(slim[0]["message"]["content"][0].get("_ask").is_none());

        // `fleet__ask` returns its answers as a JSON *string* toolUseResult;
        // AskUserQuestion returns an object. Both digest to the chosen label.
        let result = |tool_use_result: Value| {
            json!({
                "type": "user", "uuid": "u9",
                "message": { "role": "user", "content": [
                    { "type": "tool_result", "tool_use_id": "toolu_ask", "content": "…" }
                ]},
                "toolUseResult": tool_use_result
            })
        };
        let slim = slim_tail_messages(vec![result(json!(
            r#"{"answers":{"查清楚了，缺的是一个渲染器。\n\n---\n\n按哪个范围做？":"展开体 + 折叠行 chip"}}"#
        ))]);
        assert_eq!(
            slim[0]["message"]["content"][0]["_digest"]["answer"],
            json!("展开体 + 折叠行 chip"),
            "string toolUseResult carrying answers digests to the label"
        );
        let slim = slim_tail_messages(vec![result(json!({
            "questions": [{ "question": "Q", "header": "h", "multiSelect": false }],
            "answers": { "Q": "选项甲" }
        }))]);
        assert_eq!(
            slim[0]["message"]["content"][0]["_digest"]["answer"],
            json!("选项甲")
        );
    }

    /// Image blocks ship a server-side JPEG thumbnail instead of the original
    /// base64 (or nothing renderable when the source doesn't decode), and
    /// tool_result-embedded screenshots surface as a capped `_thumbs` list
    /// while the result body stays stripped.
    #[test]
    fn slim_tail_thumbnails_images() {
        use base64::Engine as _;
        // A decodable ~600×400 gradient PNG standing in for a screenshot.
        let mut buf = image::RgbImage::new(600, 400);
        for (x, y, px) in buf.enumerate_pixels_mut() {
            *px = image::Rgb([(x / 4) as u8, (y / 2) as u8, ((x + y) / 8) as u8]);
        }
        let png_b64 = base64::engine::general_purpose::STANDARD.encode(png_of(buf));
        let img_block = |data: &str| {
            json!({ "type": "image",
                    "source": { "type": "base64", "media_type": "image/png", "data": data } })
        };

        // Top-level image block → jpeg thumb under the hard cap, marked _thumb.
        let slim = slim_tail_messages(vec![json!({
            "type": "user", "uuid": "img1",
            "message": { "role": "user", "content": [img_block(&png_b64)] }
        })]);
        let block = &slim[0]["message"]["content"][0];
        assert_eq!(block["_thumb"], json!(true));
        assert_eq!(block["source"]["media_type"], json!("image/jpeg"));
        let thumb_bytes = base64::engine::general_purpose::STANDARD
            .decode(block["source"]["data"].as_str().expect("thumb data"))
            .expect("thumb decodes");
        assert!(
            thumb_bytes.len() <= TAIL_THUMB_HARD_CAP_BYTES,
            "thumb ({}B) must respect the hard cap",
            thumb_bytes.len()
        );
        image::load_from_memory(&thumb_bytes).expect("thumb is a valid image");

        // Undecodable source → old type-only slim form, no source shipped.
        let slim = slim_tail_messages(vec![json!({
            "type": "user", "uuid": "img2",
            "message": { "role": "user", "content": [img_block("AAAAAAAA")] }
        })]);
        let block = &slim[0]["message"]["content"][0];
        assert!(block.get("source").is_none(), "junk image ships no source");
        assert!(block.get("_thumb").is_none());

        // tool_result screenshots → capped `_thumbs`, body still stripped.
        let many: Vec<Value> = (0..5).map(|_| img_block(&png_b64)).collect();
        let slim = slim_tail_messages(vec![json!({
            "type": "user", "uuid": "img3",
            "message": { "role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "toolu_img",
                "content": many
            }] }
        })]);
        let block = &slim[0]["message"]["content"][0];
        assert!(block.get("content").is_none(), "result body stays stripped");
        let thumbs = block["_thumbs"].as_array().expect("thumbs present");
        assert_eq!(
            thumbs.len(),
            TAIL_THUMB_MAX_PER_RESULT,
            "thumb count capped"
        );
    }

    /// A generated-image result keeps its metadata on the phone even though
    /// the body is stripped: provenance verbatim, count and summed size, with
    /// timeline lines never mistaken for outputs.
    #[test]
    fn slim_tail_surfaces_image_result_metadata() {
        let text = "thread_id: img-9b60  (pass this to fleet__image_edit to revise)\n\n\
            2 new image(s):\n\
            - /Users/x/.fleet/generated_images/img-9b60/1.png (3000 bytes)\n\
            - /Users/x/.fleet/generated_images/img-9b60/2.png (500 bytes)\n\n\
            What it did:\n\
            - [image] gpt-image-2.5-flare via chatgpt, quality medium, size 1536x1024\n\
            - [message] copied to /tmp/x.png (9 bytes)\n";
        let slim = slim_tail_messages(vec![json!({
            "type": "user", "uuid": "gen1",
            "message": { "role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "toolu_gen",
                "content": [{ "type": "text", "text": text }]
            }] }
        })]);
        let block = &slim[0]["message"]["content"][0];
        assert!(block.get("content").is_none(), "result body stays stripped");
        assert_eq!(
            block["_image"],
            json!({
                "count": 2,
                "bytes": 3500,
                "prov": "gpt-image-2.5-flare via chatgpt, quality medium, size 1536x1024",
            })
        );

        // Any other result carries no `_image`.
        let slim = slim_tail_messages(vec![json!({
            "type": "user", "uuid": "gen2",
            "message": { "role": "user", "content": [{
                "type": "tool_result", "tool_use_id": "toolu_x", "content": "ok: title set"
            }] }
        })]);
        assert!(slim[0]["message"]["content"][0].get("_image").is_none());
    }

    /// dsh's transcripts carry an image as a store path, not inline base64
    /// (`dsh_attachments::resolve_image_blocks`). The phone renders only what
    /// the relay thumbnails, so that shape has to thumbnail too — and a path
    /// outside the store must not be read at all.
    #[test]
    fn slim_tail_thumbnails_a_store_path_image() {
        use base64::Engine as _;
        let _lock = crate::session::fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!("fleet-relay-path-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialized via fleet_home_lock
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let mut buf = image::RgbImage::new(600, 400);
        for (x, y, px) in buf.enumerate_pixels_mut() {
            *px = image::Rgb([(x / 4) as u8, (y / 2) as u8, ((x + y) / 8) as u8]);
        }
        let stored = crate::user_attachments::ingest_bytes(&png_of(buf), "shot.png").unwrap();

        let path_block = |path: &str| {
            json!({ "type": "user", "uuid": "p1", "message": { "role": "user", "content": [
                { "type": "image",
                  "source": { "type": "path", "media_type": "image/png", "path": path } }
            ]}})
        };

        let slim = slim_tail_messages(vec![path_block(&stored.to_string_lossy())]);
        let block = &slim[0]["message"]["content"][0];
        assert_eq!(block["_thumb"], json!(true));
        assert_eq!(block["source"]["media_type"], json!("image/jpeg"));
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(block["source"]["data"].as_str().expect("thumb data"))
            .expect("thumb decodes");
        assert!(bytes.len() <= TAIL_THUMB_HARD_CAP_BYTES);
        image::load_from_memory(&bytes).expect("thumb is a valid image");

        // A path outside the store is refused: a transcript must not be able to
        // make the relay read arbitrary host files.
        let outside = tmp.join("outside.png");
        std::fs::write(&outside, std::fs::read(&stored).unwrap()).unwrap();
        let slim = slim_tail_messages(vec![path_block(&outside.to_string_lossy())]);
        let block = &slim[0]["message"]["content"][0];
        assert!(
            block.get("source").is_none(),
            "path outside the store ships no source"
        );
        assert!(block.get("_thumb").is_none());

        // SAFETY: serialized via fleet_home_lock
        unsafe {
            match prev {
                Some(v) => std::env::set_var("FLEET_HOME", v),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        std::fs::remove_dir_all(&tmp).ok();
    }

    /// `tool_detail` is the tap-to-expand counterpart of the slim stream: full
    /// input + result for one tool_use_id, previews truncated unless `full`,
    /// screenshots re-encoded into `images` instead of raw base64.
    #[test]
    fn request_tool_detail_expands_one_tool_call() {
        with_temp_home(|| {
            let big_stdout = "y".repeat(10_000);
            let path = write_jsonl(
                "detail.jsonl",
                &[
                    json!({
                        "type": "assistant", "uuid": "a1",
                        "message": { "role": "assistant", "content": [
                            { "type": "tool_use", "id": "toolu_det", "name": "Bash",
                              "input": { "command": "make", "description": "build it" } }
                        ]}
                    }),
                    json!({
                        "type": "user", "uuid": "u1",
                        "message": { "role": "user", "content": [
                            { "type": "tool_result", "tool_use_id": "toolu_det",
                              "content": big_stdout }
                        ]},
                        "toolUseResult": { "stdout": big_stdout, "stderr": "", "interrupted": false }
                    }),
                ],
            );

            // Default: truncated previews + flag.
            let d = request_ok(
                "tool_detail",
                json!({ "path": path, "tool_use_id": "toolu_det" }),
            );
            assert_eq!(d["name"], json!("Bash"));
            assert_eq!(
                d["input"]["command"],
                json!("make"),
                "full input comes back"
            );
            assert_eq!(d["truncated"], json!(true));
            let preview = d["content"].as_str().expect("content preview");
            assert!(
                preview.len() < 3000,
                "content must be a preview, got {}B",
                preview.len()
            );
            assert!(preview.contains("Fleet truncated"));

            // full=true returns the whole body.
            let d = request_ok(
                "tool_detail",
                json!({ "path": path, "tool_use_id": "toolu_det", "full": true }),
            );
            assert!(d.get("truncated").is_none());
            assert_eq!(d["content"].as_str().unwrap().len(), 10_000);
            assert_eq!(d["toolUseResult"]["stdout"].as_str().unwrap().len(), 10_000);

            // Unknown id is a protocol error, not an empty reply.
            assert!(
                serve_tool_detail(&json!({ "path": path, "tool_use_id": "toolu_missing" }))
                    .is_err()
            );
        });
    }

    /// Screenshots inside a tool_result come back as re-encoded `images`, never
    /// as raw base64 in `content` — and never cut to a useless text preview.
    #[test]
    fn request_tool_detail_reencodes_result_images() {
        use base64::Engine as _;
        with_temp_home(|| {
            let mut buf = image::RgbImage::new(600, 400);
            for (x, y, px) in buf.enumerate_pixels_mut() {
                *px = image::Rgb([(x / 4) as u8, (y / 2) as u8, 0]);
            }
            let png_b64 = base64::engine::general_purpose::STANDARD.encode(png_of(buf));
            let path = write_jsonl(
                "detail-img.jsonl",
                &[json!({
                    "type": "user", "uuid": "u1",
                    "message": { "role": "user", "content": [
                        { "type": "tool_result", "tool_use_id": "toolu_shot", "content": [
                            { "type": "text", "text": "screenshot taken" },
                            { "type": "image",
                              "source": { "type": "base64", "media_type": "image/png",
                                          "data": png_b64 } }
                        ]}
                    ]}
                })],
            );

            let d = request_ok(
                "tool_detail",
                json!({ "path": path, "tool_use_id": "toolu_shot" }),
            );
            let images = d["images"].as_array().expect("images list");
            assert_eq!(images.len(), 1);
            let bytes = base64::engine::general_purpose::STANDARD
                .decode(images[0]["data"].as_str().unwrap())
                .expect("image decodes");
            assert!(bytes.len() <= DECISION_ASSET_HARD_CAP_BYTES);
            image::load_from_memory(&bytes).expect("valid image");
            // The raw base64 is gone from the content blocks.
            let blocks = d["content"].as_array().expect("content blocks");
            assert_eq!(blocks[0]["text"], json!("screenshot taken"));
            assert!(blocks[1].get("source").is_none(), "raw base64 stripped");
        });
    }

    // ── Terminal surface ────────────────────────────────────────────────────

    /// Write a proc metadata record straight into the store, the way a live
    /// `spawn_proc` would have left it behind. Exited on purpose: a `running`
    /// record naming a dead host pid gets healed by `list_procs`, which would
    /// make the fixture about healing rather than about this dispatcher.
    fn seed_proc_record(id: &str, workspace: &str, started_ms: u64) {
        let dir = crate::proc_runner::procs_dir().expect("procs dir under FLEET_HOME");
        fs::create_dir_all(&dir).unwrap();
        let rec = json!({
            "id": id,
            "workspacePath": workspace,
            "command": "echo hi",
            "status": "exited",
            "exitCode": 0,
            "startedMs": started_ms,
            "finishedMs": started_ms + 10,
            "cols": 80,
            "rows": 24,
        });
        fs::write(dir.join(format!("{id}.json")), rec.to_string()).unwrap();
    }

    /// The terminal panel is only as reachable as this table: `proc_runner` has
    /// been a complete pty host for months, but until these names existed
    /// here the phone and the browser build could not say any of them — both
    /// transports go through `serve_request` and nothing else.
    #[test]
    fn every_terminal_method_is_wired_into_the_dispatcher() {
        with_temp_home(|| {
            // Params chosen so each call fails (or succeeds) *inside* its
            // handler without spawning anything: a missing/!malformed body is
            // rejected before `proc_runner` ever re-execs a host.
            for method in [
                "host_features",
                "procs",
                "proc_run",
                "proc_output",
                "proc_input",
                "proc_resize",
                "proc_kill",
                "proc_clear",
            ] {
                if let Err(e) = serve_request(method, &json!({})) {
                    assert!(
                        !e.contains("unknown method"),
                        "{method} is not wired into serve_request: {e}"
                    );
                }
            }
            // Control: the table still rejects what it does not know, so the
            // assertion above cannot pass vacuously.
            let err = serve_request("proc_nonsense", &json!({})).unwrap_err();
            assert!(err.contains("unknown method"), "unexpected error: {err}");
        });
    }

    /// Mobile uses this payload to name the paired device. `platform` must be
    /// present and must be a string — without it, the client can't even generate
    /// a fallback name like "macOS device" and has to resort to "device N".
    #[test]
    fn host_identity_always_carries_a_platform_string() {
        with_temp_home(|| {
            let data = serve_request("host_identity", &json!({})).expect("host_identity");
            let platform = data.get("platform").expect("platform key present");
            assert_eq!(platform.as_str(), Some(std::env::consts::OS));
            // Hostname is optional (containers, systems without a name), but if present
            // must be a non-empty string.
            if let Some(h) = data.get("hostname") {
                assert!(
                    h.as_str().is_some_and(|s| !s.is_empty()),
                    "bad hostname: {data}"
                );
            }
        });
    }

    /// Gate for showing the phone's terminal entries. The payload must carry the
    /// `terminal` key under exactly that (camelCase) name and as a boolean —
    /// a missing key reads as `undefined` on the client, which is falsy and
    /// would hide the surface on a host that actually has it enabled.
    #[test]
    fn host_features_reports_the_terminal_flag_as_a_boolean() {
        with_temp_home(|| {
            let data = serve_request("host_features", &json!({})).expect("host_features");
            let terminal = data.get("terminal").expect("terminal key present");
            assert!(terminal.is_boolean(), "terminal must be a bool: {data}");
            assert_eq!(
                terminal.as_bool(),
                Some(crate::feature_flags::terminal_enabled()),
                "the wire answer must be the same flag proc_runner enforces"
            );
        });
    }

    /// A reopened panel asks `procs` for the terminals it left running, and it
    /// asks per workspace — the entry point is workspace-scoped, so an unfiltered
    /// list would show a phone every other project's shells.
    #[test]
    fn procs_lists_newest_first_and_filters_by_workspace() {
        with_temp_home(|| {
            seed_proc_record("older", "/tmp/ws-a", 1_000);
            seed_proc_record("newer", "/tmp/ws-a", 2_000);
            seed_proc_record("other", "/tmp/ws-b", 3_000);

            let all = request_ok("procs", json!({}));
            let ids: Vec<&str> = all
                .as_array()
                .expect("procs returns an array")
                .iter()
                .map(|p| p["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, vec!["other", "newer", "older"], "newest first");

            let scoped = request_ok("procs", json!({ "workspacePath": "/tmp/ws-a" }));
            let ids: Vec<&str> = scoped
                .as_array()
                .expect("procs returns an array")
                .iter()
                .map(|p| p["id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, vec!["newer", "older"], "other workspace filtered out");
        });
    }

    /// The phone reads the day's judgment items and adopts a lesson through
    /// the same core calls the desktop uses.
    #[test]
    fn phone_reads_attention_and_adopts_a_lesson() {
        let _guard = fleet_home_lock();
        let home = std::env::temp_dir().join(format!(
            "fleet-mobile-attention-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&home).unwrap();
        let prev_home = std::env::var_os("FLEET_HOME");
        let prev_cfg = std::env::var_os("CLAUDE_CONFIG_DIR");
        // SAFETY: serialised by fleet_home_lock.
        unsafe {
            std::env::set_var("FLEET_HOME", &home);
            std::env::set_var("CLAUDE_CONFIG_DIR", home.join(".claude"));
        }

        let got = serve_request("daily_attention", &serde_json::json!({ "date": "2026-10-02" }))
            .unwrap();
        assert_eq!(got["date"], "2026-10-02");
        for k in ["drift", "lessons", "violations"] {
            assert_eq!(got[k], serde_json::json!([]), "{k} on an empty home");
        }

        assert!(serve_request("adopt_lesson", &serde_json::json!({})).is_err());
        let lesson = serde_json::json!({
            "content": "Re-run the check before relaying a claim.",
            "reason": "Seen twice.",
            "workspaceName": "fleet",
            "sessionId": "s1",
            "evidenceSessionIds": ["s1", "s2"],
        });
        serve_request("adopt_lesson", &serde_json::json!({ "lesson": lesson })).unwrap();
        let adopted = crate::lessons_store::list_lessons();
        assert!(
            adopted.iter().any(|l| l.content == "Re-run the check before relaying a claim."),
            "lesson written to the managed file"
        );

        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("FLEET_HOME", v),
                None => std::env::remove_var("FLEET_HOME"),
            }
            match prev_cfg {
                Some(v) => std::env::set_var("CLAUDE_CONFIG_DIR", v),
                None => std::env::remove_var("CLAUDE_CONFIG_DIR"),
            }
        }
        let _ = fs::remove_dir_all(&home);
    }

    /// The judgment push: nothing on a quiet day, nothing (and no marker)
    /// without a relay socket, one notification once there is drift, and no
    /// second one the same day.
    #[test]
    fn judgment_push_fires_once_per_day_and_only_with_items() {
        let _guard = fleet_home_lock();
        let home = std::env::temp_dir().join(format!(
            "fleet-attention-push-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::create_dir_all(&home).unwrap();
        let prev_home = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by fleet_home_lock.
        unsafe { std::env::set_var("FLEET_HOME", &home) };
        let today = chrono::Local::now().format("%Y-%m-%d").to_string();
        let marker = crate::session::get_fleet_dir().unwrap().join("attention-pushed");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
        *OUT_TX.lock().unwrap() = Some(tx);
        crate::daily_report::push_attention_to_phone(&today, "zh");
        assert!(rx.try_recv().is_err(), "a quiet day pushes nothing");
        assert!(!marker.exists(), "a quiet day does not burn the date");

        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64;
        crate::drift_check::DriftStore::open()
            .unwrap()
            .save(&crate::drift_check::DriftCheck {
                chain_id: "chain-a".into(),
                workspace_path: "/w".into(),
                workspace_name: "w".into(),
                plan_id: None,
                goal: "ship it".into(),
                session_count: 5,
                latest_session_id: "s5".into(),
                verdict: crate::drift_check::DriftVerdict::Polishing,
                evidence: "same tweak three hops in a row".into(),
                question: "ship as is?".into(),
                checked_at: now_ms,
            })
            .unwrap();

        *OUT_TX.lock().unwrap() = None;
        crate::daily_report::push_attention_to_phone(&today, "zh");
        assert!(!marker.exists(), "no relay socket: retry on a later tick");

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Outbound>();
        *OUT_TX.lock().unwrap() = Some(tx);
        crate::daily_report::push_attention_to_phone(&today, "zh");
        let Outbound::Text(frame) = rx.try_recv().expect("drift pushes a notification");
        let frame: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(frame["type"], "notify");
        assert_eq!(frame["title"], "需要你判断的事");
        assert_eq!(frame["body"], "1 个任务可能跑偏");
        assert_eq!(frame["url"], format!("/#d=attention:{today}"));
        assert_eq!(fs::read_to_string(&marker).unwrap(), today);

        crate::daily_report::push_attention_to_phone(&today, "zh");
        assert!(rx.try_recv().is_err(), "at most one push per day");

        *OUT_TX.lock().unwrap() = None;
        unsafe {
            match prev_home {
                Some(v) => std::env::set_var("FLEET_HOME", v),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = fs::remove_dir_all(&home);
    }
}
