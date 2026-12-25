//! RPC client for the dsh (DeepSeek Harness) `/api` face.
//!
//! `dsh web` serves one HTTP route (`/api`) plus a downlink WebSocket. Every
//! unary call is a POST to `/api/<endpoint>` carrying a `client-request`
//! envelope; the HTTP response body is the matching `server-response`:
//!
//! ```text
//! POST /api/session/list
//! {"type":"client-request","rpcId":"<uuid>","method":"session/list",
//!  "payload":{"args":{"_request":{}}}}
//! → {"type":"server-response","rpcId":"<same uuid>","result":{"ok":true,"value":{…}}}
//! ```
//!
//! Endpoints are `<service>/<method>` — exactly two slash-separated segments,
//! which the gateway enforces. dsh 0.1.1 spelled them `service.method`; the
//! dotted form is a 404 on 0.1.2 because it parses as one segment.
//!
//! The `payload` is always `{"args": …}` (see [`build_request`]), and the
//! argument object's own field name is the endpoint's business: most session
//! calls take `request`, `session/list` takes `_request`, `credentials/*` take
//! `ref`/`refs`, `agentPresets/read` takes `agentPreset`.
//!
//! Answerable frames (`approval/request`, `user-questions/request`) arrive on
//! the `$events` stream of the `/api/remote.mux` socket and are settled through
//! the ordinary unary endpoint `$events/result` — see
//! [`DshClient::answer_event`]. 0.1.1's separate `/api/respond` carrier, with
//! its `client-response` envelope and carrier receipt, is gone.
//!
//! `/api` sits behind two gates, in this order:
//!
//! 1. **Host-header loopback fence** — a non-loopback `Host` is answered 403
//!    before dispatch, so every call here targets `127.0.0.1`.
//! 2. **Browser authentication** — an unauthenticated request is answered 401.
//!    `dsh web` mints one random launch token per process and prints it as the
//!    query of the URL it announces (`http://127.0.0.1:<port>/?token=<token>`);
//!    that stdout line is the token's only exit from the process. `GET
//!    /?token=…` answers 303 with a `Set-Cookie` bound to the request's
//!    authority, and `/api` accepts that cookie — and *only* that cookie. It
//!    does not read `?token=` itself, so [`DshClient::new`] takes the machine's
//!    shared cookie from [`crate::dsh_cookie`], exchanging the token only when
//!    there is none, and replays it on every request.

use std::sync::Mutex;
use std::time::Duration;

use serde_json::{json, Value};

use crate::off_runtime::off_runtime;

/// Default per-call timeout. `session/prompt` returns as soon as the turn is
/// admitted (not when it finishes), so no call on this face is long-polling.
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(30);

/// The endpoint that settles one forwarded-event waterfall
/// (`REMOTE_EVENT_RESULT_ENDPOINT` in `@deepseek-ai/dsh-api-gateway`). It is an
/// ordinary unary call despite the `$` — the gateway reserves the name rather
/// than routing it differently.
const REMOTE_EVENT_RESULT_ENDPOINT: &str = "$events/result";

/// A failed `/api` call, split by which layer rejected it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DshRpcError {
    /// The carrier failed: connection refused, timeout, or a non-2xx status
    /// (403 = the Host-header trust fence rejected us before dispatch).
    Transport(String),
    /// The carrier succeeded but the envelope was unusable: unparseable JSON,
    /// wrong `type`, or an `rpcId` that does not echo what we sent.
    Envelope(String),
    /// The business layer answered `{"ok":false,…}`. `code` is dsh's stable
    /// error taxonomy (`bad-request`, `agent-busy`, `method-unavailable`, …).
    Rpc { code: String, message: String },
    /// The answer to a waterfall was refused: the event was already settled, or
    /// the outcome had a shape the gateway's union does not accept.
    Rejected(String),
}

impl std::fmt::Display for DshRpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Transport(m) => write!(f, "dsh transport: {m}"),
            Self::Envelope(m) => write!(f, "dsh envelope: {m}"),
            Self::Rpc { code, message } => write!(f, "dsh rpc {code}: {message}"),
            Self::Rejected(reason) => write!(f, "dsh respond rejected: {reason}"),
        }
    }
}

impl std::error::Error for DshRpcError {}

impl From<DshRpcError> for String {
    fn from(e: DshRpcError) -> Self {
        e.to_string()
    }
}

/// Build the `client-request` envelope body for one unary call.
///
/// Returns the minted `rpcId` alongside the serialized body so the caller can
/// verify the echo. Correlation is per-call: dsh rejects a `server-response`
/// whose id does not match, and so do we.
///
/// `args` is the endpoint's own argument object, which this wraps in the
/// gateway's `{"args": …}` envelope. 0.1.2 checks that wrapper before it ever
/// looks at the endpoint — a payload holding the arguments directly is
/// answered `gateway/internal: Remote payload must contain exactly one
/// plain-object args field`, whatever the method was. Wrapping here rather
/// than at each call site keeps the *inner* field names (which differ per
/// endpoint: `request`, `_request`, `refs`, `agentPreset`, …) the call site's
/// business and the envelope this module's.
fn build_request(rpc_id: &str, method: &str, args: &Value) -> String {
    json!({
        "type": "client-request",
        "rpcId": rpc_id,
        "method": method,
        "payload": { "args": args },
    })
    .to_string()
}

/// Decode a `server-response` body against the id we sent.
///
/// Split out from the HTTP call so the envelope contract is unit-testable
/// without a live server.
fn parse_response(sent_rpc_id: &str, body: &str) -> Result<Value, DshRpcError> {
    let parsed: Value = serde_json::from_str(body)
        .map_err(|e| DshRpcError::Envelope(format!("malformed json: {e}")))?;

    match parsed.get("type").and_then(Value::as_str) {
        Some("server-response") => {}
        other => {
            return Err(DshRpcError::Envelope(format!(
                "expected server-response, got {}",
                other.unwrap_or("<missing>")
            )))
        }
    }

    let echoed = parsed.get("rpcId").and_then(Value::as_str).unwrap_or("");
    if echoed != sent_rpc_id {
        return Err(DshRpcError::Envelope(format!(
            "rpcId mismatch: sent {sent_rpc_id}, got {echoed}"
        )));
    }

    let result = parsed
        .get("result")
        .ok_or_else(|| DshRpcError::Envelope("response has no result".into()))?;

    if result.get("ok").and_then(Value::as_bool) == Some(true) {
        // An `ok` result with no `value` is a unit return (`credentials/set`
        // answers `{"ok":true,"value":{}}`, but the slot may be elided).
        return Ok(result.get("value").cloned().unwrap_or_else(|| json!({})));
    }

    let error = result.get("error");
    Err(DshRpcError::Rpc {
        code: error
            .and_then(|e| e.get("code"))
            .and_then(Value::as_str)
            .unwrap_or("unknown")
            .to_string(),
        message: error
            .and_then(|e| e.get("message"))
            .and_then(Value::as_str)
            .unwrap_or("no message")
            .to_string(),
    })
}

/// The `/api` base for one loopback port.
fn api_base(port: u16) -> String {
    format!("http://127.0.0.1:{port}/api")
}

/// Pull the `name=value` pair out of one `Set-Cookie` header.
///
/// Split out from the exchange so the parsing is testable without a live
/// server: everything from the first `;` on is attributes (`Path`, `Max-Age`,
/// `HttpOnly`, …) that a request must not echo back.
fn cookie_pair(set_cookie: &str) -> Option<String> {
    let pair = set_cookie.split(';').next()?.trim();
    (pair.contains('=') && !pair.starts_with('=')).then(|| pair.to_string())
}

/// Blocking client for one `dsh web` instance on loopback.
pub struct DshClient {
    base: String,
    port: u16,
    launch_token: String,
    http: reqwest::blocking::Client,
    /// The `name=value` minted by the launch-token exchange, replayed on every
    /// request. Without it `/api` answers 401. Replaced by [`Self::renew_cookie`].
    cookie: Mutex<String>,
}

impl DshClient {
    /// Build a client for `127.0.0.1:<port>`, trading `launch_token` for the
    /// session cookie `/api` requires unless a Fleet process on this machine
    /// already did. `Ok` is therefore no proof that the server is up; a call is.
    ///
    /// The host is fixed: dsh's `/api` fence only admits loopback authorities
    /// (or an explicitly declared `--trusted-host`), and Fleet always runs the
    /// server it talks to on the same machine. That matters twice over here —
    /// the cookie dsh mints is bound to the authority that asked for it, so it
    /// is only valid for requests carrying this same `127.0.0.1:<port>` Host.
    pub fn new(port: u16, launch_token: &str) -> Result<Self, DshRpcError> {
        let http = off_runtime(|| {
            reqwest::blocking::Client::builder()
                .timeout(DEFAULT_TIMEOUT)
                // The exchange answers 303 → `/`. Following it would drop the
                // `Set-Cookie` we came for on the floor and return the index
                // page instead, so read the redirect rather than chase it.
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .map_err(|e| DshRpcError::Transport(format!("http client: {e}")))
        })
        .map_err(DshRpcError::Transport)??;

        let cookie = crate::dsh_cookie::obtain(port, launch_token, None, |previous| {
            Self::exchange_token(&http, port, launch_token, previous)
        })?;
        Ok(Self {
            base: api_base(port),
            port,
            launch_token: launch_token.to_string(),
            http,
            cookie: Mutex::new(cookie),
        })
    }

    /// Replace the cookie after the server answered 401 to `rejected`.
    pub(crate) fn renew_cookie(&self, rejected: &str) -> Result<String, DshRpcError> {
        let fresh =
            crate::dsh_cookie::obtain(self.port, &self.launch_token, Some(rejected), |previous| {
                Self::exchange_token(&self.http, self.port, &self.launch_token, previous)
            })?;
        *self
            .cookie
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = fresh.clone();
        Ok(fresh)
    }

    /// Trade the launch token for an authority-bound session cookie. Sending
    /// `previous` along makes dsh renew that device record instead of adding one.
    fn exchange_token(
        http: &reqwest::blocking::Client,
        port: u16,
        launch_token: &str,
        previous: Option<&str>,
    ) -> Result<String, DshRpcError> {
        let url = format!("http://127.0.0.1:{port}/?token={launch_token}");
        let header = off_runtime(|| {
            let mut request = http.get(&url);
            if let Some(cookie) = previous {
                request = request.header(reqwest::header::COOKIE, cookie);
            }
            // reqwest prints the URL in its errors, and this one is a secret.
            let resp = request.send().map_err(|e| {
                DshRpcError::Transport(format!(
                    "token exchange on port {port}: {}",
                    e.without_url()
                ))
            })?;
            let status = resp.status();
            let set_cookie = resp
                .headers()
                .get(reqwest::header::SET_COOKIE)
                .and_then(|v| v.to_str().ok())
                .map(str::to_string);
            Ok((status, set_cookie))
        })
        .map_err(DshRpcError::Transport)??;

        let (status, set_cookie) = header;
        match set_cookie.as_deref().and_then(cookie_pair) {
            Some(pair) => Ok(pair),
            // A stale or wrong token is answered 401 with no cookie; anything
            // else means dsh changed the exchange out from under us. Both are
            // worth naming, because every later call would just say 401.
            None => Err(DshRpcError::Transport(format!(
                "token exchange: HTTP {status} with no usable Set-Cookie \
                 (is this dsh older than 0.1.2, or the token stale?)"
            ))),
        }
    }

    /// The `/api` base URL this client targets.
    pub fn base_url(&self) -> &str {
        &self.base
    }

    /// The session cookie this client replays, as a `name=value` pair.
    ///
    /// Exposed for the one carrier that cannot go through [`Self::call`]: the
    /// `/api/remote.mux` WebSocket sits behind the same authentication gate but
    /// is opened by [`crate::dsh_events`] with its own handshake.
    pub fn cookie(&self) -> String {
        self.cookie
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Invoke one unary method and return its `result.value`.
    pub fn call(&self, method: &str, payload: Value) -> Result<Value, DshRpcError> {
        let rpc_id = uuid::Uuid::new_v4().to_string();
        let body = build_request(&rpc_id, method, &payload);

        let cookie = self.cookie();
        let (mut status, mut text) = self.post(method, &body, &cookie)?;
        // Rejected at the gate, before dispatch: the call has not run, so
        // repeating it is safe whatever the method does.
        if status == reqwest::StatusCode::UNAUTHORIZED {
            let fresh = self.renew_cookie(&cookie)?;
            (status, text) = self.post(method, &body, &fresh)?;
        }

        if !status.is_success() {
            return Err(DshRpcError::Transport(format!(
                "{method}: HTTP {status}{}",
                match status.as_u16() {
                    403 => " (loopback trust fence)",
                    401 => " (session cookie rejected)",
                    // A live `/api` answers an unknown endpoint with 404 rather
                    // than an envelope error, and the dotted 0.1.1 spelling is
                    // exactly that shape — so name the likely cause.
                    404 => " (no such endpoint — endpoints are <service>/<method>)",
                    _ => "",
                }
            )));
        }

        parse_response(&rpc_id, &text)
    }

    /// One `/api` round trip: the HTTP status and body, uninterpreted.
    fn post(
        &self,
        method: &str,
        body: &str,
        cookie: &str,
    ) -> Result<(reqwest::StatusCode, String), DshRpcError> {
        off_runtime(|| {
            let resp = self
                .http
                .post(format!("{}/{}", self.base, method))
                .header("content-type", "application/json")
                .header(reqwest::header::COOKIE, cookie)
                .body(body.to_string())
                .send()
                .map_err(|e| DshRpcError::Transport(format!("{method}: {e}")))?;

            let status = resp.status();
            let text = resp
                .text()
                .map_err(|e| DshRpcError::Transport(format!("{method} body: {e}")))?;
            Ok((status, text))
        })
        .map_err(DshRpcError::Transport)?
    }

    /// Decide one pending waterfall.
    ///
    /// `value` is whatever the Host listener returns: a bare `ApprovalOutcome`
    /// string for `approval/request`, an `AskUserQuestionAnswer` object for
    /// `user-questions/request`. It travels as `outcome.value`, so the event id
    /// — not a field inside the value — is what names the request being settled.
    pub fn decide_event(
        &self,
        client_id: &str,
        event_id: &str,
        value: Value,
    ) -> Result<(), DshRpcError> {
        self.answer_event(
            client_id,
            event_id,
            json!({ "kind": "result", "value": value }),
        )
    }

    /// Withdraw an answerable frame instead of answering it.
    ///
    /// A refusal reaches the Host as a thrown error rather than a decision:
    /// `restoreRemoteEventRejection` rebuilds it from these fields, so the code
    /// is what the waiting listener sees. Only questions are refusable this way
    /// — an approval expects one of its own outcomes instead, and a rejection
    /// there would fail the tool call rather than deny it.
    pub fn refuse_event(
        &self,
        client_id: &str,
        event_id: &str,
        message: &str,
    ) -> Result<(), DshRpcError> {
        self.answer_event(
            client_id,
            event_id,
            json!({
                "kind": "rejected",
                "error": { "name": "Error", "code": "cancelled", "message": message },
            }),
        )
    }

    /// Answer one `$events` waterfall.
    ///
    /// 0.1.2 retired `/api/respond`: an answerable frame now arrives on the
    /// `$events` logical stream and is settled through this ordinary unary
    /// endpoint, correlated by the generation's `clientId` (from the opening
    /// `ready` frame) plus the waterfall's own `eventId`. `outcome` is the
    /// three-armed union the gateway validates: `{kind:"next"}` delegates to the
    /// next answerer, `{kind:"result", value}` decides, `{kind:"rejected",
    /// error}` throws into the caller.
    pub fn answer_event(
        &self,
        client_id: &str,
        event_id: &str,
        outcome: Value,
    ) -> Result<(), DshRpcError> {
        self.call(
            REMOTE_EVENT_RESULT_ENDPOINT,
            json!({
                "clientId": client_id,
                "eventId": event_id,
                "outcome": outcome,
            }),
        )
        .map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The part of dsh's gate that decides whether a login adds a device record,
    /// as measured on 0.3.0-rc.4: an exchange presenting a valid cookie renews
    /// it, any other one adds a record, and valid cookies outlive a restart.
    #[derive(Default)]
    struct Gate {
        token: String,
        valid: Vec<String>,
        records: usize,
        exchanges: usize,
        calls: usize,
    }

    struct FakeDsh {
        port: u16,
        server: std::sync::Arc<tiny_http::Server>,
        gate: std::sync::Arc<Mutex<Gate>>,
        thread: Option<std::thread::JoinHandle<()>>,
    }

    impl FakeDsh {
        fn start(token: &str) -> Self {
            let server = std::sync::Arc::new(tiny_http::Server::http("127.0.0.1:0").unwrap());
            let port = server.server_addr().to_ip().unwrap().port();
            let gate = std::sync::Arc::new(Mutex::new(Gate {
                token: token.into(),
                ..Gate::default()
            }));
            let (srv, state) = (server.clone(), gate.clone());
            let thread = std::thread::spawn(move || {
                for mut request in srv.incoming_requests() {
                    let cookie = request
                        .headers()
                        .iter()
                        .find(|h| h.field.equiv("cookie"))
                        .map(|h| h.value.to_string());
                    let mut gate = state.lock().unwrap();
                    let known = cookie.is_some_and(|c| gate.valid.contains(&c));
                    let respond = |status: u16, body: String| {
                        tiny_http::Response::from_string(body).with_status_code(status)
                    };
                    let response = if let Some(token) = request.url().strip_prefix("/?token=") {
                        if token != gate.token {
                            respond(401, String::new())
                        } else {
                            gate.exchanges += 1;
                            if !known {
                                gate.records += 1;
                            }
                            let cookie = format!("dsh-auth=v{}", gate.exchanges);
                            gate.valid.push(cookie.clone());
                            respond(303, String::new()).with_header(
                                format!("Set-Cookie: {cookie}; Path=/; HttpOnly")
                                    .parse::<tiny_http::Header>()
                                    .unwrap(),
                            )
                        }
                    } else if known {
                        gate.calls += 1;
                        let sent: Value = serde_json::from_reader(request.as_reader()).unwrap();
                        respond(
                            200,
                            json!({"type": "server-response", "rpcId": sent["rpcId"],
                                   "result": {"ok": true, "value": {}}})
                            .to_string(),
                        )
                    } else {
                        respond(401, String::new())
                    };
                    drop(gate);
                    let _ = request.respond(response);
                }
            });
            Self {
                port,
                server,
                gate,
                thread: Some(thread),
            }
        }

        /// (device records, exchanges, calls that got past the gate)
        fn counts(&self) -> (usize, usize, usize) {
            let gate = self.gate.lock().unwrap();
            (gate.records, gate.exchanges, gate.calls)
        }
    }

    impl Drop for FakeDsh {
        fn drop(&mut self) {
            self.server.unblock();
            let _ = self.thread.take().unwrap().join();
        }
    }

    fn one_call(port: u16, token: &str) -> Result<(), DshRpcError> {
        DshClient::new(port, token)?
            .call("settings/describe", json!({}))
            .map(|_| ())
    }

    /// Nothing is cached in memory, so clients built in one process share state
    /// exactly the way clients of separate processes do: through the store.
    #[test]
    fn many_clients_log_in_once() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let dsh = FakeDsh::start("secret-token");
        for _ in 0..20 {
            one_call(dsh.port, "secret-token").unwrap();
        }
        assert_eq!(dsh.counts(), (1, 1, 20));

        let store = crate::session::get_fleet_dir().unwrap().join("dsh-cookies.json");
        let text = std::fs::read_to_string(&store).unwrap();
        assert!(!text.contains("secret-token"), "only a hash of the token is kept");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&store).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn concurrent_first_clients_log_in_once() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let dsh = FakeDsh::start("t");
        let port = dsh.port;
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(move || one_call(port, "t").unwrap());
            }
        });
        assert_eq!(dsh.counts(), (1, 1, 8));
    }

    #[test]
    fn a_restarted_server_renews_the_record_instead_of_adding_one() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let dsh = FakeDsh::start("first");
        one_call(dsh.port, "first").unwrap();
        dsh.gate.lock().unwrap().token = "second".into();
        one_call(dsh.port, "second").unwrap();
        one_call(dsh.port, "second").unwrap();
        assert_eq!(dsh.counts(), (1, 2, 3));
    }

    #[test]
    fn a_rejected_cookie_is_replaced_once_and_for_every_client() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let dsh = FakeDsh::start("t");
        let early = DshClient::new(dsh.port, "t").unwrap();
        let late = DshClient::new(dsh.port, "t").unwrap();
        // What clearing dsh's credentials file does.
        dsh.gate.lock().unwrap().valid.clear();
        early.call("settings/describe", json!({})).unwrap();
        late.call("settings/describe", json!({})).unwrap();
        one_call(dsh.port, "t").unwrap();
        assert_eq!(dsh.counts(), (2, 2, 3));
    }

    #[test]
    fn a_failed_exchange_never_names_the_token() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let refused = one_call(1, "secret-token").unwrap_err().to_string();
        assert!(!refused.contains("secret-token"), "{refused}");
        let dsh = FakeDsh::start("other");
        let denied = one_call(dsh.port, "secret-token").unwrap_err().to_string();
        assert!(denied.contains("401"), "{denied}");
        assert!(!denied.contains("secret-token"), "{denied}");
    }

    /// tauri `(async)` commands run their sync bodies on tokio runtime workers,
    /// and that is where every UI-triggered dsh RPC executes. reqwest's blocking
    /// carrier refuses that context (`wait::enter` → "Cannot drop a runtime…"),
    /// and the panic is swallowed by the task harness, so the invoke promise
    /// hangs forever — the "Forever Loading" bug. Construct must therefore survive
    /// inside a tokio worker: a clean transport Err (nothing listens on the
    /// probed port), never a panic. Construction is the sharper end of that
    /// contract since 0.1.2, because it now issues the token exchange itself —
    /// the very first blocking request Fleet makes.
    #[test]
    fn client_survives_tokio_worker_context() {
        let home = tempfile::tempdir().unwrap();
        let _guard = crate::paths::fleet_home_guard(home.path());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let joined = rt.block_on(async {
            tokio::spawn(async {
                let client = DshClient::new(1, "not-a-real-token").map_err(|e| e.to_string())?;
                client
                    .call("session/list", json!({}))
                    .map(|_| ())
                    .map_err(|e| e.to_string())
            })
            .await
        });
        let inner = joined.expect("dsh client must not panic inside a tokio worker");
        // Port 1 has no listener: the healthy outcome is a transport error.
        assert!(inner.is_err());
    }

    #[test]
    fn build_request_carries_method_and_id() {
        let body = build_request("id-1", "session/list", &json!({}));
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["type"], "client-request");
        assert_eq!(parsed["rpcId"], "id-1");
        assert_eq!(parsed["method"], "session/list");
        assert_eq!(parsed["payload"], json!({ "args": {} }));
    }

    /// The 0.1.2 gateway rejects a payload that is not exactly `{args: {…}}`
    /// with `gateway/internal: Remote payload must contain exactly one
    /// plain-object args field` — verbatim from a live `settings/describe`
    /// probe on 0.1.2-rc.1. Call sites keep passing the bare argument object
    /// (whose field names are per-endpoint: `request`, `_request`, `refs`,
    /// `agentPreset`, …), so the wrapper belongs here, once.
    #[test]
    fn build_request_wraps_the_arguments_in_the_gateway_args_field() {
        let body = build_request(
            "id-2",
            "session/page",
            &json!({ "request": { "id": "s1" } }),
        );
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(
            parsed["payload"],
            json!({ "args": { "request": { "id": "s1" } } })
        );
    }

    #[test]
    fn parse_response_returns_ok_value() {
        // Shape taken verbatim from a live `session/create` response.
        let body = r#"{"type":"server-response","rpcId":"id-1",
            "result":{"ok":true,"value":{"sessionId":"session-abc","agentPreset":"standard"}}}"#;
        let value = parse_response("id-1", body).unwrap();
        assert_eq!(value["sessionId"], "session-abc");
    }

    #[test]
    fn parse_response_defaults_missing_value_to_empty_object() {
        let body = r#"{"type":"server-response","rpcId":"id-1","result":{"ok":true}}"#;
        assert_eq!(parse_response("id-1", body).unwrap(), json!({}));
    }

    #[test]
    fn parse_response_surfaces_business_error() {
        // Shape taken verbatim from a live `credentials/describe` rejection.
        let body = r#"{"type":"server-response","rpcId":"id-1","result":{"ok":false,
            "error":{"code":"bad-request","message":"invalid payload for credentials/describe"}}}"#;
        match parse_response("id-1", body).unwrap_err() {
            DshRpcError::Rpc { code, message } => {
                assert_eq!(code, "bad-request");
                assert!(message.contains("invalid payload"));
            }
            other => panic!("expected Rpc error, got {other:?}"),
        }
    }

    #[test]
    fn parse_response_rejects_rpc_id_mismatch() {
        let body = r#"{"type":"server-response","rpcId":"other","result":{"ok":true,"value":{}}}"#;
        assert!(matches!(
            parse_response("id-1", body).unwrap_err(),
            DshRpcError::Envelope(_)
        ));
    }

    #[test]
    fn parse_response_rejects_wrong_envelope_type() {
        // A downlink frame must never be read as a unary answer.
        let body = r#"{"type":"server-request","rpcId":"id-1","method":"approval/requested","payload":{}}"#;
        assert!(matches!(
            parse_response("id-1", body).unwrap_err(),
            DshRpcError::Envelope(_)
        ));
    }

    #[test]
    fn parse_response_rejects_malformed_json() {
        assert!(matches!(
            parse_response("id-1", "not json").unwrap_err(),
            DshRpcError::Envelope(_)
        ));
    }

    /// The answer to a waterfall is an ordinary unary call, not a separate
    /// carrier: correlation is `clientId` (the generation) plus `eventId` (the
    /// pending event), and the outcome is the gateway's three-armed union.
    #[test]
    fn an_event_answer_is_an_ordinary_unary_call() {
        let body = build_request(
            "id-1",
            REMOTE_EVENT_RESULT_ENDPOINT,
            &json!({
                "clientId": "client-1",
                "eventId": "event-1",
                "outcome": { "kind": "result", "value": "allowed-once" },
            }),
        );
        let parsed: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(parsed["type"], "client-request");
        assert_eq!(parsed["method"], "$events/result");
        assert_eq!(parsed["payload"]["args"]["clientId"], "client-1");
        assert_eq!(parsed["payload"]["args"]["eventId"], "event-1");
        assert_eq!(
            parsed["payload"]["args"]["outcome"],
            json!({ "kind": "result", "value": "allowed-once" })
        );
    }

    #[test]
    fn client_targets_loopback() {
        assert_eq!(api_base(3080), "http://127.0.0.1:3080/api");
    }

    #[test]
    fn cookie_pair_keeps_only_the_name_value() {
        // Shape taken from a live `dsh web` 0.1.2-rc.1 exchange.
        let raw = "dsh-auth-q76Y4r_EfF9y=v1.eyJ2IjoxfQ.sig; Max-Age=2592000; \
                   Path=/; Expires=Mon, 05 Oct 2026 17:34:29 GMT; HttpOnly; SameSite=Strict";
        assert_eq!(
            cookie_pair(raw).as_deref(),
            Some("dsh-auth-q76Y4r_EfF9y=v1.eyJ2IjoxfQ.sig")
        );
    }

    #[test]
    fn cookie_pair_rejects_headers_without_a_pair() {
        assert_eq!(cookie_pair(""), None);
        assert_eq!(cookie_pair("Path=/; HttpOnly").as_deref(), Some("Path=/"));
        assert_eq!(cookie_pair("=orphan; Path=/"), None);
        assert_eq!(cookie_pair("justaname; Path=/"), None);
    }
}
