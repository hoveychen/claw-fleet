//! Minimal MCP (Model Context Protocol) stdio server exposing Fleet tools.
//!
//! Implements JSON-RPC 2.0 over stdin/stdout (line-delimited JSON).
//! Methods: `initialize`, `notifications/initialized`, `tools/list`, `tools/call`.
//!
//! `tools/call` for `fleet__ask` is bridged to Fleet's Decision Panel via the
//! file-IPC pattern in [`crate::mcp_ipc`]: the request goes to
//! `~/.fleet/fleet-ask/<id>.json`, the desktop watcher emits a card, the user
//! resolves it, and the response lands at `<id>.response.json`. The MCP server
//! polls for that response and converts it into a JSON-RPC tool result.
//!
//! Heartbeat-aware: if the Fleet consumer (desktop or `fleet serve`) is not
//! alive when `tools/call` arrives, the call fails fast with a structured
//! error so the agent can fall back to the native `AskUserQuestion` flow.

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::time::Instant;

pub const PROTOCOL_VERSION: &str = "2024-11-05";
pub const SERVER_NAME: &str = "fleet";

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: String,
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Serialize)]
struct JsonRpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<JsonRpcError>,
}

#[derive(Debug, Serialize)]
struct JsonRpcError {
    code: i32,
    message: String,
}

/// Run the MCP server on stdin/stdout until EOF.
///
/// Calls that block for minutes ([`is_blocking_call`]: a decision card waiting
/// for the user, a `fleet__job` wait) each get their own thread. One server
/// process is shared by a session and every subagent it spawns, so handled
/// inline, a subagent's job wait would hold the parent's decision card hostage
/// and vice versa. Everything else stays inline and in order — a client may
/// pipeline dependent calls (write a note, then read it back).
pub fn run() -> std::io::Result<()> {
    let stdin = std::io::stdin();
    let out = std::sync::Arc::new(std::sync::Mutex::new(std::io::stdout()));
    let mut workers = Vec::new();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if is_blocking_call(&line) {
            let out = out.clone();
            workers.push(std::thread::spawn(move || {
                let keepalive = progress_token(&line)
                    .map(|token| ProgressKeepalive::start(out.clone(), token));
                let resp = handle_line(&line);
                // Joined before the response goes out: no progress may follow
                // the result it belongs to.
                drop(keepalive);
                if let Some(resp) = resp {
                    let _ = write_response(&out, &resp);
                }
            }));
            workers.retain(|w| !w.is_finished());
        } else if let Some(resp) = handle_line(&line) {
            write_response(&out, &resp)?;
        }
    }
    // EOF: answer what is already in flight before the process exits — a
    // client that writes its requests and closes stdin still gets every reply.
    for w in workers {
        let _ = w.join();
    }
    Ok(())
}

fn is_blocking_call(line: &str) -> bool {
    let Ok(v) = serde_json::from_str::<Value>(line) else {
        return false;
    };
    if v.get("method").and_then(Value::as_str) != Some("tools/call") {
        return false;
    }
    let params = &v["params"];
    match params["name"].as_str() {
        Some("fleet__ask" | "fleet__render_a2ui" | "fleet__permission_prompt") => true,
        Some("fleet__job") => params["arguments"]["action"].as_str() == Some("wait"),
        _ => false,
    }
}

/// How often a blocking call reports progress. Claude Code aborts a tool call
/// that sends "no response or progress" for its idle timeout (default 1800s,
/// `CLAUDE_CODE_MCP_TOOL_IDLE_TIMEOUT`), and a progress notification resets that
/// clock — measured 2026-10-20 against CC 2.1.284: with a 60s idle timeout an
/// 80s silent call was aborted, the same call reporting every 2s returned. A
/// decision card waiting the boss's configured 1800s used to tie with that
/// timeout to the second, and when CC won the agent read an MCP error instead
/// of Fleet's stop notice (session 71455b6e, 2026-10-19).
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_secs(30);

/// The `_meta.progressToken` the client attached to a `tools/call`, if any.
fn progress_token(line: &str) -> Option<Value> {
    let v: Value = serde_json::from_str(line).ok()?;
    v.pointer("/params/_meta/progressToken")
        .filter(|t| t.is_string() || t.is_number())
        .cloned()
}

/// The id Claude Code gives the tool-use block a `tools/call` answers
/// (`_meta["claudecode/toolUseId"]`) — the key its `tool_result` row carries in
/// the transcript.
fn client_tool_use_id(params: &Value) -> Option<&str> {
    params
        .get("_meta")
        .and_then(|m| m.get("claudecode/toolUseId"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

fn progress_notification(token: &Value, progress: u64) -> String {
    json!({
        "jsonrpc": "2.0",
        "method": "notifications/progress",
        "params": { "progressToken": token, "progress": progress },
    })
    .to_string()
}

/// Emits `notifications/progress` for one in-flight call every
/// [`PROGRESS_INTERVAL`] until dropped; dropping stops and joins the ticker.
struct ProgressKeepalive {
    stop: Option<std::sync::mpsc::Sender<()>>,
    ticker: Option<std::thread::JoinHandle<()>>,
}

impl ProgressKeepalive {
    fn start(out: std::sync::Arc<std::sync::Mutex<std::io::Stdout>>, token: Value) -> Self {
        Self::start_with(PROGRESS_INTERVAL, token, move |line| {
            let _ = write_response(&out, line);
        })
    }

    fn start_with(
        interval: std::time::Duration,
        token: Value,
        emit: impl Fn(&str) + Send + 'static,
    ) -> Self {
        let (stop, stopped) = std::sync::mpsc::channel::<()>();
        let ticker = std::thread::spawn(move || {
            let mut progress = 0u64;
            while let Err(std::sync::mpsc::RecvTimeoutError::Timeout) =
                stopped.recv_timeout(interval)
            {
                progress += 1;
                emit(&progress_notification(&token, progress));
            }
        });
        Self {
            stop: Some(stop),
            ticker: Some(ticker),
        }
    }
}

impl Drop for ProgressKeepalive {
    fn drop(&mut self) {
        drop(self.stop.take());
        if let Some(t) = self.ticker.take() {
            let _ = t.join();
        }
    }
}

/// One whole line per response under the lock, so concurrent workers never
/// interleave bytes on the wire.
fn write_response(
    out: &std::sync::Mutex<std::io::Stdout>,
    resp: &str,
) -> std::io::Result<()> {
    let stdout = out.lock().unwrap_or_else(|e| e.into_inner());
    let mut w = stdout.lock();
    writeln!(w, "{}", resp)?;
    w.flush()
}

/// Process one JSON-RPC line. Returns `None` for notifications (no id).
fn handle_line(line: &str) -> Option<String> {
    let req: JsonRpcRequest = serde_json::from_str(line).ok()?;
    let id = req.id?; // notification → no response
    let resp = match dispatch(&req.method, &req.params) {
        Ok(result) => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        },
        Err(error) => JsonRpcResponse {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(error),
        },
    };
    serde_json::to_string(&resp).ok()
}

fn dispatch(method: &str, params: &Value) -> Result<Value, JsonRpcError> {
    match method {
        "initialize" => {
            remember_client(params);
            Ok(json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": SERVER_NAME,
                    "version": env!("CARGO_PKG_VERSION"),
                },
            }))
        }
        "tools/list" => {
            let tools = tools_list_result(
                listing_is_fleet_owned(
                    session_is_fleet_owned(),
                    launch_token_env().as_deref(),
                    crate::codex_launch::launch_token_is_pending,
                ) || agy_run_is_fleet_launch(),
                client_has_native_image_gen(),
            );
            let subtask =
                crate::task_roles_guidance::session_has_subtask_role(&current_session_id());
            let tools = if subtask { without_card_tools(tools) } else { tools };
            Ok(if session_is_incognito() { incognito_tools(tools) } else { tools })
        }
        "tools/call" => handle_tool_call(params),
        other => Err(JsonRpcError {
            code: -32601,
            message: format!("Method not found: {}", other),
        }),
    }
}

/// The tools a session sees regardless of whether Fleet launched it: the four
/// UI tools plus the two image tools.
///
/// "Always on" is about the Fleet-owned gate, not about every client — the two
/// image tools are withheld from a harness that ships its own image generation
/// (see [`client_has_native_image_gen`]). The four UI tools have no such
/// equivalent anywhere and really are unconditional.
///
/// Exported as a registry for the same reason
/// [`crate::mcp_control::CONTROL_TOOL_NAMES`] is — tests that want "how many
/// tools should a session see" must read it from here rather than hardcode a
/// count. Both halves have now drifted once: `fleet__inspect` / `fleet__control`
/// broke the control half, and `fleet__image` / `fleet__image_edit` broke this
/// one (the `fleet-cli` e2e check still said four and reddened main for three
/// pushes). Adding a tool below without adding it to `tools_list_result` — or
/// vice versa — fails `always_on_tool_names_match_the_advertised_list`.
pub const ALWAYS_ON_TOOL_NAMES: [&str; 6] = [
    "fleet__ask",
    "fleet__render_a2ui",
    "fleet__set_session_title",
    "fleet__permission_prompt",
    "fleet__image",
    "fleet__image_edit",
];

/// Build the `tools/list` result. The six always-on tools ([`ALWAYS_ON_TOOL_NAMES`]
/// — the four UI tools plus `fleet__image` / `fleet__image_edit`); the control
/// tools ([`crate::mcp_control::CONTROL_TOOL_NAMES`] — read the roster there
/// rather than restating it here, which is how this sentence came to claim six
/// when there were eleven) are appended
/// ONLY for Fleet-owned sessions — a user's hand-launched `claude` never sees
/// them and keeps using the `fleet` CLI. This makes "Fleet sessions go through
/// MCP, non-Fleet through the CLI" hold at the tool-visibility layer, and is
/// what lets rca remote-workspace sessions drive these commands (a Bash
/// `fleet …` is routed to a remote executor with no `fleet`; an MCP call reaches
/// this local server that owns the local state). Split from `dispatch` so the
/// gating is testable without mutating process env.
fn tools_list_result(fleet_owned: bool, client_draws_its_own: bool) -> Value {
    let mut tools = vec![
        fleet_ask_tool_def(),
        a2ui_render_tool_def(),
        set_session_title_tool_def(),
        permission_prompt_tool_def(),
    ];
    if !client_draws_its_own {
        tools.push(image_tool_def());
        tools.push(image_edit_tool_def());
    }
    if fleet_owned {
        tools.extend(crate::mcp_control::control_tool_defs());
    }
    mark_always_load(&mut tools);
    json!({ "tools": tools })
}

/// Tools Claude Code must load up front instead of deferring behind ToolSearch.
///
/// Claude Code 2.1.284 defers every MCP tool by default: the model sees only the
/// name and has to `ToolSearch select:…` before the first call. A rule that says
/// "call X before Y" then competes with that extra step, and on the kickoff
/// trial (session 2aa22fa7) `fleet__task` was never called at all. CC reads a
/// per-tool `_meta["anthropic/alwaysLoad"] === true` into the tool's
/// `alwaysLoad` flag, and an `alwaysLoad` tool is never deferred (strings in the
/// 2.1.284 binary: `alwaysLoad:g||Y._meta?.["anthropic/alwaysLoad"]===!0` and
/// `function TAe(e){if(e.alwaysLoad===!0)return!1;…}`).
///
/// Kept to the tools a guidance rule tells the agent to call unprompted: the
/// title (every session, first turn), the decision card (every turn in
/// interaction mode) and `fleet__task` (the kickoff card). Every tool listed
/// here costs its full schema in every request, so the rest stay deferred.
/// Other clients ignore the key.
pub const ALWAYS_LOAD_TOOL_NAMES: [&str; 3] =
    ["fleet__ask", "fleet__set_session_title", "fleet__task"];

const ALWAYS_LOAD_META_KEY: &str = "anthropic/alwaysLoad";

fn mark_always_load(tools: &mut [Value]) {
    for tool in tools.iter_mut() {
        let listed = tool
            .get("name")
            .and_then(Value::as_str)
            .is_some_and(|n| ALWAYS_LOAD_TOOL_NAMES.contains(&n));
        if listed {
            tool["_meta"] = json!({ ALWAYS_LOAD_META_KEY: true });
        }
    }
}

/// Whether this server serves an incognito session ([`crate::incognito`]).
fn session_is_incognito() -> bool {
    let sid = current_session_id();
    crate::incognito::current_is_incognito((!sid.is_empty()).then_some(sid.as_str()))
}

/// An incognito session's tool list: only what [`crate::incognito::allows_tool`]
/// keeps, and `fleet__spawn` without its plan-step arguments (an incognito
/// session has no plans).
fn incognito_tools(mut list: Value) -> Value {
    if let Some(tools) = list.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|t| {
            t.get("name")
                .and_then(Value::as_str)
                .is_some_and(crate::incognito::allows_tool)
        });
        for t in tools.iter_mut() {
            if t.get("name").and_then(Value::as_str) != Some("fleet__spawn") {
                continue;
            }
            if let Some(props) = t
                .pointer_mut("/inputSchema/properties")
                .and_then(Value::as_object_mut)
            {
                props.remove("step");
                props.remove("plan");
            }
        }
    }
    list
}

/// Refuse a withheld tool in an incognito session, and a `fleet__job` /
/// `fleet__watch` whose shell commands reach past the fence — those run in
/// Fleet's process, outside the session's guarded Bash tool.
fn refuse_if_incognito(name: &str, args: &Value) -> Option<Value> {
    if !session_is_incognito() {
        return None;
    }
    if !crate::incognito::allows_tool(name) {
        return Some(tool_error(format!(
            "{name} 在隐身会话里不可用：本会话不能读取其他会话、历史、记忆或用户身份。"
        )));
    }
    if !matches!(name, "fleet__job" | "fleet__watch") {
        return None;
    }
    let sid = current_session_id();
    let fence = crate::incognito::Fence::for_session((!sid.is_empty()).then_some(sid.as_str()))?;
    args.as_object()?
        .values()
        .filter_map(Value::as_str)
        .find_map(|cmd| fence.check_command(cmd))
        .map(tool_error)
}

/// The tools that put a card in front of the user.
const CARD_TOOL_NAMES: [&str; 2] = ["fleet__ask", "fleet__render_a2ui"];

/// A sub-task's tool list: the card tools removed. A sub-task answers to its
/// coordinator, so it should not even see a way to ask the user; the refusal
/// in `handle_fleet_ask_call` stays as the net for a session whose role was
/// recorded only after its server listed tools (a Codex sub-task's first
/// launch).
fn without_card_tools(mut list: Value) -> Value {
    if let Some(tools) = list.get_mut("tools").and_then(Value::as_array_mut) {
        tools.retain(|t| {
            !t.get("name")
                .and_then(Value::as_str)
                .is_some_and(|n| CARD_TOOL_NAMES.contains(&n))
        });
    }
    list
}

/// MCP `clientInfo.name` of the harness on the other end of this stdio pipe,
/// captured during `initialize`.
///
/// Process-global because one MCP server process serves exactly one client: the
/// harness spawns it as a stdio child and owns it for the session's lifetime.
static CLIENT_NAME: std::sync::OnceLock<String> = std::sync::OnceLock::new();

/// Record who connected. Called once, from `initialize`.
fn remember_client(params: &Value) {
    if let Some(name) = params
        .get("clientInfo")
        .and_then(|c| c.get("name"))
        .and_then(Value::as_str)
    {
        let _ = CLIENT_NAME.set(name.to_string());
    }
}

/// Does the connected harness already ship its own image generation?
///
/// Codex does: its bundled `imagegen` skill drives a built-in `image_gen` tool
/// that needs no Fleet plumbing at all. Offering `fleet__image` beside it gives
/// a Codex session two tools for one job and invites it to pick the one with
/// the extra hop, so we simply do not advertise ours there. Every other harness
/// — Claude Code, dsh, anything else — has no native equivalent and gets them.
///
/// Measured 2026-09-20 against codex-cli 0.153.4: it introduces itself as
/// `{"name": "codex-mcp-client", "title": "Codex", "version": "0.153.4"}`. The
/// prefix match rather than an exact one is deliberate, and so is the direction
/// it fails in: an unrecognised or renamed client is treated as *not* having
/// native image generation, so the worst case is the status quo (a Codex
/// session sees two tools) rather than a Claude session silently losing the
/// ability to draw.
fn client_has_native_image_gen() -> bool {
    CLIENT_NAME
        .get()
        .is_some_and(|name| client_name_has_native_image_gen(name))
}

/// Pure predicate over a `clientInfo.name`, split out for unit testing.
fn client_name_has_native_image_gen(name: &str) -> bool {
    name.to_ascii_lowercase().starts_with("codex")
}

fn fleet_ask_tool_def() -> Value {
    json!({
        "name": "fleet__ask",
        "description": "Ask the user one or more questions through Fleet's Decision Panel. Schema mirrors Claude Code's native AskUserQuestion plus three optional fields: `html` (HTML preview, rendered in a sandboxed iframe), `formFields` (structured input fields), and `images` (local image files shown WITHOUT base64-inlining — pass file paths, reference them from `html` by name). Every question must have an answer surface: at least 2 `options`, OR `html`, OR `formFields` — a question with none of the three is rejected. To display an image, ALWAYS use `images` + a relative `<img src=\"name\">`; never base64-inline it into `html` (that wastes output tokens). Every card already carries a permanent terminal button, so NEVER write your own \"任务结束\" / \"收工\" / \"done\" / \"wrap up\" option — set the top-level `taskComplete` boolean instead (true → the button reads 「结束任务」, false → 「放弃任务」). Such an option is dropped from the card automatically and its intent folded into `taskComplete`. When the user is choosing how a term, label, metric or cohort is defined (口径/定义/阈值/\"how do we count X\"), mark that question `kind: \"definition\"` and give every option `misjudges`, plus `expertOption` and `pendingParams` — see those fields; such a question without a `kind` is rejected. If a new message reaches your turn while the card waits, the call returns early with the card still open: handle the message, then call `fleet__ask` with `action: \"wait\"` (or `\"withdraw\"`) and that `request_id` before raising any other card.",
        "inputSchema": crate::mcp_ipc::fleet_ask_input_schema(),
    })
}

fn permission_prompt_tool_def() -> Value {
    json!({
        "name": "fleet__permission_prompt",
        "description": "INTERNAL — Claude Code's --permission-prompt-tool handler for Fleet-launched headless sessions. Routes native permission prompts to Fleet's Decision Panel and returns the user's allow/deny verdict. Do not call this tool directly from agent code; it is invoked automatically by the Claude Code permission machinery.",
        "inputSchema": crate::permission_prompt_ipc::permission_prompt_input_schema(),
    })
}

fn a2ui_render_tool_def() -> Value {
    json!({
        "name": "fleet__render_a2ui",
        "description": "Render an A2UI v0.9 agent-to-client message tree in Fleet's Decision Panel via the official @a2ui/react renderer, then return the user's Action payload. Reach for this when the UI needs richer layout than fleet__ask's flat formFields (Tabs / Modal / Card / Video / etc.). For simple form or option asks, prefer fleet__ask. If a new message reaches your turn while the card waits, the call returns early with the card still open: handle the message, then call `fleet__render_a2ui` with `action: \"wait\"` (or `\"withdraw\"`) and that `request_id` before raising any other card.",
        "inputSchema": crate::mcp_a2ui_ipc::a2ui_render_input_schema(),
    })
}

fn set_session_title_tool_def() -> Value {
    json!({
        "name": "fleet__set_session_title",
        "description": "Set a concise, descriptive title for the current Fleet session after its topic is clear. The current session is resolved automatically; do not include a session id. Call again only if the conversation's topic materially changes.",
        "inputSchema": {
            "type": "object",
            "properties": {
                "title": {
                    "type": "string",
                    "description": "A concise title that names the concrete task or topic."
                }
            },
            "required": ["title"],
            "additionalProperties": false
        }
    })
}

/// Default deadline for waiting on a user response — matches the
/// `decision_panel_config` `wait_seconds` default so `fleet__ask` and the
/// elicitation bridge time out on the same clock, capped below the client's
/// per-call timeout (e.g. agy's 3-minute MCP cap) so the card parks cleanly
/// before the client cuts the call.
fn fleet_ask_timeout() -> std::time::Duration {
    let configured = crate::decision_panel_config::load().wait_duration();
    match crate::ask_preempt::client_call_ceiling() {
        Some(ceiling) => configured.min(ceiling),
        None => configured,
    }
}

/// Default heartbeat window for verifying that a consumer (desktop or
/// `fleet serve`) is alive before we even bother writing the request.
fn heartbeat_window() -> std::time::Duration {
    crate::decision_panel_config::load().heartbeat_window()
}

/// Every `tools/call` is bracketed by a [`crate::call_trace`] record, so the
/// chain debug bundle can show what each Fleet tool was asked, what it
/// answered and how long it took — including a call that never returned.
fn handle_tool_call(params: &Value) -> Result<Value, JsonRpcError> {
    let name = params.get("name").and_then(|v| v.as_str()).unwrap_or("");
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let trace = crate::call_trace::CallTrace::begin(&current_session_id(), "mcp", name, &args);
    let result = dispatch_tool_call(name, params);
    match &result {
        Ok(v) => trace.end(v.get("isError").and_then(Value::as_bool).unwrap_or(false), v),
        Err(e) => trace.end(true, &json!({ "jsonrpc_error": { "code": e.code, "message": e.message } })),
    }
    result
}

/// Refuse a call naming an argument its tool's schema does not declare, when
/// that schema says `additionalProperties: false`.
///
/// Clients do not enforce the schema: on 2026-12-21 an agent passed `model` to
/// `fleet__loop action=update` (which had no such field), got "ok: loop
/// updated", and told the boss the model had changed when it had not. A loud
/// error lets the agent correct itself instead of reporting a no-op as done.
fn refuse_unknown_args(name: &str, args: &Value) -> Option<Value> {
    let (unknown, accepted) = unknown_args(&tools_list_result(true, false), name, args)?;
    Some(tool_error(format!(
        "{name}: unknown argument(s) {}; nothing was done. This tool accepts: {}.",
        unknown.join(", "),
        accepted.join(", "),
    )))
}

/// `(unknown, accepted)` argument names for a call to `name`, or `None` when
/// every argument is declared, the tool is not listed, or its schema allows
/// extra properties.
fn unknown_args(tools: &Value, name: &str, args: &Value) -> Option<(Vec<String>, Vec<String>)> {
    let given = args.as_object()?;
    let schema = tools["tools"]
        .as_array()?
        .iter()
        .find(|t| t["name"].as_str() == Some(name))?
        .get("inputSchema")?;
    if schema.get("additionalProperties") != Some(&Value::Bool(false)) {
        return None;
    }
    let props = schema.get("properties")?.as_object()?;
    let mut unknown: Vec<String> = given
        .keys()
        .filter(|k| !props.contains_key(k.as_str()))
        .cloned()
        .collect();
    if unknown.is_empty() {
        return None;
    }
    unknown.sort();
    let mut accepted: Vec<String> = props.keys().cloned().collect();
    accepted.sort();
    Some((unknown, accepted))
}

fn dispatch_tool_call(name: &str, params: &Value) -> Result<Value, JsonRpcError> {
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    if let Some(refusal) = refuse_if_incognito(name, &args) {
        return Ok(refusal);
    }
    if let Some(refusal) = refuse_unknown_args(name, &args) {
        return Ok(refusal);
    }
    match name {
        "fleet__ask" => handle_fleet_ask_call(params),
        "fleet__render_a2ui" => handle_a2ui_render_call(params),
        "fleet__set_session_title" => handle_set_session_title_call(params),
        "fleet__permission_prompt" => handle_permission_prompt_call(params),
        "fleet__image" => handle_image_call(params),
        "fleet__image_edit" => handle_image_edit_call(params),
        n if crate::mcp_control::is_control_tool(n) => handle_control_tool_call(n, params),
        other => Err(JsonRpcError {
            code: -32602,
            message: format!("Unknown tool: {}", other),
        }),
    }
}

/// `Some(tool_error)` when this call came from a subagent rather than the
/// session itself. The parent-scoped tools (`fleet__plan`,
/// `fleet__set_session_title`) write against the session id, which a subagent
/// shares with its parent — see [`crate::subagent_caller`] for why that id is
/// the only one available and how the caller is told apart.
fn refuse_if_subagent(name: &str, effect: &str, args: &Value) -> Option<Value> {
    let agent_type = crate::subagent_caller::detect_tool_caller(&current_session_id(), name, args)?;
    Some(tool_error(crate::subagent_caller::subagent_tool_refusal(
        name,
        effect,
        &agent_type,
    )))
}

/// Handed back when a session that has already registered a `fleet handoff`
/// tries to raise one more Decision Card.
///
/// A registered relay fires from the **Stop** hook — i.e. the successor is
/// spawned by the turn *ending*. A card is precisely what stops the turn from
/// ending, so the relay sits frozen behind a click the boss has no reason to
/// make: `handoff::register` already froze the note, so whatever they answer
/// can no longer reach the successor (it comes back as a `tool_result` to a
/// session that is about to be replaced) and is silently dropped. The only
/// effect left is the wait and the click.
///
/// The interaction-mode guidance says all of this in prose — and agents kept
/// shipping a wrap-up card after registering anyway, which is the same failure shape
/// as the hand-rolled terminal option above: prose alone does not hold. Refuse
/// the call so the agent's only remaining move is the correct one, ending the
/// turn in plain text.
const PENDING_HANDOFF_ASK_REFUSAL: &str = "你已登记 fleet handoff，接力就绪 —— \
它靠本回合*结束*触发（Stop hook），而决策卡恰恰会把回合挂住等人点。note 在 register 那一刻已冻结，\
老板在这张卡上的回答既到不了后继者、也改不了 note，只会被静默丢弃。\
所以不要发这张卡：用一行纯文本收尾结束本回合，后继者会立刻起来。";

/// Refuse a card when this session has a relay registered and waiting to fire.
fn refuse_if_handoff_pending(session_id: &str) -> Option<Value> {
    if session_id.is_empty() {
        return None;
    }
    crate::handoff::read_pending(session_id)?;
    Some(tool_error(PENDING_HANDOFF_ASK_REFUSAL.to_string()))
}

/// True when the invoking session was spawned by Fleet — the gate for exposing
/// and running the control tools. Reads the session id from the same env the UI
/// tools use ([`current_session_id`]); an unresolvable id is treated as
/// not-Fleet-owned (the tools stay hidden and refuse), which is the safe default.
fn session_is_fleet_owned() -> bool {
    let sid = current_session_id();
    !sid.is_empty() && crate::launch_spec::was_fleet_spawned(&sid)
}

/// The `FLEET_CODEX_LAUNCH_TOKEN` this process carries, if any. Only Fleet's
/// Codex spawn sets it; [`crate::codex_launch::launch_token_is_pending`] checks
/// that it names a launch still in flight.
fn launch_token_env() -> Option<String> {
    std::env::var(crate::codex_launch::FLEET_CODEX_LAUNCH_TOKEN_ENV)
        .ok()
        .filter(|t| !t.is_empty())
}

/// Whether this process runs under an agy turn Fleet launched: its run-id env
/// names an existing run record. Like the codex launch token, this covers the
/// listing that happens before agy has minted the conversation id.
fn agy_run_is_fleet_launch() -> bool {
    std::env::var(crate::agy_hooks::RUN_ENV)
        .ok()
        .is_some_and(|r| crate::agy_source::session_id_for_run(r.trim()).is_some())
}

/// Whether `tools/list` advertises the control tools. A new Codex session lists
/// its tools before `thread.started`, when its session id cannot be resolved
/// yet, and keeps that list for its whole first process — so a live Fleet
/// launch token counts as Fleet-owned here. The call itself is still gated on
/// the resolved id ([`handle_control_tool_call`]), by which time the token
/// resolves. Without an id or a live token (a hand-launched claude/codex) the
/// control tools stay hidden.
fn listing_is_fleet_owned(
    sid_owned: bool,
    launch_token: Option<&str>,
    token_pending: impl Fn(&str) -> bool,
) -> bool {
    sid_owned || launch_token.is_some_and(token_pending)
}

/// Bridge a control-tool `tools/call` to [`crate::mcp_control::handle`]. Resolves
/// the session id and workspace cwd the same way the UI handlers do, then maps
/// its `Ok(text)` / `Err(text)` onto the MCP tool-result envelope. Defense in
/// depth: even though the tool is hidden from non-Fleet sessions, a direct call
/// is refused unless the session is Fleet-owned.
fn handle_control_tool_call(name: &str, params: &Value) -> Result<Value, JsonRpcError> {
    if !session_is_fleet_owned() {
        if launch_token_env().is_some_and(|t| crate::codex_launch::launch_token_is_pending(&t)) {
            return Ok(tool_error(format!(
                "{name}: Fleet launched this Codex session but has not recorded its \
                 session id yet (launch token not resolved). Retry in a few seconds."
            )));
        }
        return Ok(tool_error(format!(
            "{name} is only available in Fleet-launched sessions; use the `fleet` CLI instead."
        )));
    }
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    if let Some(effect) = crate::mcp_control::parent_scoped_effect(name) {
        if let Some(refusal) = refuse_if_subagent(name, effect, &args) {
            return Ok(refusal);
        }
    }
    if name == "fleet__job" && crate::mcp_control::flag(&args, "wake") {
        if let Some(refusal) =
            refuse_if_subagent(name, crate::mcp_control::JOB_WAKE_EFFECT, &args)
        {
            return Ok(refusal);
        }
    }
    if name == "fleet__task" && crate::mcp_control::arg(&args, "action").as_deref() == Some("set") {
        if let Some(refusal) =
            refuse_if_subagent(name, crate::mcp_control::TASK_SET_EFFECT, &args)
        {
            return Ok(refusal);
        }
    }
    if name == "fleet__task"
        && crate::mcp_control::arg(&args, "action").as_deref() == Some("kickoff")
    {
        if let Some(refusal) =
            refuse_if_subagent(name, crate::mcp_control::TASK_KICKOFF_EFFECT, &args)
        {
            return Ok(refusal);
        }
        return handle_task_kickoff_call(&args);
    }
    let sid = current_session_id();
    let session_id = (!sid.is_empty()).then_some(sid.as_str());
    let cwd = resolve_workspace_cwd();
    match crate::mcp_control::handle(name, &args, session_id, &cwd) {
        Ok(text) => Ok(json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        })),
        Err(text) => Ok(tool_error(text)),
    }
}

/// The workspace a tool call acts on: the agent's `CLAUDE_PROJECT_DIR` (what
/// the UI handlers chip on), falling back to the server's cwd (Fleet spawns the
/// agent with `.current_dir(workspace)`, which the MCP child inherits).
fn resolve_workspace_cwd() -> std::path::PathBuf {
    std::env::var("CLAUDE_PROJECT_DIR")
        .ok()
        .filter(|d| !d.trim().is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| {
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
        })
}

/// Shared arg plumbing for both image tools.
fn image_common_args(args: &Value) -> (Vec<String>, Option<String>, std::path::PathBuf) {
    let images = args
        .get("images")
        .and_then(Value::as_array)
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::trim)
                .filter(|p| !p.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    let model = args
        .get("model")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|m| !m.is_empty())
        .map(str::to_string);
    let workspace = args
        .get("workspace_path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|w| !w.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(resolve_workspace_cwd);
    (images, model, workspace)
}

fn required_str(args: &Value, field: &str) -> Result<String, JsonRpcError> {
    args.get(field)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .map(str::to_string)
        .ok_or_else(|| JsonRpcError {
            code: -32602,
            message: format!("Missing or blank `{field}` argument"),
        })
}

/// Render a finished turn for the agent.
///
/// The thread id leads because it is what the agent needs to iterate: without it
/// a follow-up revision has to start from scratch and loses the previous image
/// from context.
fn render_image_result(result: &crate::codex_image::GenerateImageResult) -> Value {
    let mut text = format!(
        "thread_id: {}  (pass this to fleet__image_edit to revise)\n\n{} new image(s):\n",
        result.thread_id,
        result.images.len()
    );
    for img in &result.images {
        text.push_str(&format!("- {} ({} bytes)\n", img.path, img.bytes));
    }
    if !result.timeline.is_empty() {
        text.push_str("\nWhat it did:\n");
        for ev in &result.timeline {
            text.push_str(&format!("- [{}] {}\n", ev.kind, ev.text));
        }
    }
    if !result.agent_message.trim().is_empty() {
        text.push_str(&format!("\nAgent note: {}", result.agent_message.trim()));
    }
    let mut content = vec![json!({ "type": "text", "text": text })];
    content.extend(result_thumbnails(result));
    json!({
        "content": content,
        "isError": false,
    })
}

/// One squeezed thumbnail per generated image, as MCP image blocks.
///
/// Without these the agent is drawing blind — it can only iterate on
/// `fleet__image_edit` from its own description of what it asked for, never
/// from what came back. They are thumbnails rather than originals because an
/// image's token cost scales with its *dimensions*: the squeeze lands around
/// 320px, roughly 150 tokens, while a 4K original would be thousands. The same
/// blocks are what the desktop and the phone already render as `_thumbs`, so
/// attaching them here lights up all three clients with no renderer change.
fn result_thumbnails(result: &crate::codex_image::GenerateImageResult) -> Vec<Value> {
    use base64::Engine as _;
    /// Cap the blocks per result: `n` can be 10, and ten thumbnails is already
    /// more than anyone reads back.
    const MAX_THUMBS: usize = 4;
    result
        .images
        .iter()
        .take(MAX_THUMBS)
        .filter_map(|img| {
            let bytes = std::fs::read(&img.path).ok()?;
            let mime = crate::wiki::mime_for_path(std::path::Path::new(&img.path));
            let (small, mime) = fleet_image::downscale_decision_asset(bytes, mime);
            // MCP's ImageContent shape — flat `data` + `mimeType`, not the
            // Messages API's `source.{media_type,data}`. Claude Code rejects
            // the whole result with "failed schema validation" otherwise, so
            // the agent loses the handle and paths of an image that was made.
            Some(json!({
                "type": "image",
                "data": base64::engine::general_purpose::STANDARD.encode(&small),
                "mimeType": mime,
            }))
        })
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ImageBackendChoice {
    Auto,
    OpenAi,
    Agy,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResolvedImageBackend {
    ImageApi,
    Codex,
    Agy,
}

fn parse_image_backend(args: &Value) -> Result<ImageBackendChoice, JsonRpcError> {
    let Some(raw) = args.get("backend") else {
        return Ok(ImageBackendChoice::Auto);
    };
    if raw.is_null() {
        return Ok(ImageBackendChoice::Auto);
    }
    let Some(s) = raw.as_str() else {
        return Err(JsonRpcError {
            code: -32602,
            message: "`backend` must be one of: \"auto\", \"openai\", \"agy\"".into(),
        });
    };
    match s.trim().to_ascii_lowercase().as_str() {
        "" | "auto" => Ok(ImageBackendChoice::Auto),
        "openai" => Ok(ImageBackendChoice::OpenAi),
        "agy" => Ok(ImageBackendChoice::Agy),
        other => Err(JsonRpcError {
            code: -32602,
            message: format!(
                "Invalid `backend` value '{other}'; expected one of: \"auto\", \"openai\", \"agy\""
            ),
        }),
    }
}

fn env_wants_codex(env_backend: Option<&str>, model: Option<&str>) -> bool {
    if env_backend.is_some_and(|v| v.trim().eq_ignore_ascii_case("codex")) {
        return true;
    }
    model.is_some_and(|m| !m.trim().starts_with("gpt-image"))
}

/// Decide which image generation backend should handle a `fleet__image` call.
///
/// Rules:
/// - Explicit `backend == "agy"` → `Agy`, or an explicit error in incognito mode
///   (`agy -p` persists conversations under `~/.gemini/antigravity-cli/`).
/// - Explicit `backend == "openai"` → OpenAI Images API (or legacy Codex when
///   selected by model/env and not incognito), never falling back to `agy`.
/// - `backend == "auto"` (default):
///   - `FLEET_IMAGE_BACKEND=agy` (when not incognito) → `Agy`.
///   - Legacy Codex routing (when not incognito) → `Codex`.
///   - Otherwise prefer `ImageApi`; when not incognito, no OpenAI/Codex auth is
///     available, and the local `agy` binary exists, fall back to `Agy`.
fn resolve_image_backend(
    choice: ImageBackendChoice,
    env_backend: Option<&str>,
    model: Option<&str>,
    incognito: bool,
    has_openai_auth: bool,
    has_agy_binary: bool,
) -> Result<ResolvedImageBackend, String> {
    match choice {
        ImageBackendChoice::Agy => {
            if incognito {
                return Err(
                    "backend=\"agy\" is not allowed in incognito mode (agy writes conversation state to ~/.gemini/antigravity-cli)"
                        .to_string(),
                );
            }
            Ok(ResolvedImageBackend::Agy)
        }
        ImageBackendChoice::OpenAi => {
            if incognito || !env_wants_codex(env_backend, model) {
                Ok(ResolvedImageBackend::ImageApi)
            } else {
                Ok(ResolvedImageBackend::Codex)
            }
        }
        ImageBackendChoice::Auto => {
            if !incognito && env_backend.is_some_and(|v| v.trim().eq_ignore_ascii_case("agy")) {
                return Ok(ResolvedImageBackend::Agy);
            }
            if !incognito && env_wants_codex(env_backend, model) {
                return Ok(ResolvedImageBackend::Codex);
            }
            if !incognito && !has_openai_auth && has_agy_binary {
                return Ok(ResolvedImageBackend::Agy);
            }
            Ok(ResolvedImageBackend::ImageApi)
        }
    }
}

fn agy_image_options_from_args(args: &Value) -> crate::agy_image::AgyImageOptions {
    let req = image_request_from_args("", args);
    crate::agy_image::AgyImageOptions {
        size: req.size,
        quality: req.quality,
        background: req.background,
        output_format: req.output_format,
        n: req.n,
        model: req.model,
    }
}

/// Bridge `fleet__image` to the configured image generation backend.
///
/// Deliberately **not** gated on `session_is_fleet_owned()`, unlike the control
/// tools: those are gated because a non-Fleet session has an equivalent `fleet`
/// CLI to fall back on, whereas image generation is a raw capability with no CLI
/// twin — hiding it would just leave a hand-launched session unable to make an
/// image at all.
fn handle_image_call(params: &Value) -> Result<Value, JsonRpcError> {
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let description = required_str(&args, "description")?;
    let backend_choice = parse_image_backend(&args)?;
    let (images, model, workspace) = image_common_args(&args);

    let incognito = crate::incognito::current_is_incognito(None);
    let env_backend = std::env::var(crate::image_api::BACKEND_ENV).ok();
    // Only probe OpenAI auth / `agy` binary when auto fallback could need them.
    let needs_auto_probe = backend_choice == ImageBackendChoice::Auto
        && !incognito
        && !env_backend
            .as_deref()
            .is_some_and(|v| v.trim().eq_ignore_ascii_case("agy"))
        && !env_wants_codex(env_backend.as_deref(), model.as_deref());
    let has_openai_auth = if needs_auto_probe {
        crate::image_api::load_auth(None).is_ok()
    } else {
        true
    };
    let has_agy_binary = if needs_auto_probe && !has_openai_auth {
        crate::agy_image::is_available()
    } else {
        false
    };

    let resolved = match resolve_image_backend(
        backend_choice,
        env_backend.as_deref(),
        model.as_deref(),
        incognito,
        has_openai_auth,
        has_agy_binary,
    ) {
        Ok(b) => b,
        Err(e) => return Ok(tool_error(e)),
    };

    match resolved {
        ResolvedImageBackend::ImageApi => {
            let mut req = image_request_from_args(&description, &args);
            req.images = images.iter().map(std::path::PathBuf::from).collect();
            if req
                .model
                .as_deref()
                .is_some_and(|m| !m.trim().starts_with("gpt-image"))
            {
                req.model = None;
            }
            let owner = current_session_id();
            match crate::image_api::run(&req, Some(owner.as_str())) {
                Ok(result) => Ok(render_image_result(&result)),
                Err(e) => Ok(tool_error(e)),
            }
        }
        ResolvedImageBackend::Codex => match crate::codex_image::generate_image(
            &workspace.to_string_lossy(),
            &description,
            &images,
            model.as_deref(),
        ) {
            Ok(result) => Ok(render_image_result(&result)),
            Err(e) => Ok(tool_error(e)),
        },
        ResolvedImageBackend::Agy => {
            let opts = agy_image_options_from_args(&args);
            match crate::agy_image::generate_image(
                &workspace.to_string_lossy(),
                &description,
                &images,
                &opts,
            ) {
                Ok(result) => Ok(render_image_result(&result)),
                Err(e) => Ok(tool_error(e)),
            }
        }
    }
}

/// Bridge `fleet__image_edit` to whichever backend owns this handle.
///
/// Routing is by handle shape, not by preference: an `img-` handle came from
/// the native store, an `agy-` handle came from Antigravity CLI, and a bare
/// UUID is a Codex thread whose previous image the other paths cannot see.
fn handle_image_edit_call(params: &Value) -> Result<Value, JsonRpcError> {
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let thread_id = required_str(&args, "thread_id")?;
    let instruction = required_str(&args, "instruction")?;
    let (images, model, workspace) = image_common_args(&args);

    if crate::image_api::is_native_handle(&thread_id) {
        let template = image_request_from_args(&instruction, &args);
        let owner = current_session_id();
        return match crate::image_api::run_edit(
            &thread_id,
            &instruction,
            &images,
            &template,
            Some(owner.as_str()),
        ) {
            Ok(result) => Ok(render_image_result(&result)),
            Err(e) => Ok(tool_error(e)),
        };
    }

    if crate::incognito::current_is_incognito(None) {
        return Ok(tool_error(format!(
            "'{thread_id}' is not an image this incognito session generated; pass the thread_id fleet__image returned"
        )));
    }

    if crate::agy_image::is_agy_handle(&thread_id) {
        let opts = agy_image_options_from_args(&args);
        return match crate::agy_image::edit_image(
            &workspace.to_string_lossy(),
            &thread_id,
            &instruction,
            &images,
            &opts,
        ) {
            Ok(result) => Ok(render_image_result(&result)),
            Err(e) => Ok(tool_error(e)),
        };
    }

    match crate::codex_image::edit_image(
        &workspace.to_string_lossy(),
        &thread_id,
        &instruction,
        &images,
        model.as_deref(),
    ) {
        Ok(result) => Ok(render_image_result(&result)),
        Err(e) => Ok(tool_error(e)),
    }
}

/// Property shared by both image tools' schemas.
fn image_shared_properties() -> Value {
    json!({
        "images": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Absolute paths to local reference images to attach. They inform style/composition/subject; they are not returned as-is."
        },
        "model": {
            "type": "string",
            "enum": ["gpt-image-2.5-flare", "gpt-image-2.5-sunburst", "gpt-image-2"],
            "description": "Image model. `gpt-image-2.5-flare` (default) is the fast tier; `gpt-image-2.5-sunburst` costs the same but renders slower and sharper — use it for final assets, dense text and identity-sensitive edits. ONLY HONOURED WITH AN OPENAI_API_KEY: on the ChatGPT plan quota the backend ignores this field entirely (measured 2026-09-20 — a nonsense model name still returned a picture)."
        },
        "quality": {
            "type": "string",
            "enum": ["low", "medium", "high", "xhigh", "max", "auto"],
            "description": "Render effort. `low` for drafts and thumbnails; `high` and up for final assets. `xhigh` and `max` exist only on the 2.5 models. ONLY HONOURED WITH AN OPENAI_API_KEY: on the ChatGPT plan quota every tier comes back as `low`. The result line reports what the backend actually used, so check it rather than assuming."
        },
        "size": {
            "type": "string",
            "description": "`auto`, or WIDTHxHEIGHT. Edges must be multiples of 16px and at most 3840px, aspect ratio at most 3:1, total pixels between 655,360 and 8,294,400. Common: 1024x1024, 1536x1024, 2048x1152, 3840x2160. ONLY HONOURED WITH AN OPENAI_API_KEY: on the ChatGPT plan quota the backend picks its own dimensions."
        },
        "background": {
            "type": "string",
            "enum": ["transparent", "opaque", "auto"],
            "description": "Output transparency. `transparent` needs output_format png or webp. This is the alpha channel, not the scene's backdrop — describe that in the prompt."
        },
        "output_format": {
            "type": "string",
            "enum": ["png", "jpeg", "webp"],
            "description": "File format, png by default."
        },
        "n": {
            "type": "integer",
            "minimum": 1,
            "maximum": 10,
            "description": "Variants of THIS prompt, 1-10. Distinct assets want distinct calls, not a higher n."
        },
        "workspace_path": {
            "type": "string",
            "description": "Workspace to run in. Only used by the legacy Codex fallback; you rarely need to set this."
        }
    })
}

/// Build an [`crate::image_api::ImageRequest`] from tool arguments.
///
/// Every knob is optional and every unset one is left absent rather than
/// defaulted, so the API's own default applies — pinning them to `auto` is the
/// exact limitation of the Codex built-in tool this replaces.
fn image_request_from_args(prompt: &str, args: &Value) -> crate::image_api::ImageRequest {
    let str_arg = |field: &str| {
        args.get(field)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|v| !v.is_empty())
            .map(str::to_string)
    };
    let mut req = crate::image_api::ImageRequest::new(prompt);
    req.model = str_arg("model");
    req.quality = str_arg("quality");
    req.size = str_arg("size");
    req.background = str_arg("background");
    req.output_format = str_arg("output_format");
    req.n = args
        .get("n")
        .and_then(Value::as_u64)
        .and_then(|n| u8::try_from(n).ok());
    req
}

fn image_tool_def() -> Value {
    let mut properties = image_shared_properties();
    properties["description"] = json!({
        "type": "string",
        "description": "What to draw. Be specific about subject, style, composition, and any verbatim text; state the exact pixel size if it matters."
    });
    properties["backend"] = json!({
        "type": "string",
        "enum": ["auto", "openai", "agy"],
        "description": "Image generation backend. `auto` (default) prefers the OpenAI Images API (OPENAI_API_KEY or Codex ChatGPT session) and automatically falls back to local Antigravity CLI (`agy`) when neither OpenAI credential is available; `openai` forces the OpenAI/Codex path with no `agy` fallback; `agy` forces Antigravity CLI (not allowed in incognito mode). Can also be pinned with FLEET_IMAGE_BACKEND=agy."
    });
    json!({
        "name": "fleet__image",
        "description": "Generate a NEW raster image (illustration, sprite, mockup, hero image, texture) through the OpenAI Images API (`gpt-image-2.5-flare` by default, with `quality`, `size`, `background` and `n` under your control) or Antigravity CLI (`agy`). Authenticates with OPENAI_API_KEY when one is set, otherwise with the local Codex ChatGPT session (plan quota), or falls back to local `agy` in `auto` mode when neither OpenAI credential is available (pass `backend: \"agy\"` or set FLEET_IMAGE_BACKEND=agy to choose `agy` explicitly). Use this instead of hand-writing SVG/HTML/CSS when the deliverable is genuinely a bitmap; prefer editing repo-native vectors when extending an existing icon or logo system. Returns a `thread_id` plus absolute paths on this machine — keep it and call fleet__image_edit to revise instead of regenerating from scratch. The file stays put, so pass the path to fleet__ask `images` to show it, fleet__artifact to hand it over, or copy it into the repo yourself. Blocks for tens of seconds, longer at high quality or 4K.",
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": ["description"],
            "additionalProperties": false
        }
    })
}

fn image_edit_tool_def() -> Value {
    let mut properties = image_shared_properties();
    properties["thread_id"] = json!({
        "type": "string",
        "description": "The thread_id returned by a previous fleet__image or fleet__image_edit call. The image being revised must have come from that thread."
    });
    properties["instruction"] = json!({
        "type": "string",
        "description": "What to change, phrased as a single targeted edit (\"make the scarf blue\", \"remove the background text\"). Everything not mentioned is kept. One change per call iterates better than several at once."
    });
    json!({
        "name": "fleet__image_edit",
        "description": "Revise an image you generated earlier with fleet__image — this is the \"keep tweaking until it's right\" path. The previous image is resent as the edit target, so the change builds on it rather than starting over, and everything you don't mention is preserved. Accepts the same quality/size/background/model controls as fleet__image. Returns only the images THIS round produced, under a new thread_id; the original is left intact to revise again if this round went the wrong way. Requires the thread_id from the earlier call; if you don't have one, use fleet__image first. To revise a plain local file Fleet did not generate, attach it via `images` on fleet__image instead.",
        "inputSchema": {
            "type": "object",
            "properties": properties,
            "required": ["thread_id", "instruction"],
            "additionalProperties": false
        }
    })
}

fn handle_set_session_title_call(params: &Value) -> Result<Value, JsonRpcError> {
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let title = args
        .get("title")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|title| !title.is_empty())
        .ok_or_else(|| JsonRpcError {
            code: -32602,
            message: "Missing or blank `title` argument".into(),
        })?;
    let session_id = current_session_id();
    if session_id.is_empty() {
        return Ok(tool_error(
            "Fleet could not resolve the current session id; continue without setting a title."
                .into(),
        ));
    }
    if let Some(refusal) = refuse_if_subagent(
        "fleet__set_session_title",
        "renamed your PARENT session",
        &args,
    ) {
        return Ok(refusal);
    }
    let workspace_path = std::env::current_dir()
        .map(|path| path.to_string_lossy().into_owned())
        .unwrap_or_default();
    let outcome = match crate::session_title::set_agent_title(
        &session_id,
        &workspace_path,
        title.to_string(),
    ) {
        Ok(outcome) => outcome,
        Err(error) => {
            return Ok(tool_error(format!(
                "Failed to set Fleet session title: {error}"
            )))
        }
    };

    if outcome == crate::session_title::AgentTitleOutcome::ManualTitlePreserved {
        return Ok(json!({
            "content": [{
                "type": "text",
                "text": "Session already has a manual title; kept the user's title unchanged.",
            }],
            "structuredContent": { "updated": false, "reason": "manual_title" },
            "isError": false,
        }));
    }

    Ok(json!({
        "content": [{
            "type": "text",
            "text": format!("Session title set to: {title}"),
        }],
        "structuredContent": { "title": title, "updated": true },
        "isError": false,
    }))
}

/// The session id of the agent that invoked this MCP tool, across agent sources.
///
/// For **Claude Code** the id arrives via `CLAUDE_CODE_SESSION_ID` (verified
/// empirically: the value equals the transcript UUID, e.g.
/// `~/.claude/projects/<proj>/<uuid>.jsonl`, which is exactly what
/// `session::parse_session_info` keys `SessionInfo.id` on). For **Codex** — which
/// exposes no session-id env of its own — Fleet stamps the MCP server's env at
/// spawn: a resume carries `FLEET_SESSION_ID` (the thread id, known up front), a
/// new spawn carries `FLEET_CODEX_LAUNCH_TOKEN` (resolved to the thread id once
/// `thread.started` lands). All three collapse into the one precedence in
/// [`crate::codex_launch::resolve_fleet_session_id_from_env`], shared with the
/// `fleet` CLI. Returning a real id lets the desktop decision panel resolve which
/// session a `fleet__ask` / `fleet__render_a2ui` card belongs to so its inline
/// SessionDetail side column can open.
fn current_session_id() -> String {
    crate::codex_launch::resolve_fleet_session_id_from_env().unwrap_or_default()
}

/// Workspace-name chip for the agent's `CLAUDE_PROJECT_DIR`. Empty when unset.
fn project_dir_workspace_name() -> String {
    workspace_name_from_project_dir(std::env::var("CLAUDE_PROJECT_DIR").ok().as_deref())
}

/// Pure core of [`project_dir_workspace_name`]: route the project dir through
/// the shared helper so `.worktrees/<task-id>` collapses to the repo name (and
/// the chat workspace is renamed) — matching the session list, not the raw
/// basename. Split out so it is testable without mutating process env.
fn workspace_name_from_project_dir(dir: Option<&str>) -> String {
    dir.map(crate::session::workspace_name).unwrap_or_default()
}

/// RAII clear for the in-flight-ask marker: registered at the top of a card
/// producer, dropped (cleared) on every normal return so the session frees up as
/// soon as the card resolves. On the timeout→park path the process is SIGINT'd
/// before Drop runs — that is fine: the parked card then guards re-entry, and a
/// marker left by a dead pid is treated as stale on the next register.
struct InflightGuard {
    session_id: String,
    request_id: String,
}

impl InflightGuard {
    fn new(session_id: &str, request_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            request_id: request_id.to_string(),
        }
    }
}

impl Drop for InflightGuard {
    fn drop(&mut self) {
        crate::parked::clear_inflight_ask(&self.session_id, &self.request_id);
    }
}

/// Labels that mean nothing but "we are done here" — the pre-v3 convention the
/// card's permanent terminal button replaced. Matched against the *whole*
/// normalised label, never as a substring: an option like
/// "Run tests then merge before wrapping up" or "Finish the migration script" is a real next
/// action that happens to mention finishing, and must stay allowed.
const END_OPTION_LABELS: &[&str] = &[
    // zh
    "收工",
    "收工了",
    "收工吧",
    "下班",
    "下班了",
    "任务结束",
    "结束任务",
    "结束",
    "结束会话",
    "放弃任务",
    "到此为止",
    "就这样",
    "完事",
    "完事了",
    "干完了",
    "没别的了",
    "没有了",
    // en
    "done",
    "all done",
    "im done",
    "i'm done",
    "we're done",
    "were done",
    "we are done",
    "finish",
    "finished",
    "finish task",
    "finish the task",
    "end task",
    "end the task",
    "end session",
    "task complete",
    "task completed",
    "complete",
    "completed",
    "wrap up",
    "wrap it up",
    "wrapping up",
    "call it a day",
    "that's all",
    "thats all",
    "that is all",
    "nothing else",
    "nothing more",
    "no further action",
    "stop here",
    "sign off",
];

/// The subset of [`END_OPTION_LABELS`] that means "stop, unfinished" rather than
/// "stop, done" — they map the repaired card's terminal button to 「放弃任务」.
const END_OPTION_ABANDON_LABELS: &[&str] = &["放弃任务", "放弃", "不做了", "abandon", "give up"];

/// True when `label` is a hand-rolled terminal option (see [`END_OPTION_LABELS`]).
fn is_hand_rolled_end_option(label: &str) -> bool {
    normalize_option_label(label)
        .map(|n| END_OPTION_LABELS.contains(&n.as_str()))
        .unwrap_or(false)
}

/// True when a hand-rolled terminal option means "abandon", not "done".
fn end_option_means_abandon(label: &str) -> bool {
    normalize_option_label(label)
        .map(|n| END_OPTION_ABANDON_LABELS.contains(&n.as_str()))
        .unwrap_or(false)
}

/// Normalise an option label for whole-string matching against the tables above.
fn normalize_option_label(label: &str) -> Option<String> {
    let mut norm = label.trim().to_lowercase();
    // Agents append " (Recommended)" per the guidance; strip it before matching.
    for suffix in [" (recommended)", "（recommended）", " (推荐)", "（推荐）"] {
        if let Some(stripped) = norm.strip_suffix(suffix) {
            norm = stripped.to_string();
        }
    }
    // Drop decorative padding (emoji, ✅, quotes, trailing 。！~) from both ends
    // so "✅ Done!" normalises to "done". `is_alphanumeric` is true for Han and
    // Kana, so CJK labels survive this untouched.
    let norm = norm
        .trim_matches(|c: char| !c.is_alphanumeric() && c != '\'')
        .trim();
    if norm.is_empty() {
        None
    } else {
        Some(norm.to_string())
    }
}

/// What [`strip_hand_rolled_end_options`] removed from a `fleet__ask` payload.
struct StrippedEndOptions {
    /// Labels dropped, in payload order — echoed back to the agent.
    labels: Vec<String>,
    /// True when at least one dropped label meant "done" rather than "abandon";
    /// it forces the card's terminal button to 「结束任务」.
    implies_complete: bool,
}

impl StrippedEndOptions {
    fn is_empty(&self) -> bool {
        self.labels.is_empty()
    }

    /// The note appended to the agent's tool result, so the repair is visible
    /// rather than silent — the agent should stop emitting these options.
    fn note(&self) -> String {
        format!(
            "[fleet] Dropped {} hand-rolled terminal option(s) from your card ({}) and set \
             `taskComplete: {}` instead. Every card already carries a permanent end-the-task \
             button; never put 「收工」/「任务结束」/\"Done\" in `options` — set the top-level \
             `taskComplete` boolean yourself next time.",
            self.labels.len(),
            self.labels
                .iter()
                .map(|l| format!("\"{l}\""))
                .collect::<Vec<_>>()
                .join(", "),
            self.implies_complete
        )
    }
}

/// Remove hand-rolled terminal options in place and report what went.
///
/// Rejecting the whole call (what this guard did until 2026-09-17) cost a full
/// round trip to re-send a card the server had already understood: the label
/// table identifies the option precisely enough to repair the payload, so
/// repair it. The agent still learns about it — [`StrippedEndOptions::note`]
/// rides back with the answers.
fn strip_hand_rolled_end_options(
    questions: &mut [crate::mcp_ipc::FleetAskQuestion],
) -> StrippedEndOptions {
    let mut out = StrippedEndOptions {
        labels: Vec::new(),
        implies_complete: false,
    };
    for q in questions.iter_mut() {
        q.options.retain(|o| {
            if !is_hand_rolled_end_option(&o.label) {
                return true;
            }
            if !end_option_means_abandon(&o.label) {
                out.implies_complete = true;
            }
            out.labels.push(o.label.clone());
            false
        });
    }
    out
}

fn handle_fleet_ask_call(params: &Value) -> Result<Value, JsonRpcError> {
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    match args.get("action").and_then(Value::as_str).unwrap_or("ask") {
        "ask" => run_fleet_ask(params, |_| {}),
        "wait" => handle_fleet_ask_wait(params, &args),
        "withdraw" => handle_fleet_ask_withdraw(params, &args),
        other => Err(JsonRpcError {
            code: -32602,
            message: format!("Unknown `action` {other:?}: expected ask, wait or withdraw"),
        }),
    }
}

/// The request of a card this session may `wait` on or `withdraw`: its request
/// file still exists and it was raised by the calling session.
fn owned_open_card(args: &Value) -> Result<crate::mcp_ipc::FleetAskRequest, String> {
    let id = args
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if id.is_empty() {
        return Err("`request_id` is required for action wait / withdraw.".into());
    }
    let session_id = current_session_id();
    match crate::mcp_ipc::read_request(id) {
        Some(req) if !session_id.is_empty() && req.session_id == session_id => Ok(req),
        _ => Err(format!(
            "No open card {id} for this session (it may already be answered/delivered or withdrawn)."
        )),
    }
}

/// `fleet__ask action=wait`: go back to waiting on a card that stepped aside
/// for a message (see [`crate::ask_preempt`]). Returns at once when the boss
/// already answered it.
fn handle_fleet_ask_wait(params: &Value, args: &Value) -> Result<Value, JsonRpcError> {
    let req = match owned_open_card(args) {
        Ok(req) => req,
        Err(e) => return Ok(tool_error(e)),
    };
    if !crate::parked::register_inflight_ask(&req.session_id, &req.id) {
        return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
    }
    let _inflight = InflightGuard::new(&req.session_id, &req.id);
    crate::ask_preempt::clear_detached(&req.id);
    let stripped = StrippedEndOptions {
        labels: Vec::new(),
        implies_complete: false,
    };
    let result = await_card(&req, &stripped, params)?;
    // A kickoff card that stepped aside kept its record for this moment.
    if !crate::ask_preempt::is_detached(&req.id) && !crate::parked::is_parked(&req.id) {
        if let Some(pending) = crate::task_kickoff::take_pending(&req.id) {
            return finish_kickoff(result, &pending);
        }
    }
    Ok(result)
}

/// `fleet__ask action=withdraw`: take a card the agent no longer needs off the
/// boss's screen. An answer that is already in is never swallowed: the check
/// and the removal are one step ([`crate::mcp_ipc::withdraw`]), and an answer
/// found there is handed back exactly as `wait` would have returned it.
fn handle_fleet_ask_withdraw(params: &Value, args: &Value) -> Result<Value, JsonRpcError> {
    let req = match owned_open_card(args) {
        Ok(req) => req,
        Err(e) => return Ok(tool_error(e)),
    };
    match crate::mcp_ipc::withdraw(&req.id) {
        crate::mcp_ipc::WithdrawOutcome::Withdrawn => {}
        crate::mcp_ipc::WithdrawOutcome::Answered(_) => {
            let mut result = handle_fleet_ask_wait(params, args)?;
            let note = format!(
                "Card {} was not withdrawn: the boss had already resolved it. Act on their response above.",
                req.id
            );
            // Appended, never prepended: agents parse the first block of an
            // answered result as the answers JSON.
            if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
                content.push(json!({ "type": "text", "text": note }));
            }
            if let Some(structured) = result.get_mut("structuredContent").and_then(Value::as_object_mut) {
                structured.insert("withdrawRefused".into(), json!(note));
            }
            return Ok(result);
        }
        crate::mcp_ipc::WithdrawOutcome::Gone => {
            return Ok(tool_error(format!(
                "No open card {} for this session (it may already be answered/delivered or withdrawn).",
                req.id
            )));
        }
    }
    crate::task_kickoff::take_pending(&req.id);
    persist_fleet_ask_history(
        &req,
        crate::decision_history::FleetAskOutcome::Withdrawn,
        std::collections::BTreeMap::new(),
    );
    Ok(json!({
        "content": [{ "type": "text", "text": format!("Card {} withdrawn; it is no longer on the boss's screen.", req.id) }],
        "isError": false,
    }))
}

/// Refusal for a new card while an earlier one stepped aside and is still open.
fn detached_card_refusal(open: &crate::ask_preempt::DetachedCard) -> Value {
    let (tool, id) = (open.kind.tool_name(), open.request_id.as_str());
    tool_error(format!(
        "Card {id} is still open on the boss's screen. Call {tool} with {{\"action\":\"wait\",\"request_id\":\"{id}\"}} or {{\"action\":\"withdraw\",\"request_id\":\"{id}\"}} first, then raise a new card."
    ))
}

/// `fleet__task action=kickoff`: raise the kickoff card through the ordinary
/// `fleet__ask` producer and act on the answer — see [`crate::task_kickoff`].
/// Only 开工 settles the task; any other answer is handed back unchanged.
///
/// The kickoff is filed under the card's request id before the wait starts,
/// because a card that times out is parked and answered later by a process
/// that never saw this call ([`crate::parked::answer_with`] applies it then).
/// The sub-task and subagent refusals are the card path's own.
fn handle_task_kickoff_call(args: &Value) -> Result<Value, JsonRpcError> {
    use crate::task_kickoff as tk;
    let kickoff = match tk::parse_research(args) {
        Ok(k) => k,
        Err(e) => return Ok(tool_error(e)),
    };
    let session_id = current_session_id();
    if session_id.is_empty() {
        return Ok(tool_error(
            "Fleet could not resolve the current session id, so it cannot tell which task to \
             kick off."
                .into(),
        ));
    }
    let (title, locale) = crate::claude_launch::guidance_voice();
    let question = tk::card_question(&kickoff, &locale);
    let question_text = question.question.clone();
    let cwd = resolve_workspace_cwd();
    let pending = tk::PendingKickoff {
        session_id: session_id.clone(),
        cwd: cwd.to_string_lossy().into_owned(),
        question: question_text.clone(),
        title: title.clone(),
        locale: locale.clone(),
        kickoff: kickoff.clone(),
    };
    let params = json!({ "arguments": { "questions": [question] } });
    let mut queued: Option<String> = None;
    let result = run_fleet_ask(&params, |request_id| {
        if let Err(e) = tk::save_pending(request_id, &pending) {
            eprintln!("task_kickoff save_pending: {e}");
        }
        queued = Some(request_id.to_string());
    })?;
    // A parked card keeps its record for whoever answers it later, and one that
    // stepped aside for a message keeps it for the `wait` that picks it up.
    if let Some(request_id) = queued.as_deref() {
        if crate::ask_preempt::is_detached(request_id) {
            return Ok(result);
        }
        if !crate::parked::is_parked(request_id) {
            tk::take_pending(request_id);
        }
    }
    finish_kickoff(result, &pending)
}

/// Act on a kickoff card's resolved result: settle the task on 开工, otherwise
/// hand the answer back with the not-started note.
fn finish_kickoff(
    result: Value,
    pending: &crate::task_kickoff::PendingKickoff,
) -> Result<Value, JsonRpcError> {
    use crate::task_kickoff as tk;
    let crate::task_kickoff::PendingKickoff {
        session_id,
        cwd,
        question: question_text,
        title,
        locale,
        kickoff,
    } = pending;
    let cwd = std::path::Path::new(cwd);
    if result.get("isError").and_then(Value::as_bool).unwrap_or(false) {
        return Ok(result);
    }
    let answers: std::collections::BTreeMap<String, String> = result
        .get("structuredContent")
        .and_then(|c| c.get("answers"))
        .and_then(|a| serde_json::from_value(a.clone()).ok())
        .unwrap_or_default();
    // Neither branch below carries `structuredContent`: when a result has one,
    // Claude Code 2.1.284 hands the model that JSON and drops `content`, so the
    // research layer (or the not-started note) would never reach it. Seen in
    // trial session 8c57567d: the kickoff result arrived as
    // `{"answers":…,"started":true}` with no research layer.
    let answer = tk::answer_of(&answers, question_text).unwrap_or("");
    if !tk::is_start_answer(answer) {
        let mut result = result;
        if let Some(obj) = result.as_object_mut() {
            obj.remove("structuredContent");
        }
        if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
            content.push(json!({ "type": "text", "text": tk::not_started_note(locale) }));
        }
        return Ok(result);
    }
    match tk::apply_start(session_id, cwd, kickoff, title, locale) {
        Ok(text) => Ok(json!({
            "content": [{ "type": "text", "text": text }],
            "isError": false,
        })),
        Err(e) => Ok(tool_error(format!(
            "The boss pressed 开工 but Fleet could not settle the task: {e}"
        ))),
    }
}

/// Accept `images` an agent put in the wrong place instead of silently
/// dropping it. Seen in ~9% of image-bearing cards (2026-10): a top-level
/// `images` sibling of `reviewDocs`, often as a JSON-encoded string, which
/// serde never reads — the card then shows an empty box where the image was.
/// A string-encoded `questions[i].images` is decoded in place; a top-level
/// one is moved into the question whose `html` mentions each image's name
/// (the first question when none does).
fn hoist_misplaced_images(args: &mut Value) {
    fn decode(v: Value) -> Option<Vec<Value>> {
        match v {
            Value::Array(a) => Some(a),
            Value::String(s) => match serde_json::from_str(&s) {
                Ok(Value::Array(a)) => Some(a),
                _ => None,
            },
            _ => None,
        }
    }
    let Some(obj) = args.as_object_mut() else { return };
    let top = obj.remove("images").and_then(decode);
    let Some(questions) = obj.get_mut("questions").and_then(Value::as_array_mut) else {
        return;
    };
    for q in questions.iter_mut() {
        if let Some(qo) = q.as_object_mut() {
            // Only touch a string-encoded value: removing first and matching
            // after would silently drop the normal array form.
            if matches!(qo.get("images"), Some(Value::String(_))) {
                if let Some(a) = qo.remove("images").and_then(decode) {
                    qo.insert("images".into(), Value::Array(a));
                }
            }
        }
    }
    let Some(top) = top else { return };
    for img in top {
        let name = img.get("name").and_then(Value::as_str).unwrap_or_default();
        let target = questions
            .iter()
            .position(|q| {
                !name.is_empty()
                    && q.get("html").and_then(Value::as_str).is_some_and(|h| h.contains(name))
            })
            .unwrap_or(0);
        let Some(qo) = questions.get_mut(target).and_then(Value::as_object_mut) else {
            return;
        };
        match qo.entry("images").or_insert_with(|| Value::Array(Vec::new())) {
            Value::Array(a) => a.push(img),
            other => *other = Value::Array(vec![img]),
        }
    }
}

/// Relative `<img src>` names in a question's `html` that will not resolve:
/// absent from its `images`, or listed with a source `path` that does not
/// exist (`ingest_images` skips those silently). Absolute URLs, `data:` URIs
/// and root-relative paths are the agent's own business and are ignored.
fn unresolved_image_refs(q: &crate::mcp_ipc::FleetAskQuestion) -> Vec<String> {
    let Some(html) = q.html.as_deref() else { return Vec::new() };
    let mut missing = Vec::new();
    for src in img_srcs(html) {
        let src = src.trim();
        if src.is_empty() || src.contains(':') || src.starts_with('/') || src.starts_with('#') {
            continue;
        }
        let ok = q
            .images
            .iter()
            .any(|img| img.name == src && std::path::Path::new(&img.path).exists());
        if !ok && !missing.iter().any(|m| m == src) {
            missing.push(src.to_string());
        }
    }
    missing
}

/// Quoted `src` values of every `<img>` tag. A plain scan, not an HTML parser:
/// enough for the hand-written previews agents send.
fn img_srcs(html: &str) -> Vec<&str> {
    let lower = html.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut from = 0;
    while let Some(off) = lower[from..].find("<img") {
        let start = from + off + 4;
        let end = lower[start..].find('>').map_or(lower.len(), |e| start + e);
        let tag = &lower[start..end];
        let mut i = 0;
        while let Some(p) = tag[i..].find("src") {
            let at = i + p;
            i = at + 3;
            if at > 0 && !tag.as_bytes()[at - 1].is_ascii_whitespace() {
                continue;
            }
            let rest = tag[i..].trim_start();
            let Some(rest) = rest.strip_prefix('=') else { continue };
            let rest = rest.trim_start();
            let Some(quote) = rest.chars().next().filter(|c| *c == '"' || *c == '\'') else {
                continue;
            };
            let val_start = start + (tag.len() - rest.len()) + 1;
            if let Some(len) = html[val_start..end].find(quote) {
                out.push(&html[val_start..val_start + len]);
            }
            break;
        }
        from = end.min(lower.len());
        if from == lower.len() {
            break;
        }
    }
    out
}

/// The `fleet__ask` producer. `on_queued` runs with the request id once the
/// card has been handed to the consumer and before the wait — the one moment a
/// caller can file something under the id while it is still certain to matter.
fn run_fleet_ask(params: &Value, on_queued: impl FnOnce(&str)) -> Result<Value, JsonRpcError> {
    let mut args = params.get("arguments").cloned().unwrap_or(Value::Null);
    hoist_misplaced_images(&mut args);
    // Definition-question checks (`kind: "definition"`): see `ask_definition`
    // for the 2026-10-28 comeback-definition card that motivated them.
    let (_, locale) = crate::claude_launch::guidance_voice();
    crate::ask_definition::vet_and_fold(&mut args, &locale)
        .map_err(|message| JsonRpcError { code: -32602, message })?;
    let mut questions: Vec<crate::mcp_ipc::FleetAskQuestion> = match args.get("questions").cloned()
    {
        Some(q) => serde_json::from_value(q).map_err(|e| JsonRpcError {
            code: -32602,
            message: format!("Invalid `questions` payload: {e}"),
        })?,
        None => {
            return Err(JsonRpcError {
                code: -32602,
                message: "Missing `questions` argument".into(),
            });
        }
    };
    if questions.is_empty() {
        return Err(JsonRpcError {
            code: -32602,
            message: "`questions` must not be empty".into(),
        });
    }

    // Terminal-option repair: every card already renders a permanent
    // end-the-task button whose wording comes from `taskComplete`, so a
    // hand-rolled 「收工」/「任务结束」/"Done" option is both a wasted option slot
    // and a terminal press Fleet cannot record (it comes back as an ordinary
    // answer, leaving the session's outcome unset). Strip it and derive
    // `taskComplete` from it rather than bouncing the whole call — the label
    // table already knows exactly which option it is, so a rejection only buys
    // a round trip for an edit the server can make itself. Must run before the
    // answer-surface check below, which counts what is left.
    let stripped = strip_hand_rolled_end_options(&mut questions);

    // Answerability guard: `header`/`question` are the only serde-required
    // fields, so a question with no `options`, no `html` and no `formFields`
    // deserialises fine yet renders as a free-text-only card — no clickable or
    // fillable answer surface. The native AskUserQuestion tool forbids this (it
    // marks `options` required with `minItems: 2`); restore that contract here
    // while still allowing `fleet__ask`'s pure-html and pure-form extension
    // cards. A single lone option is likewise unanswerable-by-choice, so
    // require at least two when options is the only surface — except right
    // after a terminal-option strip, where one real option plus the card's
    // free-text escape hatch is still answerable and bouncing the call would
    // undo the repair.
    let min_options = if stripped.is_empty() { 2 } else { 1 };
    if let Some(idx) = questions
        .iter()
        .position(|q| q.options.len() < min_options && q.html.is_none() && q.form_fields.is_empty())
    {
        return Err(JsonRpcError {
            code: -32602,
            message: if stripped.is_empty() {
                format!(
                    "Question {} has no answer surface: give it at least 2 `options`, or `html`, or `formFields`.",
                    idx + 1
                )
            } else {
                format!(
                    "Question {} had nothing left after dropping its hand-rolled terminal \
                     option(s) ({}). Every card already carries a permanent end-the-task button, \
                     so those options are never needed — set the top-level `taskComplete` boolean \
                     and give the question real options, `html` or `formFields`.",
                    idx + 1,
                    stripped.labels.join(", ")
                )
            },
        });
    }

    // Broken-image guard: an `<img src="x.png">` whose file never reaches the
    // question's asset dir renders as an empty box on the card, and the agent
    // never finds out. Bounce it so the agent re-sends with working images.
    for (idx, q) in questions.iter().enumerate() {
        let missing = unresolved_image_refs(q);
        if !missing.is_empty() {
            return Err(JsonRpcError {
                code: -32602,
                message: format!(
                    "Question {}'s `html` references image(s) {} that are not in that question's \
                     `images` array, or whose `path` does not exist. `images` belongs INSIDE each \
                     question object (next to `html`), as a JSON array of {{name, path}} — not at \
                     the top level and not as a JSON-encoded string. Re-send the card with \
                     questions[{}].images listing every referenced file.",
                    idx + 1,
                    missing.iter().map(|m| format!("\"{m}\"")).collect::<Vec<_>>().join(", "),
                    idx
                ),
            });
        }
    }

    // Handoff guard: see `PENDING_HANDOFF_ASK_REFUSAL`. Ahead of the heartbeat
    // check — with a relay registered there is no card to raise regardless of
    // whether a consumer is up, and the fall-back hint that check hands back
    // ("use AskUserQuestion instead") is exactly the wrong next move here.
    let session_id = current_session_id();
    if let Some(refusal) = refuse_if_handoff_pending(&session_id) {
        return Ok(refusal);
    }

    // Heartbeat check — if no Fleet consumer is alive, refuse the call so
    // Claude Code's agent can choose to fall back to AskUserQuestion.
    let status = crate::consumer_heartbeat::consumer_status(heartbeat_window());
    if !status.is_alive() {
        return Ok(tool_error(format!(
            "Fleet consumer not running (status: {status}). Start the Fleet desktop app or `fleet serve`, or use the native AskUserQuestion tool."
        )));
    }

    // Sidechain guard: a subagent shares its parent's CLI process, hence this
    // server child and its session id, so a card it raises is filed under the
    // parent and the terminal button on that card closes the *parent's* task —
    // see `subagent_caller` for the 2026-09-08 case that motivated this. Refuse
    // it and tell the agent to hand its report back to the parent as text.
    let first_question = questions
        .first()
        .map(|q| q.question.as_str())
        .unwrap_or_default();
    if let Some(agent_type) = crate::subagent_caller::detect_ask_caller(&session_id, first_question)
    {
        return Ok(tool_error(format!(
            "{} (detected agent type: `{agent_type}`)",
            crate::subagent_caller::SUBAGENT_ASK_REFUSAL
        )));
    }

    // Sub-task guard: only a task's main conversation talks to the user; a
    // sub-task hands its report and open questions back in its final reply.
    if let Some(parent) = crate::task_roles_guidance::subtask_parent(&session_id) {
        return Ok(tool_error(format!(
            "{} (main conversation: {parent})",
            crate::task_roles_guidance::SUBTASK_ASK_REFUSAL
        )));
    }

    // Re-entry guard: this session already has a question parked and waiting for
    // the user. An agent that got here anyway ignored the stop notice from that
    // one — hand it straight back rather than stacking a second card the user
    // has to dismiss.
    if crate::parked::has_parked_for_session(&session_id) {
        return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
    }

    // One open card per session also while an earlier card stepped aside for a
    // message: it has to be waited on or withdrawn first.
    if let Some(open) = crate::ask_preempt::detached_for_session(&session_id) {
        return Ok(detached_card_refusal(&open));
    }

    // A dropped 「收工」-style option *was* the agent's terminal intent, so fold
    // it into the flag the permanent button actually reads. An explicit
    // `taskComplete: true` still wins over a dropped 「放弃任务」.
    let task_complete = args
        .get("taskComplete")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
        || stripped.implies_complete;

    // Chain-completion gate: a `taskComplete: true` card from a session that is
    // not the first hop of its relay chain gets bounced once, quoting the
    // chain's origin — see `chain_completion_gate` for the 2026-09-18 case.
    // After the sidechain guard, so a subagent's call is refused for being a
    // subagent rather than burning the *parent's* one-per-session nudge.
    if let Some(nudge) = crate::chain_completion_gate::refusal_for(&session_id, task_complete) {
        return Ok(tool_error(nudge));
    }

    let request_id = crate::guard::new_request_id();

    // In-flight guard: `has_parked_for_session` only catches a card that already
    // timed out into the parked store — it does nothing while a card is actively
    // waiting. A double-submitted prompt can briefly put a second `claude`
    // process on this session, each blocking on its own `fleet__ask`, stacking
    // two live cards before either parks. Register ourselves; if another live
    // process already holds an in-flight ask for this session, hand back the stop
    // notice instead of a duplicate card. `_inflight` clears our marker on every
    // normal return (Drop); the park path below SIGINTs us, but then the parked
    // card guards re-entry and a dead-pid marker self-heals.
    if !crate::parked::register_inflight_ask(&session_id, &request_id) {
        return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
    }
    let _inflight = InflightGuard::new(&session_id, &request_id);

    let workspace_name = project_dir_workspace_name();

    // Optional review docs (files, folders, wiki entries, links, artifacts listed in the session's material rail).
    // A malformed array is non-fatal: drop it rather than failing the whole ask.
    let review_docs: Vec<crate::mcp_ipc::ReviewDoc> = args
        .get("reviewDocs")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default();

    let mut req = crate::mcp_ipc::FleetAskRequest {
        id: request_id.clone(),
        session_id,
        workspace_name,
        ai_title: None,
        task: None,
        timestamp: chrono::Utc::now().to_rfc3339(),
        parked: false,
        task_complete,
        questions,
        review_docs,
    };

    // Resolve `file` doc refs against the agent's cwd so the desktop (a separate
    // process) can read them back live when the card renders.
    let project_dir = std::env::var("CLAUDE_PROJECT_DIR").ok();
    crate::mcp_ipc::resolve_review_docs(&mut req, project_dir.as_deref().map(std::path::Path::new));

    // Give every `html` preview the height-reporting script before it is staged
    // anywhere, so the card's sandboxed iframe can size itself to the content
    // instead of clipping it into a fixed-height box. Must precede
    // `ingest_images`, which copies `q.html` verbatim into the served index.html.
    crate::mcp_ipc::normalize_html(&mut req);

    // Copy any referenced images into Fleet's persistent decision-asset store
    // and blank their local paths, so the card can load them through the
    // `fleet-decision://` protocol instead of base64-inlined `html`.
    if let Err(e) = crate::mcp_ipc::ingest_images(&mut req) {
        return Ok(tool_error(format!(
            "Failed to stage fleet__ask images: {e}"
        )));
    }

    if let Err(e) = crate::mcp_ipc::write_request(&req) {
        return Ok(tool_error(format!(
            "Failed to queue fleet__ask request: {e}"
        )));
    }
    on_queued(&request_id);

    await_card(&req, &stripped, params)
}

/// Wait for the boss to resolve `req` and turn the outcome into the tool
/// result. Shared by the first ask and every `wait` on it; the timeout clock
/// starts afresh with each wait.
///
/// The wait steps aside when a message is injected into the turn (see
/// [`crate::ask_preempt`]): the card stays open and detached, nothing is
/// written to the decision history, and the agent is told to handle the
/// message, then `wait` or `withdraw`.
fn await_card(
    req: &crate::mcp_ipc::FleetAskRequest,
    stripped: &StrippedEndOptions,
    params: &Value,
) -> Result<Value, JsonRpcError> {
    let request_id = req.id.as_str();
    // Poll for the response, watching the consumer heartbeat so we exit
    // promptly if the desktop / fleet serve dies mid-flight.
    let timeout = fleet_ask_timeout();
    let liveness = heartbeat_window();
    let poll = std::time::Duration::from_millis(200);
    let started = Instant::now();
    let mut preempt = crate::ask_preempt::Preempter::new(&req.session_id);
    let response = loop {
        if let Some(r) = crate::mcp_ipc::try_read_response(request_id) {
            break Some(r);
        }
        if started.elapsed() > timeout {
            break None;
        }
        if !crate::consumer_heartbeat::consumer_status(liveness).is_alive() {
            crate::mcp_ipc::cleanup(request_id);
            persist_fleet_ask_history(
                req,
                crate::decision_history::FleetAskOutcome::HeartbeatLost,
                std::collections::BTreeMap::new(),
            );
            return Ok(tool_error(
                "Fleet consumer heartbeat lost while waiting for your answer.".into(),
            ));
        }
        if preempt.poll() {
            let kind = crate::ask_preempt::CardTool::FleetAsk;
            let notice = crate::ask_preempt::detached_notice(kind, request_id);
            crate::ask_preempt::mark_detached(kind, request_id, &req.session_id);
            // An answer that landed before the record existed got no resolved
            // notice; take it here instead of detaching.
            if let Some(r) = crate::mcp_ipc::try_read_response(request_id) {
                crate::ask_preempt::clear_detached(request_id);
                break Some(r);
            }
            return Ok(json!({
                "content": [{ "type": "text", "text": notice }],
                "isError": false,
            }));
        }
        std::thread::sleep(poll);
    };

    crate::mcp_ipc::cleanup(request_id);

    let Some(resp) = response else {
        persist_fleet_ask_history(
            req,
            crate::decision_history::FleetAskOutcome::Timeout,
            std::collections::BTreeMap::new(),
        );
        // Fleet-owned session: keep the question alive as a parked card and cut
        // this turn short, instead of handing the agent an error it will "route
        // around" by pressing on without an answer. `park_and_stop` SIGINTs the
        // CLI right after this result is recorded, so the stop notice is the
        // last thing the turn reads.
        if crate::parked::park_and_stop(
            request_id,
            crate::parked::ParkedKind::FleetAsk,
            &req.session_id,
            req,
            client_tool_use_id(params),
        ) {
            return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
        }
        return Ok(tool_error(format!(
            "No response from Fleet after {}s.",
            timeout.as_secs()
        )));
    };

    if resp.cancelled {
        persist_fleet_ask_history(
            req,
            crate::decision_history::FleetAskOutcome::for_resolution(true, resp.task_outcome),
            std::collections::BTreeMap::new(),
        );
        return Ok(tool_error(terminal_notice(resp.task_outcome)));
    }

    persist_fleet_ask_history(
        req,
        crate::decision_history::FleetAskOutcome::Answered,
        resp.answers.clone(),
    );

    Ok(answered_result(
        &resp.answers,
        stripped,
        resp.side_question_digest.as_deref(),
        crate::ask_definition::answer_reminder(&req.questions).as_deref(),
    ))
}

/// The tool result for an answered `fleet__ask` card.
///
/// A terminal-option repair note has to live inside `structuredContent`, not
/// only in `content`: when a result carries `structuredContent`, Claude Code
/// 2.1.284 hands the model that JSON and drops every `content` block (probe on
/// 2026-10-20 — a second text block vanished from the transcript's
/// `tool_result`). `structuredContent` itself stays, because the desktop's
/// `DecisionToolCard` and the mobile relay's `tool_result_digest` read the
/// answers out of the JSON-string `toolUseResult` it produces.
///
/// `side_questions` is [`crate::mcp_ipc::FleetAskResponse::side_question_digest`]:
/// it rides beside the answers under its own key (and as its own text block),
/// never inside the answers map the readers match options against.
///
/// `definition_reminder` is [`crate::ask_definition::answer_reminder`]; it is
/// merged into the `note` key next to any terminal-option repair note.
fn answered_result(
    answers: &std::collections::BTreeMap<String, String>,
    stripped: &StrippedEndOptions,
    side_questions: Option<&str>,
    definition_reminder: Option<&str>,
) -> Value {
    // Pack answers as JSON so the agent can parse structured form values. For
    // clients that do read `content`, the note rides as a *second* text block,
    // never mixed into the first — agents parse block one as JSON.
    let answers_json = serde_json::to_string(answers).unwrap_or_else(|_| "{}".into());
    let mut content = vec![json!({ "type": "text", "text": answers_json })];
    let mut structured = json!({ "answers": answers });
    let notes: Vec<String> = (!stripped.is_empty())
        .then(|| stripped.note())
        .into_iter()
        .chain(definition_reminder.map(String::from))
        .collect();
    if !notes.is_empty() {
        let note = notes.join("\n\n");
        content.push(json!({ "type": "text", "text": note }));
        structured["note"] = json!(note);
    }
    if let Some(digest) = side_questions.filter(|d| !d.trim().is_empty()) {
        content.push(json!({ "type": "text", "text": digest }));
        structured["sideQuestions"] = json!(digest);
    }
    json!({
        "content": content,
        "structuredContent": structured,
        "isError": false,
    })
}

/// What the agent is told when a card came back with `cancelled: true`.
///
/// v3 split one button into three meanings. A plain dismissal is the pre-v3
/// Cancel; the other two come from the card's always-present terminal button and
/// carry a [`crate::task_outcome::TaskOutcome`]. All three stop the turn, but
/// the agent must not treat "the user declared this finished" the same as "the
/// user swatted the card away" — the first means stop *and stay stopped*, the
/// second leaves the work open.
fn terminal_notice(outcome: Option<crate::task_outcome::TaskOutcome>) -> String {
    match outcome {
        Some(o) => o.terminal_notice().into(),
        None => "User dismissed the fleet__ask Decision Card without answering.".into(),
    }
}

/// Best-effort persistence of a resolved fleet__ask card into the per-session
/// decision history JSONL. Failures only log — the agent's tool response is
/// the authoritative output and must not block on a disk hiccup.
fn persist_fleet_ask_history(
    req: &crate::mcp_ipc::FleetAskRequest,
    outcome: crate::decision_history::FleetAskOutcome,
    answers: std::collections::BTreeMap<String, String>,
) {
    let rec = crate::decision_history::build_fleet_ask_record(
        req,
        outcome,
        answers,
        chrono::Utc::now().to_rfc3339(),
    );
    if let Err(e) = crate::decision_history::append_record(
        &crate::decision_history::DecisionHistoryRecord::FleetAsk(rec),
    ) {
        eprintln!("decision_history append (fleet__ask): {e}");
    }
}

fn handle_a2ui_render_call(params: &Value) -> Result<Value, JsonRpcError> {
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    match args.get("action").and_then(Value::as_str).unwrap_or("render") {
        "render" => run_a2ui_render(params, &args),
        "wait" => handle_a2ui_wait(params, &args),
        "withdraw" => handle_a2ui_withdraw(params, &args),
        other => Err(JsonRpcError {
            code: -32602,
            message: format!("Unknown `action` {other:?}: expected render, wait or withdraw"),
        }),
    }
}

fn run_a2ui_render(params: &Value, args: &Value) -> Result<Value, JsonRpcError> {
    let message_tree = match args.get("messageTree").cloned() {
        Some(t) if t.is_object() => t,
        Some(_) => {
            return Err(JsonRpcError {
                code: -32602,
                message: "`messageTree` must be a JSON object".into(),
            });
        }
        None => {
            return Err(JsonRpcError {
                code: -32602,
                message: "Missing `messageTree` argument".into(),
            });
        }
    };

    // Same handoff guard as fleet__ask, in the same slot (ahead of the
    // heartbeat): a registered relay fires when the turn ends, and a card is
    // exactly what stops the turn from ending.
    let session_id = current_session_id();
    if let Some(refusal) = refuse_if_handoff_pending(&session_id) {
        return Ok(refusal);
    }

    // Heartbeat — same fall-back hint as fleet__ask so the agent can pick
    // AskUserQuestion or a degraded text response when no consumer is up.
    let status = crate::consumer_heartbeat::consumer_status(heartbeat_window());
    if !status.is_alive() {
        return Ok(tool_error(format!(
            "Fleet consumer not running (status: {status}). Start the Fleet desktop app or `fleet serve`, or fall back to fleet__ask / AskUserQuestion."
        )));
    }

    // Same re-entry guard as fleet__ask: one parked question per session.
    if crate::parked::has_parked_for_session(&session_id) {
        return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
    }
    // A card that stepped aside is still open: no second card.
    if let Some(open) = crate::ask_preempt::detached_for_session(&session_id) {
        return Ok(detached_card_refusal(&open));
    }

    let request_id = crate::guard::new_request_id();

    // Same in-flight guard as fleet__ask: a second live process must not stack a
    // concurrent A2UI card on a session that already has one waiting.
    if !crate::parked::register_inflight_ask(&session_id, &request_id) {
        return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
    }
    let _inflight = InflightGuard::new(&session_id, &request_id);

    let workspace_name = project_dir_workspace_name();

    let req = crate::mcp_a2ui_ipc::A2uiRenderRequest {
        id: request_id.clone(),
        session_id,
        workspace_name,
        ai_title: None,
        task: None,
        timestamp: chrono::Utc::now().to_rfc3339(),
        parked: false,
        message_tree,
    };

    if let Err(e) = crate::mcp_a2ui_ipc::write_request(&req) {
        return Ok(tool_error(format!(
            "Failed to queue fleet__render_a2ui request: {e}"
        )));
    }

    await_a2ui(&req, params)
}

/// The request of an A2UI card this session may `wait` on or `withdraw`: its
/// request file still exists and it was raised by the calling session.
fn owned_open_a2ui(args: &Value) -> Result<crate::mcp_a2ui_ipc::A2uiRenderRequest, String> {
    let id = args
        .get("request_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .unwrap_or_default();
    if id.is_empty() {
        return Err("`request_id` is required for action wait / withdraw.".into());
    }
    let session_id = current_session_id();
    match crate::mcp_a2ui_ipc::read_request(id) {
        Some(req) if !session_id.is_empty() && req.session_id == session_id => Ok(req),
        _ => Err(format!(
            "No open card {id} for this session (it may already be answered/delivered or withdrawn)."
        )),
    }
}

/// `fleet__render_a2ui action=wait`: go back to waiting on a card that stepped
/// aside for a message. Returns at once when the boss already acted on it.
fn handle_a2ui_wait(params: &Value, args: &Value) -> Result<Value, JsonRpcError> {
    let req = match owned_open_a2ui(args) {
        Ok(req) => req,
        Err(e) => return Ok(tool_error(e)),
    };
    if !crate::parked::register_inflight_ask(&req.session_id, &req.id) {
        return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
    }
    let _inflight = InflightGuard::new(&req.session_id, &req.id);
    crate::ask_preempt::clear_detached(&req.id);
    await_a2ui(&req, params)
}

/// `fleet__render_a2ui action=withdraw`: take a card the agent no longer needs
/// off the boss's screen. An action that is already in is handed back exactly
/// as `wait` would have returned it (see [`crate::mcp_a2ui_ipc::withdraw`]).
fn handle_a2ui_withdraw(params: &Value, args: &Value) -> Result<Value, JsonRpcError> {
    let req = match owned_open_a2ui(args) {
        Ok(req) => req,
        Err(e) => return Ok(tool_error(e)),
    };
    match crate::mcp_a2ui_ipc::withdraw(&req.id) {
        crate::mcp_a2ui_ipc::WithdrawOutcome::Withdrawn => Ok(json!({
            "content": [{ "type": "text", "text": format!("Card {} withdrawn; it is no longer on the boss's screen.", req.id) }],
            "isError": false,
        })),
        crate::mcp_a2ui_ipc::WithdrawOutcome::Answered(_) => {
            let mut result = handle_a2ui_wait(params, args)?;
            let note = format!(
                "Card {} was not withdrawn: the boss had already resolved it. Act on their response above.",
                req.id
            );
            // Appended, never prepended: agents parse the first block of an
            // answered result as the action JSON.
            if let Some(content) = result.get_mut("content").and_then(Value::as_array_mut) {
                content.push(json!({ "type": "text", "text": note }));
            }
            if let Some(structured) = result.get_mut("structuredContent").and_then(Value::as_object_mut) {
                structured.insert("withdrawRefused".into(), json!(note));
            }
            Ok(result)
        }
        crate::mcp_a2ui_ipc::WithdrawOutcome::Gone => Ok(tool_error(format!(
            "No open card {} for this session (it may already be answered/delivered or withdrawn).",
            req.id
        ))),
    }
}

/// Wait for the boss to act on A2UI card `req` and turn the outcome into the
/// tool result. Shared by the first render and every `wait` on it; the timeout
/// clock starts afresh with each wait. Steps aside for an injected message the
/// same way [`await_card`] does.
fn await_a2ui(
    req: &crate::mcp_a2ui_ipc::A2uiRenderRequest,
    params: &Value,
) -> Result<Value, JsonRpcError> {
    let request_id = req.id.as_str();
    let timeout = fleet_ask_timeout();
    let liveness = heartbeat_window();
    let poll = std::time::Duration::from_millis(200);
    let started = Instant::now();
    let mut preempt = crate::ask_preempt::Preempter::new(&req.session_id);
    let response = loop {
        if let Some(r) = crate::mcp_a2ui_ipc::try_read_response(request_id) {
            break Some(r);
        }
        if started.elapsed() > timeout {
            break None;
        }
        if !crate::consumer_heartbeat::consumer_status(liveness).is_alive() {
            crate::mcp_a2ui_ipc::cleanup(request_id);
            return Ok(tool_error(
                "Fleet consumer heartbeat lost while waiting for your A2UI action.".into(),
            ));
        }
        if preempt.poll() {
            let kind = crate::ask_preempt::CardTool::A2uiRender;
            let notice = crate::ask_preempt::detached_notice(kind, request_id);
            match a2ui_step_aside(req, notice) {
                Ok(stepped_aside) => return Ok(stepped_aside),
                Err(r) => break Some(r),
            }
        }
        std::thread::sleep(poll);
    };

    crate::mcp_a2ui_ipc::cleanup(request_id);

    let Some(resp) = response else {
        if crate::parked::park_and_stop(
            request_id,
            crate::parked::ParkedKind::A2uiRender,
            &req.session_id,
            req,
            client_tool_use_id(params),
        ) {
            return Ok(tool_error(crate::parked::STOP_NOTICE.to_string()));
        }
        return Ok(tool_error(format!(
            "No A2UI action from Fleet after {}s.",
            timeout.as_secs()
        )));
    };
    Ok(a2ui_action_result(&resp))
}

/// Detach `req` and return the step-aside result carrying `notice`, or
/// `Err(response)` when a response landed before the detached record existed:
/// it got no resolved notice, so the caller takes it instead of detaching.
fn a2ui_step_aside(
    req: &crate::mcp_a2ui_ipc::A2uiRenderRequest,
    notice: String,
) -> Result<Value, crate::mcp_a2ui_ipc::A2uiRenderResponse> {
    let kind = crate::ask_preempt::CardTool::A2uiRender;
    crate::ask_preempt::mark_detached(kind, &req.id, &req.session_id);
    if let Some(r) = crate::mcp_a2ui_ipc::try_read_response(&req.id) {
        crate::ask_preempt::clear_detached(&req.id);
        return Err(r);
    }
    Ok(json!({
        "content": [{ "type": "text", "text": notice }],
        "isError": false,
    }))
}

/// The tool result for a resolved A2UI card.
fn a2ui_action_result(resp: &crate::mcp_a2ui_ipc::A2uiRenderResponse) -> Value {
    if resp.cancelled {
        return tool_error("User cancelled the fleet__render_a2ui Decision Card.".into());
    }
    let payload = json!({
        "actionName": resp.action_name,
        "actionContext": resp.action_context,
    });
    let text = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
    json!({
        "content": [{
            "type": "text",
            "text": text,
        }],
        "structuredContent": payload,
        "isError": false,
    })
}

fn tool_error(message: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": message }],
        "isError": true,
    })
}

/// Handle `fleet__permission_prompt` — Claude Code's `--permission-prompt-tool`
/// bridge for headless sessions.
///
/// Unlike the other tools, EVERY exit path must return a *valid contract
/// payload* (`{"behavior":"allow"|"deny",...}`) as plain text content, never
/// `tool_error`: the caller is Claude Code's permission machinery, and a
/// malformed result would surface as an opaque tool failure instead of a
/// clean denial the agent can read and route around. Verified empirically on
/// CLI 2.1.181: `{"behavior":"allow","updatedInput":{...}}` executes the
/// tool, `{"behavior":"deny","message":"..."}` blocks it with the message.
fn handle_permission_prompt_call(params: &Value) -> Result<Value, JsonRpcError> {
    let args = params.get("arguments").cloned().unwrap_or(Value::Null);
    let Some(tool_name) = args.get("tool_name").and_then(|v| v.as_str()) else {
        return Err(JsonRpcError {
            code: -32602,
            message: "Missing `tool_name` argument".into(),
        });
    };
    let tool_input = args.get("input").cloned().unwrap_or(json!({}));
    let tool_use_id = args
        .get("tool_use_id")
        .and_then(|v| v.as_str())
        .map(str::to_string);

    // Shell commands are audited by `fleet guard`, which only asks the user
    // when they opted into `guard_confirm`. Claude Code still raises its own
    // hard safety checks that `Bash(*)` cannot satisfy (e.g. `cd` compounded
    // with a write or redirect), and those land here. With confirmation off
    // the user has said shell commands need no approval, so allow them
    // instead of raising a card the guard setting promised not to show.
    if is_guarded_shell_tool(tool_name) && !crate::decision_panel_config::load().guard_confirm {
        return Ok(permission_allow(tool_input));
    }

    // The user answered an earlier card for this exact tool with "always
    // allow". Checked before the consumer liveness test on purpose: a
    // standing grant needs nobody to approve it, so it holds even while the
    // desktop is closed.
    if crate::permission_grants::is_granted(tool_name) {
        return Ok(permission_allow(tool_input));
    }

    // No live Fleet consumer → nobody can approve. Deny with a reason the
    // agent can act on (there is no native UI to fall back to in headless
    // `-p` mode, so a fast deny beats a doomed 600s wait).
    let status = crate::consumer_heartbeat::consumer_status(heartbeat_window());
    if !status.is_alive() {
        return Ok(permission_deny(format!(
            "Fleet is not running to approve this action (consumer status: {status}); denied by default."
        )));
    }

    let request_id = crate::guard::new_request_id();
    let req = crate::permission_prompt_ipc::PermissionPromptRequest {
        id: request_id.clone(),
        session_id: current_session_id(),
        workspace_name: project_dir_workspace_name(),
        ai_title: None,
        task: None,
        timestamp: chrono::Utc::now().to_rfc3339(),
        tool_name: tool_name.to_string(),
        tool_input: tool_input.clone(),
        tool_use_id,
    };

    if let Err(e) = crate::permission_prompt_ipc::write_request(&req) {
        return Ok(permission_deny(format!(
            "Fleet could not queue the permission request ({e}); denied by default."
        )));
    }

    let timeout = fleet_ask_timeout();
    let liveness = heartbeat_window();
    let poll = std::time::Duration::from_millis(200);
    let started = Instant::now();
    let response = loop {
        if let Some(r) = crate::permission_prompt_ipc::try_read_response(&request_id) {
            break Some(r);
        }
        // Parallel calls raise their cards together. An "always allow" on one
        // of them may cover this one too (a server-wide grant, or the same tool
        // twice), so withdraw the card instead of asking again.
        if crate::permission_grants::is_granted(tool_name) {
            crate::permission_prompt_ipc::cleanup(&request_id);
            return Ok(permission_allow(tool_input));
        }
        if started.elapsed() > timeout {
            break None;
        }
        if !crate::consumer_heartbeat::consumer_status(liveness).is_alive() {
            crate::permission_prompt_ipc::cleanup(&request_id);
            return Ok(permission_deny(
                "Fleet went away while waiting for permission approval; denied by default.".into(),
            ));
        }
        std::thread::sleep(poll);
    };

    crate::permission_prompt_ipc::cleanup(&request_id);

    let Some(resp) = response else {
        return Ok(permission_deny(format!(
            "No permission decision from the user after {}s; denied by default.",
            timeout.as_secs()
        )));
    };

    match resp.decision {
        crate::permission_prompt_ipc::PermissionPromptDecision::Allow => {
            Ok(permission_allow(tool_input))
        }
        crate::permission_prompt_ipc::PermissionPromptDecision::AlwaysAllow => {
            // Persisting is best-effort: a failed write must not turn the
            // user's "allow" into a deny. Shell tools are refused by
            // `add` and simply get this one call allowed.
            if crate::permission_grants::is_grantable(tool_name) {
                let saved = if resp.always_allow_server {
                    crate::permission_grants::add_server(tool_name)
                } else {
                    crate::permission_grants::add(tool_name)
                };
                if let Err(e) = saved {
                    crate::log_debug(&format!(
                        "[permission_prompt] could not persist always-allow for {tool_name}: {e}"
                    ));
                }
            }
            Ok(permission_allow(tool_input))
        }
        crate::permission_prompt_ipc::PermissionPromptDecision::Deny => {
            let msg = resp
                .reason
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|r| format!("Denied by user via Fleet Decision Panel: {r}"))
                .unwrap_or_else(|| "Denied by user via Fleet Decision Panel.".to_string());
            Ok(permission_deny(msg))
        }
    }
}

/// The shell tools `fleet guard` audits — the same pair its hook matcher
/// names (`Bash|PowerShell`).
fn is_guarded_shell_tool(tool_name: &str) -> bool {
    matches!(tool_name, "Bash" | "PowerShell")
}

/// Build a `--permission-prompt-tool` allow payload that runs the tool with
/// its input unchanged.
fn permission_allow(tool_input: Value) -> Value {
    let payload = json!({ "behavior": "allow", "updatedInput": tool_input });
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into()),
        }],
        "isError": false,
    })
}

/// Build a `--permission-prompt-tool` deny payload. The `behavior`/`message`
/// text contract is what Claude Code parses; `isError` stays false because
/// the tool itself succeeded — the *permission* was denied.
fn permission_deny(message: String) -> Value {
    let payload = json!({ "behavior": "deny", "message": message });
    json!({
        "content": [{
            "type": "text",
            "text": serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into()),
        }],
        "isError": false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call(line: &str) -> Option<Value> {
        let raw = handle_line(line)?;
        serde_json::from_str(&raw).ok()
    }

    #[test]
    fn only_user_and_job_waits_leave_the_ordered_loop() {
        let call = |name: &str, args: Value| {
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call",
                   "params":{"name":name,"arguments":args}})
            .to_string()
        };
        assert!(is_blocking_call(&call("fleet__ask", json!({}))));
        assert!(is_blocking_call(&call("fleet__job", json!({"action":"wait"}))));
        assert!(!is_blocking_call(&call("fleet__job", json!({"action":"run"}))));
        assert!(!is_blocking_call(&call("fleet__notes", json!({"action":"read"}))));
        assert!(!is_blocking_call(
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}).to_string()
        ));
    }

    /// The `_meta` shape Claude Code 2.1.284 sends on every `tools/call`
    /// (captured from a probe server on 2026-10-20).
    #[test]
    fn reads_progress_token_and_tool_use_id_from_call_meta() {
        let line = r#"{"method":"tools/call","params":{"name":"ping","arguments":{},"_meta":{"claudecode/toolUseId":"toolu_01UHD","progressToken":2}},"jsonrpc":"2.0","id":2}"#;
        assert_eq!(progress_token(line), Some(json!(2)));
        let v: Value = serde_json::from_str(line).unwrap();
        assert_eq!(client_tool_use_id(&v["params"]), Some("toolu_01UHD"));

        let bare = r#"{"method":"tools/call","params":{"name":"ping","arguments":{}},"jsonrpc":"2.0","id":3}"#;
        assert_eq!(progress_token(bare), None);
        let v: Value = serde_json::from_str(bare).unwrap();
        assert_eq!(client_tool_use_id(&v["params"]), None);
    }

    #[test]
    fn keepalive_reports_rising_progress_and_stops_when_dropped() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::<Value>::new()));
        let sink = seen.clone();
        let keepalive = ProgressKeepalive::start_with(
            std::time::Duration::from_millis(20),
            json!("tok"),
            move |line| sink.lock().unwrap().push(serde_json::from_str(line).unwrap()),
        );
        std::thread::sleep(std::time::Duration::from_millis(130));
        drop(keepalive);
        let after_drop = seen.lock().unwrap().len();
        std::thread::sleep(std::time::Duration::from_millis(80));

        let seen = seen.lock().unwrap();
        assert_eq!(seen.len(), after_drop, "no progress may follow the drop");
        assert!(seen.len() >= 2, "expected several ticks, got {}", seen.len());
        for (i, n) in seen.iter().enumerate() {
            assert_eq!(n["method"], "notifications/progress");
            assert_eq!(n["params"]["progressToken"], "tok");
            assert_eq!(n["params"]["progress"], json!(i as u64 + 1));
            assert!(n.get("id").is_none(), "a notification carries no id");
        }
    }

    #[test]
    fn project_dir_workspace_name_collapses_worktree_to_repo() {
        // A worktree CLAUDE_PROJECT_DIR must chip the decision/permission card
        // with the repo name, not the task-id leaf — same contract as the
        // session list. Buggy behaviour took only PathBuf::file_name().
        assert_eq!(
            workspace_name_from_project_dir(Some("/Users/x/claude-fleet/.worktrees/some-plan")),
            "claude-fleet"
        );
        // Non-worktree path still yields its basename; unset stays empty.
        assert_eq!(
            workspace_name_from_project_dir(Some("/Users/x/claude-fleet")),
            "claude-fleet"
        );
        assert_eq!(workspace_name_from_project_dir(None), "");
    }

    #[test]
    fn initialize_returns_protocol_version() {
        let resp = call(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .expect("response");
        assert_eq!(resp["jsonrpc"], "2.0");
        assert_eq!(resp["id"], 1);
        assert_eq!(resp["result"]["protocolVersion"], PROTOCOL_VERSION);
        assert_eq!(resp["result"]["serverInfo"]["name"], SERVER_NAME);
    }

    /// Exactly the tools in `ALWAYS_LOAD_TOOL_NAMES` carry
    /// `_meta["anthropic/alwaysLoad"] = true`; every other tool stays deferred.
    /// Every listed name must actually be advertised, or the list has drifted.
    #[test]
    fn only_the_always_load_tools_opt_out_of_deferral() {
        let result = tools_list_result(true, false);
        let tools = result["tools"].as_array().unwrap();
        for name in ALWAYS_LOAD_TOOL_NAMES {
            assert!(
                tools.iter().any(|t| t["name"] == name),
                "{name} is in ALWAYS_LOAD_TOOL_NAMES but not advertised"
            );
        }
        for t in tools {
            let name = t["name"].as_str().unwrap();
            let flagged = t.pointer("/_meta/anthropic~1alwaysLoad") == Some(&json!(true));
            assert_eq!(
                flagged,
                ALWAYS_LOAD_TOOL_NAMES.contains(&name),
                "{name}: alwaysLoad flag does not match the list"
            );
        }
    }

    #[test]
    fn image_tool_is_advertised_to_non_fleet_sessions_too() {
        // Unlike the control tools, fleet__image has no `fleet` CLI twin, so
        // gating it would leave a hand-launched session unable to make an image
        // at all. It must show up on both sides of the gate.
        for fleet_owned in [false, true] {
            let result = tools_list_result(fleet_owned, false);
            let names: Vec<&str> = result["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            assert!(
                names.contains(&"fleet__image"),
                "fleet_owned={fleet_owned} must still see fleet__image"
            );
        }
    }

    #[test]
    fn a_harness_with_its_own_image_gen_is_not_offered_ours() {
        // Codex ships the bundled `imagegen` skill over a built-in image_gen
        // tool. Advertising fleet__image beside it means two tools for one job.
        for fleet_owned in [false, true] {
            let result = tools_list_result(fleet_owned, true);
            let names: Vec<&str> = result["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            assert!(
                !names.contains(&"fleet__image"),
                "fleet_owned={fleet_owned} must not be offered fleet__image"
            );
            assert!(
                !names.contains(&"fleet__image_edit"),
                "fleet_owned={fleet_owned} must not be offered fleet__image_edit"
            );
            // The UI tools have no native equivalent anywhere and must stay.
            assert!(names.contains(&"fleet__ask"), "fleet__ask must survive");
            assert!(
                names.contains(&"fleet__set_session_title"),
                "fleet__set_session_title must survive"
            );
        }
    }

    #[test]
    fn the_real_codex_handshake_is_recognised() {
        // Captured 2026-09-20 from codex-cli 0.153.4 by pointing a probe MCP
        // server at an isolated CODEX_HOME. Verbatim, so a rename upstream
        // shows up here rather than as a silently duplicated tool.
        let params = json!({
            "protocolVersion": "2025-06-18",
            "capabilities": { "elicitation": { "form": {}, "url": {} } },
            "clientInfo": {
                "name": "codex-mcp-client",
                "title": "Codex",
                "version": "0.153.4"
            }
        });
        let name = params["clientInfo"]["name"].as_str().unwrap();
        assert!(client_name_has_native_image_gen(name));
    }

    #[test]
    fn other_harnesses_keep_the_image_tools() {
        // Anything that is not Codex has no native equivalent. The failure
        // direction matters: an unknown client must keep the tools, never lose
        // them.
        for name in ["claude-code", "claude", "dsh", "some-new-harness", ""] {
            assert!(
                !client_name_has_native_image_gen(name),
                "{name} must keep fleet__image"
            );
        }
        for name in ["codex-mcp-client", "Codex-MCP-Client", "codex"] {
            assert!(
                client_name_has_native_image_gen(name),
                "{name} must be recognised as Codex"
            );
        }
    }

    #[test]
    fn image_tool_schema_requires_only_a_description() {
        let def = image_tool_def();
        let schema = &def["inputSchema"];
        assert_eq!(
            schema["required"].as_array().unwrap(),
            &vec![json!("description")],
            "model and workspace_path must stay optional"
        );
        for optional in [
            "model",
            "quality",
            "size",
            "background",
            "output_format",
            "n",
            "workspace_path",
        ] {
            assert!(
                schema["properties"][optional].is_object(),
                "{optional} must be declared"
            );
        }
        // The hard constraints are the agent's only guard against
        // silently-rejected sizes and bogus transparency asks. They live on the
        // properties that own them rather than buried in the tool blurb.
        let size = schema["properties"]["size"]["description"]
            .as_str()
            .unwrap();
        assert!(size.contains("16px"), "size must state the granularity");
        assert!(size.contains("3840"), "size must state the edge ceiling");
        let background = schema["properties"]["background"]["description"]
            .as_str()
            .unwrap();
        assert!(
            background.contains("png"),
            "background must state the alpha-format requirement"
        );
        // Both 2.5 tiers must be offerable, or the whole point of the native
        // path is lost.
        let models = schema["properties"]["model"]["enum"].as_array().unwrap();
        for model in [
            crate::image_api::MODEL_FLARE,
            crate::image_api::MODEL_SUNBURST,
        ] {
            assert!(
                models.iter().any(|m| m.as_str() == Some(model)),
                "{model} must be offerable"
            );
        }
        let quality = schema["properties"]["quality"]["enum"].as_array().unwrap();
        for tier in ["xhigh", "max"] {
            assert!(
                quality.iter().any(|q| q.as_str() == Some(tier)),
                "{tier} must be offerable"
            );
        }
    }

    #[test]
    fn edit_tool_is_advertised_alongside_the_generator() {
        for fleet_owned in [false, true] {
            let result = tools_list_result(fleet_owned, false);
            let names: Vec<&str> = result["tools"]
                .as_array()
                .unwrap()
                .iter()
                .map(|t| t["name"].as_str().unwrap())
                .collect();
            assert!(
                names.contains(&"fleet__image_edit"),
                "fleet_owned={fleet_owned} must see the edit tool too"
            );
        }
    }

    #[test]
    fn edit_tool_schema_requires_thread_and_instruction() {
        let def = image_edit_tool_def();
        let schema = &def["inputSchema"];
        let required: Vec<&str> = schema["required"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert_eq!(required, vec!["thread_id", "instruction"]);
        // Without the thread_id the whole iterate story collapses back into
        // regenerating from scratch, so the description must point at it.
        let desc = def["description"].as_str().unwrap();
        assert!(desc.contains("thread_id"), "must name the handle: {desc}");
    }

    #[test]
    fn both_image_tools_share_the_optional_properties() {
        // Drift here means one tool silently loses reference images or the
        // routing-model override.
        for def in [image_tool_def(), image_edit_tool_def()] {
            let props = &def["inputSchema"]["properties"];
            for shared in ["images", "model", "workspace_path"] {
                assert!(
                    props[shared].is_object(),
                    "{} must declare {shared}",
                    def["name"]
                );
            }
            assert_eq!(props["images"]["type"], "array");
        }
    }

    #[test]
    fn generator_points_at_the_edit_tool() {
        // An agent that doesn't know the follow-up path exists will regenerate
        // from scratch and lose the previous image from context.
        let desc = image_tool_def()["description"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(desc.contains("fleet__image_edit"), "{desc}");
        assert!(desc.contains("thread_id"), "{desc}");
    }

    #[test]
    fn image_edit_call_rejects_blank_required_args() {
        for args in [
            json!({ "arguments": { "thread_id": "  ", "instruction": "bluer" } }),
            json!({ "arguments": { "thread_id": "abc", "instruction": "   " } }),
        ] {
            let err = handle_image_edit_call(&args).expect_err("must be a protocol error");
            assert_eq!(err.code, -32602);
        }
    }

    #[test]
    fn rendered_result_leads_with_the_thread_id_and_lists_the_timeline() {
        let result = crate::codex_image::GenerateImageResult {
            thread_id: "01a06fc8".into(),
            images: vec![crate::codex_image::GeneratedImage {
                path: "/d/a.png".into(),
                bytes: 42,
            }],
            agent_message: "saved it".into(),
            timeline: vec![crate::codex_image::TurnEvent {
                kind: "command".into(),
                text: "sips -z 1024 1024 a.png".into(),
            }],
        };
        let text = render_image_result(&result)["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string();
        assert!(text.starts_with("thread_id: 01a06fc8"), "{text}");
        assert!(
            text.contains("fleet__image_edit"),
            "must name the follow-up: {text}"
        );
        assert!(text.contains("/d/a.png (42 bytes)"), "{text}");
        assert!(text.contains("[command] sips -z 1024 1024 a.png"), "{text}");
        assert!(text.contains("saved it"), "{text}");
    }

    #[test]
    fn thumbnails_are_mcp_image_content_blocks() {
        // Claude Code validates tool results against the MCP schema; a
        // Messages-API-style `source` object fails it and drops the result.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("1.png");
        let img = image::RgbImage::from_pixel(8, 8, image::Rgb([255, 0, 0]));
        img.save(&path).unwrap();
        let result = crate::codex_image::GenerateImageResult {
            thread_id: "img-x".into(),
            images: vec![crate::codex_image::GeneratedImage {
                path: path.to_string_lossy().into_owned(),
                bytes: 1,
            }],
            agent_message: String::new(),
            timeline: vec![],
        };
        let rendered = render_image_result(&result);
        let block = &rendered["content"][1];
        assert_eq!(block["type"], "image");
        assert!(block["data"].as_str().is_some_and(|d| !d.is_empty()));
        assert!(block["mimeType"].as_str().is_some_and(|m| m.starts_with("image/")));
        assert!(block.get("source").is_none(), "{block}");
    }

    #[test]
    fn image_call_rejects_blank_description() {
        let err = handle_image_call(&json!({ "arguments": { "description": "   " } }))
            .expect_err("blank description must be a protocol error");
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn image_tool_schema_declares_optional_backend_enum() {
        let def = image_tool_def();
        let backend = &def["inputSchema"]["properties"]["backend"];
        assert_eq!(backend["type"], "string");
        assert_eq!(backend["enum"], json!(["auto", "openai", "agy"]));
        let required = def["inputSchema"]["required"].as_array().unwrap();
        assert!(!required.contains(&json!("backend")));
    }

    #[test]
    fn image_call_rejects_invalid_backend_value() {
        let err = handle_image_call(&json!({
            "arguments": { "description": "a cat", "backend": "midjourney" }
        }))
        .expect_err("unknown backend must be a protocol error");
        assert_eq!(err.code, -32602);
    }

    #[test]
    fn resolve_image_backend_honors_explicit_auto_fallback_and_incognito_rules() {
        // Explicit `agy`
        assert_eq!(
            resolve_image_backend(ImageBackendChoice::Agy, None, None, false, true, true),
            Ok(ResolvedImageBackend::Agy)
        );
        // Explicit `agy` in incognito returns an explicit error.
        let err = resolve_image_backend(ImageBackendChoice::Agy, None, None, true, false, true)
            .unwrap_err();
        assert!(err.contains("incognito"), "{err}");

        // Explicit `openai` never falls back to `agy`, even with FLEET_IMAGE_BACKEND=agy.
        assert_eq!(
            resolve_image_backend(
                ImageBackendChoice::OpenAi,
                Some("agy"),
                None,
                false,
                false,
                true
            ),
            Ok(ResolvedImageBackend::ImageApi)
        );
        assert_eq!(
            resolve_image_backend(
                ImageBackendChoice::OpenAi,
                Some("codex"),
                None,
                false,
                false,
                true
            ),
            Ok(ResolvedImageBackend::Codex)
        );

        // `auto` + FLEET_IMAGE_BACKEND=agy
        assert_eq!(
            resolve_image_backend(
                ImageBackendChoice::Auto,
                Some("agy"),
                None,
                false,
                true,
                true
            ),
            Ok(ResolvedImageBackend::Agy)
        );
        // `auto` + FLEET_IMAGE_BACKEND=agy in incognito never routes to `agy`.
        assert_eq!(
            resolve_image_backend(
                ImageBackendChoice::Auto,
                Some("agy"),
                None,
                true,
                false,
                true
            ),
            Ok(ResolvedImageBackend::ImageApi)
        );

        // `auto` prefers OpenAI when auth exists.
        assert_eq!(
            resolve_image_backend(ImageBackendChoice::Auto, None, None, false, true, true),
            Ok(ResolvedImageBackend::ImageApi)
        );
        // `auto` falls back to `agy` when no OpenAI auth and `agy` binary exists.
        assert_eq!(
            resolve_image_backend(ImageBackendChoice::Auto, None, None, false, false, true),
            Ok(ResolvedImageBackend::Agy)
        );
        // `auto` never falls back to `agy` in incognito mode.
        assert_eq!(
            resolve_image_backend(ImageBackendChoice::Auto, None, None, true, false, true),
            Ok(ResolvedImageBackend::ImageApi)
        );
        // `auto` stays on Codex when a routing model or FLEET_IMAGE_BACKEND=codex is requested.
        assert_eq!(
            resolve_image_backend(
                ImageBackendChoice::Auto,
                None,
                Some("gpt-5.6-luna"),
                false,
                false,
                true
            ),
            Ok(ResolvedImageBackend::Codex)
        );
        // `auto` without OpenAI auth and without `agy` stays on ImageApi so its auth error surfaces.
        assert_eq!(
            resolve_image_backend(ImageBackendChoice::Auto, None, None, false, false, false),
            Ok(ResolvedImageBackend::ImageApi)
        );
    }

    /// v3 splits `cancelled` into three meanings. The agent must be able to
    /// tell "the user declared this finished" from "the user swatted the card
    /// away" — the first means stop and stay stopped, the second leaves the
    /// work open.
    #[test]
    fn terminal_notice_differentiates_the_three_cancels() {
        let finished = terminal_notice(Some(crate::task_outcome::TaskOutcome::Completed));
        let abandoned = terminal_notice(Some(crate::task_outcome::TaskOutcome::Abandoned));
        let dismissed = terminal_notice(None);

        assert!(finished.contains("TASK FINISHED"));
        assert!(abandoned.contains("TASK ABANDONED"));
        assert!(
            !dismissed.contains("TASK FINISHED") && !dismissed.contains("TASK ABANDONED"),
            "a plain dismissal is not a verdict on the task"
        );
        assert_ne!(finished, abandoned);
        // Both terminal notices must tell the agent to stop rather than press on.
        for notice in [&finished, &abandoned] {
            assert!(notice.contains("Stop"), "notice must say to stop: {notice}");
        }
    }

    #[test]
    fn incognito_tool_list_keeps_cards_title_and_three_control_tools() {
        let list = super::incognito_tools(tools_list_result(true, false));
        let names: Vec<&str> = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for kept in ["fleet__ask", "fleet__set_session_title", "fleet__job", "fleet__watch", "fleet__spawn"] {
            assert!(names.contains(&kept), "{kept} missing from {names:?}");
        }
        let spawn = list["tools"]
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "fleet__spawn")
            .unwrap();
        let props = &spawn["inputSchema"]["properties"];
        assert!(props.get("prompt").is_some() && props.get("step").is_none() && props.get("plan").is_none());
        for gone in ["fleet__plan", "fleet__history", "fleet__inspect", "fleet__notes", "fleet__wiki", "fleet__handoff", "fleet__task"] {
            assert!(!names.contains(&gone), "{gone} leaked into {names:?}");
        }
    }

    fn advertises_control_tools(fleet_owned: bool) -> bool {
        let result = tools_list_result(fleet_owned, false);
        let names: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        crate::mcp_control::CONTROL_TOOL_NAMES
            .iter()
            .all(|n| names.contains(n))
    }

    #[test]
    fn unresolved_launch_token_lists_control_tools() {
        // New codex session: tools/list runs before `thread.started`, so the id
        // does not resolve yet, but Fleet's live launch token is present.
        let owned = listing_is_fleet_owned(false, Some("tok-new"), |t| t == "tok-new");
        assert!(owned);
        assert!(advertises_control_tools(owned), "fleet__task etc. must be listed");
    }

    #[test]
    fn no_token_and_no_id_hides_control_tools() {
        let owned = listing_is_fleet_owned(false, None, |_| true);
        assert!(!owned);
        assert!(!advertises_control_tools(owned));
    }

    #[test]
    fn stale_launch_token_hides_control_tools() {
        // A token whose launch is over (or that Fleet never minted) is not enough.
        assert!(!listing_is_fleet_owned(false, Some("tok-old"), |_| false));
        assert!(listing_is_fleet_owned(true, None, |_| false));
    }

    #[test]
    fn unknown_args_flags_undeclared_keys_on_strict_schemas() {
        let tools = tools_list_result(true, false);
        // Declared keys pass, including the model/effort knobs on fleet__loop.
        assert_eq!(
            unknown_args(
                &tools,
                "fleet__loop",
                &json!({"action": "update", "id": "x", "model": "claude-opus-5-5", "effort": "high"})
            ),
            None
        );
        let (unknown, accepted) = unknown_args(
            &tools,
            "fleet__loop",
            &json!({"action": "update", "id": "x", "modle": "claude-opus-5-5"}),
        )
        .expect("a misspelled key must be flagged");
        assert_eq!(unknown, vec!["modle".to_string()]);
        assert!(accepted.contains(&"model".to_string()));
        // Unknown tool or non-object args: nothing to say.
        assert_eq!(unknown_args(&tools, "fleet__nope", &json!({"a": 1})), None);
        assert_eq!(unknown_args(&tools, "fleet__loop", &Value::Null), None);
    }

    #[test]
    fn refuse_unknown_args_returns_a_tool_error() {
        let v = refuse_unknown_args("fleet__schedule", &json!({"action": "list", "harness": "codex"}))
            .expect("refused");
        assert_eq!(v["isError"], json!(true));
        assert!(v.to_string().contains("harness"));
        assert!(refuse_unknown_args("fleet__schedule", &json!({"action": "list"})).is_none());
    }

    #[test]
    fn tools_list_returns_all_tools() {
        // Non-Fleet session: only the always-on tools (four UI + the two image tools),
        // regardless of ambient env (the JSON-RPC path gates on
        // `session_is_fleet_owned`, but the pure builder lets us assert
        // deterministically).
        let result = tools_list_result(false, false);
        let tools = result["tools"].as_array().expect("tools array");
        assert_eq!(
            tools.len(),
            ALWAYS_ON_TOOL_NAMES.len(),
            "non-Fleet session sees only the always-on tools"
        );
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"fleet__ask"));
        assert!(names.contains(&"fleet__render_a2ui"));
        assert!(names.contains(&"fleet__permission_prompt"));
        let pp = tools
            .iter()
            .find(|t| t["name"] == "fleet__permission_prompt")
            .unwrap();
        // Claude Code sends snake_case arguments — the schema must advertise
        // the exact field names observed on the wire (CLI 2.1.181).
        assert!(pp["inputSchema"]["properties"].get("tool_name").is_some());
        assert!(pp["inputSchema"]["properties"].get("input").is_some());
        let ask = tools.iter().find(|t| t["name"] == "fleet__ask").unwrap();
        let schema = &ask["inputSchema"]["properties"]["questions"]["items"]["properties"];
        assert!(
            schema.get("html").is_some(),
            "html field present in fleet__ask schema"
        );
        assert!(
            schema.get("formFields").is_some(),
            "formFields field present in fleet__ask schema (camelCase)"
        );
        let a2ui = tools
            .iter()
            .find(|t| t["name"] == "fleet__render_a2ui")
            .unwrap();
        assert!(a2ui["inputSchema"]["properties"]["messageTree"].is_object());
        assert!(a2ui["inputSchema"]["properties"]["request_id"].is_object());

        let set_title = tools
            .iter()
            .find(|t| t["name"] == "fleet__set_session_title")
            .expect("session-title tool must be advertised");
        assert_eq!(set_title["inputSchema"]["required"][0], "title");
        assert_eq!(
            set_title["inputSchema"]["properties"]["title"]["type"],
            "string"
        );
    }

    /// The registry and the builder must name the same tools in the same order,
    /// so a new always-on tool cannot be advertised without landing in
    /// `ALWAYS_ON_TOOL_NAMES` — which is what every count assertion reads.
    #[test]
    fn always_on_tool_names_match_the_advertised_list() {
        let result = tools_list_result(false, false);
        let names: Vec<&str> = result["tools"]
            .as_array()
            .expect("tools array")
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        assert_eq!(names, ALWAYS_ON_TOOL_NAMES);
    }

    #[test]
    fn fleet_owned_session_also_sees_the_control_tools() {
        // Conditional registration: a Fleet-owned session gets the always-on
        // tools PLUS every control tool; a non-Fleet session (tested above) does not.
        let result = tools_list_result(true, false);
        let tools = result["tools"].as_array().expect("tools array");
        assert_eq!(
            tools.len(),
            ALWAYS_ON_TOOL_NAMES.len() + crate::mcp_control::CONTROL_TOOL_NAMES.len(),
            "Fleet-owned session sees always-on + control tools"
        );
        let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        for control in crate::mcp_control::CONTROL_TOOL_NAMES {
            assert!(
                names.contains(&control),
                "{control} must be advertised to Fleet sessions"
            );
        }
        // The UI tools remain present alongside them.
        assert!(names.contains(&"fleet__ask"));
    }

    #[test]
    fn subtask_tool_list_drops_only_the_card_tools() {
        let full = tools_list_result(true, false);
        let full_len = full["tools"].as_array().unwrap().len();
        let result = without_card_tools(full);
        let names: Vec<&str> = result["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for card in CARD_TOOL_NAMES {
            assert!(!names.contains(&card), "{card} must be withheld from a sub-task");
        }
        assert_eq!(names.len(), full_len - CARD_TOOL_NAMES.len());
        assert!(names.contains(&"fleet__spawn") && names.contains(&"fleet__set_session_title"));
    }

    #[test]
    fn set_session_title_call_persists_for_current_session() {
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet-mcp-session-title-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let previous_home = std::env::var_os("FLEET_HOME");
        let previous_session = std::env::var_os("CLAUDE_CODE_SESSION_ID");
        unsafe {
            std::env::set_var("FLEET_HOME", &tmp);
            std::env::set_var("CLAUDE_CODE_SESSION_ID", "session-title-test");
        }

        let req = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "fleet__set_session_title",
                "arguments": { "title": "  MCP 自动命名会话  " }
            }
        });
        let resp = call(&req.to_string()).expect("response");
        assert!(
            resp.get("error").is_none(),
            "expected ok envelope, got {resp}"
        );
        assert_eq!(resp["result"]["isError"], false);
        assert_eq!(
            crate::session_title::read("session-title-test").as_deref(),
            Some("MCP 自动命名会话")
        );

        unsafe {
            match previous_home {
                Some(value) => std::env::set_var("FLEET_HOME", value),
                None => std::env::remove_var("FLEET_HOME"),
            }
            match previous_session {
                Some(value) => std::env::set_var("CLAUDE_CODE_SESSION_ID", value),
                None => std::env::remove_var("CLAUDE_CODE_SESSION_ID"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    /// A registered relay fires from the Stop hook, i.e. from the turn ending —
    /// so a card raised afterwards freezes the successor behind a click whose
    /// answer can no longer reach it. Both card tools must refuse.
    #[test]
    fn cards_are_refused_once_a_handoff_is_registered() {
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet-mcp-handoff-card-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        std::fs::create_dir_all(&tmp).unwrap();
        let previous_home = std::env::var_os("FLEET_HOME");
        let previous_session = std::env::var_os("CLAUDE_CODE_SESSION_ID");
        // SAFETY: serialised by `fleet_home_lock` (matches sibling tests).
        unsafe {
            std::env::set_var("FLEET_HOME", &tmp);
            std::env::set_var("CLAUDE_CODE_SESSION_ID", "handoff-card-test");
        }

        crate::handoff::register(
            "handoff-card-test",
            "/tmp/ws",
            None,
            "next stint: finish P3",
            None,
            None,
            None,
            None,
            None,
            None,
            "claude",
        )
        .expect("register handoff");

        let ask = call(
            &json!({
                "jsonrpc": "2.0",
                "id": 30,
                "method": "tools/call",
                "params": {
                    "name": "fleet__ask",
                    "arguments": { "questions": [{
                        "question": "交接已登记。\n---\n还要我做点别的吗？",
                        "header": "收尾",
                        "multiSelect": false,
                        "options": [
                            {"label": "再跑一遍全量测试", "description": "合并前复查"},
                            {"label": "先看 diff", "description": "逐文件过一遍"}
                        ]
                    }] }
                }
            })
            .to_string(),
        )
        .expect("ask response");

        let a2ui = call(
            &json!({
                "jsonrpc": "2.0",
                "id": 31,
                "method": "tools/call",
                "params": {
                    "name": "fleet__render_a2ui",
                    "arguments": { "messageTree": { "surfaceUpdate": {} } }
                }
            })
            .to_string(),
        )
        .expect("a2ui response");

        // SAFETY: restore prior state under the same lock.
        unsafe {
            match previous_home {
                Some(value) => std::env::set_var("FLEET_HOME", value),
                None => std::env::remove_var("FLEET_HOME"),
            }
            match previous_session {
                Some(value) => std::env::set_var("CLAUDE_CODE_SESSION_ID", value),
                None => std::env::remove_var("CLAUDE_CODE_SESSION_ID"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        for (label, resp) in [("fleet__ask", ask), ("fleet__render_a2ui", a2ui)] {
            assert!(
                resp.get("error").is_none(),
                "{label}: expected ok envelope, got {resp}"
            );
            assert_eq!(
                resp["result"]["isError"], true,
                "{label}: must refuse, got {resp}"
            );
            let text = resp["result"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default();
            assert!(
                text.contains("fleet handoff"),
                "{label}: refusal must name the registered relay, got {text}"
            );
            assert!(
                !text.contains("Fleet consumer not running"),
                "{label}: the handoff refusal must win over the heartbeat hint, got {text}"
            );
        }
    }

    #[test]
    fn set_session_title_rejects_blank_title() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "fleet__set_session_title",
                "arguments": { "title": "   " }
            }
        });
        let resp = call(&req.to_string()).expect("response");
        assert_eq!(resp["error"]["code"], -32602);
        assert!(resp["error"]["message"].as_str().unwrap().contains("blank"));
    }

    #[test]
    fn tools_call_without_consumer_returns_structured_error() {
        // Without a live Fleet consumer, tools/call returns isError=true with
        // a textual hint pointing at the native AskUserQuestion fallback.
        // Force an empty FLEET_HOME (no heartbeat file) so the consumer-check
        // resolves to "not alive" regardless of the dev's machine state.
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet-ask-no-consumer-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock`; no other thread is
        // touching FLEET_HOME for the duration of this test.
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 3,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": {
                    "questions": [{
                        "question": "hi",
                        "header": "H",
                        "multiSelect": false,
                        "options": [
                            {"label": "yes", "description": "affirm"},
                            {"label": "no", "description": "deny"}
                        ]
                    }]
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore prior state under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        // JSON-RPC envelope succeeded (no `error` member); the tool itself
        // reports the failure via `isError: true` per MCP spec.
        assert!(
            resp.get("error").is_none(),
            "expected ok envelope, got {resp}"
        );
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Fleet consumer"),
            "expected hint about Fleet consumer, got: {text}"
        );
    }

    #[test]
    fn tools_call_with_missing_questions_field_errors() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 7,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": {}
            }
        });
        let resp = call(&req.to_string()).expect("response");
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn tools_call_with_empty_questions_array_errors() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 8,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": { "questions": [] }
            }
        });
        let resp = call(&req.to_string()).expect("response");
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn tools_call_with_unanswerable_question_errors() {
        // A question with no options, no html and no formFields has no answer
        // surface — the card would render as free-text-only. The native
        // AskUserQuestion tool forbids this (options is required, minItems 2);
        // `fleet__ask` must restore that contract for the non-form/non-html
        // case. Force FLEET_HOME empty so that, absent the guard, the call would
        // otherwise fall through to the (not-alive) consumer check and return an
        // `isError` envelope rather than a JSON-RPC error — proving the guard,
        // not the heartbeat, is what rejects it.
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet-ask-unanswerable-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock`.
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": {
                    "questions": [{
                        "question": "要不要一并清掉?",
                        "header": "清库完成",
                        "multiSelect": false
                    }]
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(resp["error"]["code"], -32602);
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("options") && msg.contains("html") && msg.contains("formFields"),
            "error should name the three answer surfaces, got: {msg}"
        );
    }

    #[test]
    fn end_option_matcher_is_whole_label_only() {
        for label in [
            "收工",
            "收工吧",
            "任务结束",
            "结束任务 (Recommended)",
            "Done",
            "✅ Done!",
            "wrap up",
            "Call it a day",
        ] {
            assert!(is_hand_rolled_end_option(label), "should flag: {label}");
        }
        for label in [
            "跑完测试再结束任务前的合并",
            "Finish the migration script",
            "收工前先把 worktree 清掉",
            "合并回 main",
            "起真 app 验提示音",
            "不用了,先放着",
        ] {
            assert!(
                !is_hand_rolled_end_option(label),
                "must not flag ordinary action: {label}"
            );
        }
    }

    #[test]
    fn misplaced_top_level_images_are_hoisted_into_referencing_question() {
        // The 2026-10-28 shape: top-level `images` as a JSON-encoded string.
        let mut args = json!({
            "questions": [
                { "question": "a", "header": "a", "multiSelect": false, "html": "<p>no image</p>" },
                { "question": "b", "header": "b", "multiSelect": false,
                  "html": "<img src=\"beach.png\">", "images": "[{\"name\":\"x.png\",\"path\":\"/x\"}]" }
            ],
            "images": "[{\"name\": \"beach.png\", \"path\": \"/tmp/beach.png\"}]"
        });
        hoist_misplaced_images(&mut args);
        assert!(args.get("images").is_none());
        let qs: Vec<crate::mcp_ipc::FleetAskQuestion> =
            serde_json::from_value(args["questions"].clone()).unwrap();
        assert!(qs[0].images.is_empty());
        let names: Vec<_> = qs[1].images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["x.png", "beach.png"]);
    }

    #[test]
    fn well_formed_question_images_survive_hoisting() {
        // The normal shape: `images` already an array inside the question.
        // dfd7feb9 dropped it on every card from 2026-10-28 on.
        let mut args = json!({
            "questions": [
                { "question": "a", "header": "a", "multiSelect": false,
                  "images": [{ "name": "a.jpg", "path": "a.jpg", "caption": "c" }] }
            ]
        });
        hoist_misplaced_images(&mut args);
        let qs: Vec<crate::mcp_ipc::FleetAskQuestion> =
            serde_json::from_value(args["questions"].clone()).unwrap();
        let names: Vec<_> = qs[0].images.iter().map(|i| i.name.as_str()).collect();
        assert_eq!(names, vec!["a.jpg"]);
    }

    #[test]
    fn unresolved_image_refs_flags_missing_and_ignores_urls() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("ok.png");
        std::fs::write(&real, b"png").unwrap();
        let q = crate::mcp_ipc::FleetAskQuestion {
            question: "q".into(),
            header: "h".into(),
            multi_select: false,
            options: Vec::new(),
            html: Some(
                "<img src=\"ok.png\"><IMG class=x src='gone.png'><img src=\"nofile.png\">\
                 <img src=\"https://e.com/a.png\"><img src=\"data:image/png;base64,AA\">"
                    .into(),
            ),
            form_fields: Vec::new(),
            images: vec![
                crate::mcp_ipc::FleetAskImage {
                    name: "ok.png".into(),
                    path: real.to_string_lossy().into(),
                    caption: None,
                },
                crate::mcp_ipc::FleetAskImage {
                    name: "nofile.png".into(),
                    path: dir.path().join("nofile.png").to_string_lossy().into(),
                    caption: None,
                },
            ],
        };
        assert_eq!(unresolved_image_refs(&q), vec!["gone.png", "nofile.png"]);
    }

    #[test]
    fn end_option_strip_repairs_payload_and_derives_task_complete() {
        // The repair, at the unit the handler calls: the terminal option goes,
        // the real one stays, and the dropped label decides `taskComplete`.
        let mk = |labels: &[&str]| -> Vec<crate::mcp_ipc::FleetAskQuestion> {
            vec![crate::mcp_ipc::FleetAskQuestion {
                question: "q".into(),
                header: "h".into(),
                multi_select: false,
                options: labels
                    .iter()
                    .map(|l| crate::mcp_ipc::FleetAskOption {
                        label: (*l).into(),
                        description: "d".into(),
                        preview: None,
                    })
                    .collect(),
                html: None,
                images: Vec::new(),
                form_fields: Vec::new(),
            }]
        };

        let mut qs = mk(&["收工 (Recommended)", "起真 app 验提示音"]);
        let stripped = strip_hand_rolled_end_options(&mut qs);
        assert_eq!(stripped.labels, vec!["收工 (Recommended)".to_string()]);
        assert!(stripped.implies_complete, "「收工」 means the task is done");
        assert_eq!(qs[0].options.len(), 1);
        assert_eq!(qs[0].options[0].label, "起真 app 验提示音");
        assert!(stripped.note().contains("taskComplete"));

        // 「放弃任务」 is terminal too, but it must not flip the button to
        // 「结束任务」 — ending there is giving up, not succeeding.
        let mut qs = mk(&["放弃任务", "接着修"]);
        let stripped = strip_hand_rolled_end_options(&mut qs);
        assert_eq!(stripped.labels.len(), 1);
        assert!(!stripped.implies_complete);

        // Ordinary actions that merely mention finishing survive untouched.
        let mut qs = mk(&["跑完测试再结束任务前的合并", "Finish the migration script"]);
        let stripped = strip_hand_rolled_end_options(&mut qs);
        assert!(stripped.is_empty());
        assert_eq!(qs[0].options.len(), 2);
    }

    #[test]
    fn answered_result_carries_strip_note_in_structured_content() {
        // Claude Code shows the model only `structuredContent` when present, so
        // the repair note must be in there, next to the answers the desktop and
        // mobile readers parse.
        let answers: std::collections::BTreeMap<String, String> =
            [("Q".to_string(), "A".to_string())].into();
        let stripped = StrippedEndOptions {
            labels: vec!["收工".into()],
            implies_complete: true,
        };
        let result = answered_result(&answers, &stripped, None, None);
        assert_eq!(result["structuredContent"]["answers"]["Q"], "A");
        let note = result["structuredContent"]["note"]
            .as_str()
            .expect("note in structuredContent");
        assert!(note.contains("taskComplete"));
        assert_eq!(result["content"][1]["text"], note);
        let first: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(first["Q"], "A", "block one stays plain answers JSON");

        let clean = StrippedEndOptions {
            labels: Vec::new(),
            implies_complete: false,
        };
        let result = answered_result(&answers, &clean, None, None);
        assert!(result["structuredContent"].get("note").is_none());
        assert!(result["structuredContent"].get("sideQuestions").is_none());
        assert_eq!(result["content"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn answered_result_carries_side_question_digest_beside_the_answers() {
        let answers: std::collections::BTreeMap<String, String> =
            [("Q".to_string(), "A".to_string())].into();
        let clean = StrippedEndOptions {
            labels: Vec::new(),
            implies_complete: false,
        };
        let digest = "老板作答前查看了：\n- 反方论证（A）：另一边更省事。";
        let result = answered_result(&answers, &clean, Some(digest), None);
        assert_eq!(result["structuredContent"]["sideQuestions"], digest);
        assert_eq!(result["structuredContent"]["answers"], json!({ "Q": "A" }));
        assert_eq!(result["content"][1]["text"], digest);
        let first: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(first, json!({ "Q": "A" }), "answers JSON is untouched");
    }

    #[test]
    fn tools_call_with_only_end_options_errors() {
        // Stripping the terminal option normally leaves a usable card, but a
        // question whose *every* option was terminal has nothing left to click,
        // so the call is still refused — with the message that names what went.
        // FLEET_HOME is forced empty for the same reason as the sibling
        // answer-surface test: absent the guard the call would fall through to
        // the (not-alive) consumer check and come back as an `isError`
        // envelope, so a JSON-RPC -32602 proves *this* guard rejected it.
        let _guard = crate::session::fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!("fleet-ask-end-option-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock`.
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": {
                    "questions": [{
                        "question": "已合并回 main。还要我做点什么吗?",
                        "header": "已合并",
                        "multiSelect": false,
                        "options": [
                            {"label": "收工", "description": "活干完了,不用再动。"},
                            {"label": "任务结束", "description": "同上。"}
                        ]
                    }]
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(resp["error"]["code"], -32602, "got {resp}");
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(
            msg.contains("taskComplete") && msg.contains("收工"),
            "error should name the offending label and point at taskComplete, got: {msg}"
        );
    }

    #[test]
    fn tools_call_with_undeclared_definition_question_errors() {
        // The 2026-10-28 comeback-definition question: it reads as a definition
        // question but declares no `kind`, so `ask_definition` bounces it before
        // any card is raised. FLEET_HOME is isolated as in the sibling test.
        let _guard = crate::session::fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!("fleet-ask-definition-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock`.
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": {
                    "questions": [{
                        "question": "「局内翻盘」按哪个口径定义？",
                        "header": "翻盘口径",
                        "multiSelect": false,
                        "options": [
                            {"label": "经济落后后赢", "description": "经济落后 ≥ X（比如 3k）的一方最终赢"},
                            {"label": "两种都做", "description": "经济口径当主标签"}
                        ]
                    }]
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(resp["error"]["code"], -32602, "got {resp}");
        let msg = resp["error"]["message"].as_str().unwrap_or_default();
        assert!(msg.contains("`kind`") && msg.contains("misjudges"), "got: {msg}");
    }

    #[test]
    fn tools_call_with_one_end_option_is_repaired_not_rejected() {
        // A card that still has a real option after the strip must go through:
        // reaching the consumer check (isError, not a -32602 envelope) is the
        // pass condition, and it also proves the relaxed min-option count holds
        // when the strip leaves exactly one.
        let _guard = crate::session::fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!(
            "fleet-ask-end-option-repair-{}",
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock`.
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 14,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": {
                    "questions": [{
                        "question": "已合并回 main。还要我做点什么吗?",
                        "header": "已合并",
                        "multiSelect": false,
                        "options": [
                            {"label": "收工", "description": "活干完了,不用再动。"},
                            {"label": "起真 app 验提示音", "description": "跑 dev 构建。"}
                        ]
                    }]
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(
            resp.get("error").is_none(),
            "a strippable card must be repaired, not rejected, got {resp}"
        );
        assert_eq!(resp["result"]["isError"], true);
    }

    #[test]
    fn tools_call_with_ordinary_options_is_not_flagged_as_end_option() {
        // Guard must not fire on ordinary action labels that merely mention
        // finishing something. Reaching the consumer check (isError, not a
        // -32602 envelope) is the pass condition.
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet-ask-end-option-neg-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock`.
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "fleet__ask",
                "arguments": {
                    "questions": [{
                        "question": "P5 怎么收?",
                        "header": "P5",
                        "multiSelect": false,
                        "options": [
                            {"label": "跑完测试再结束任务前的合并", "description": "先验证。"},
                            {"label": "Finish the migration script", "description": "补完脚本。"}
                        ]
                    }]
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(
            resp.get("error").is_none(),
            "ordinary labels must not trip the end-option guard, got {resp}"
        );
        assert_eq!(resp["result"]["isError"], true);
    }

    #[test]
    fn permission_prompt_without_consumer_denies_with_contract_json() {
        // The permission tool must NEVER return isError — every failure path
        // has to be a parseable {"behavior":"deny"} payload, because the
        // caller is Claude Code's permission machinery, not the agent.
        let _guard = crate::session::fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!("fleet-pp-no-consumer-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock` (matches fleet__ask sibling test).
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "fleet__permission_prompt",
                "arguments": {
                    "tool_name": "Write",
                    "input": { "file_path": "/tmp/x", "content": "y" },
                    "tool_use_id": "toolu_test"
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore prior state under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(
            resp.get("error").is_none(),
            "expected ok envelope, got {resp}"
        );
        assert_eq!(resp["result"]["isError"], false);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        let payload: Value = serde_json::from_str(text).expect("contract JSON");
        assert_eq!(payload["behavior"], "deny");
        assert!(
            payload["message"]
                .as_str()
                .unwrap()
                .contains("denied by default"),
            "unexpected message: {payload}"
        );
    }

    /// Call `fleet__permission_prompt` for `tool_name` under an isolated
    /// FLEET_HOME with no live consumer, optionally writing a
    /// `decision-panel.json` first. Returns the parsed contract payload.
    fn permission_prompt_payload(tool_name: &str, panel_config: Option<&str>) -> Value {
        permission_prompt_payload_with(tool_name, panel_config, None)
    }

    /// Like [`permission_prompt_payload`], optionally seeding
    /// `permission-grants.json` too.
    fn permission_prompt_payload_with(
        tool_name: &str,
        panel_config: Option<&str>,
        grants: Option<&str>,
    ) -> Value {
        let _guard = crate::session::fleet_home_lock();
        let tmp = std::env::temp_dir().join(format!(
            "fleet-pp-{}-{}-{}-{}",
            tool_name,
            panel_config.is_some(),
            grants.is_some(),
            std::process::id()
        ));
        let _ = std::fs::create_dir_all(&tmp);
        // `decision_panel_config` / `permission_grants` resolve FLEET_HOME as the home dir.
        let dir = tmp.join(".fleet");
        std::fs::create_dir_all(&dir).unwrap();
        if let Some(cfg) = panel_config {
            std::fs::write(dir.join("decision-panel.json"), cfg).unwrap();
        }
        if let Some(g) = grants {
            std::fs::write(dir.join("permission-grants.json"), g).unwrap();
        }
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock`.
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 13,
            "method": "tools/call",
            "params": {
                "name": "fleet__permission_prompt",
                "arguments": {
                    "tool_name": tool_name,
                    "input": { "command": "cd /tmp && sed -i '' s/a/b/ x" },
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore prior state under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert_eq!(resp["result"]["isError"], false, "got {resp}");
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        serde_json::from_str(text).expect("contract JSON")
    }

    #[test]
    fn permission_prompt_allows_shell_when_guard_confirm_is_off() {
        // Default config: guard is audit-only, so Claude Code's own hard
        // checks on a shell command must not raise a card (or deny).
        for tool in ["Bash", "PowerShell"] {
            let payload = permission_prompt_payload(tool, None);
            assert_eq!(payload["behavior"], "allow", "{tool}: {payload}");
            assert_eq!(
                payload["updatedInput"]["command"],
                "cd /tmp && sed -i '' s/a/b/ x"
            );
        }
    }

    #[test]
    fn permission_prompt_still_asks_for_shell_when_guard_confirm_is_on() {
        // Opted into confirmation: the request goes through the normal
        // approval path, which with no consumer denies by default.
        let payload = permission_prompt_payload("Bash", Some(r#"{"guard_confirm": true}"#));
        assert_eq!(payload["behavior"], "deny", "{payload}");
    }

    #[test]
    fn permission_prompt_allows_granted_tool_without_consumer() {
        // A standing always-allow grant needs nobody to approve it, so it
        // holds even with no live Fleet consumer.
        let grants = r#"{"grants":[{"toolName":"mcp__sharp-search__fetch","grantedAt":""}]}"#;
        let payload =
            permission_prompt_payload_with("mcp__sharp-search__fetch", None, Some(grants));
        assert_eq!(payload["behavior"], "allow", "{payload}");
        // Exact tool name only: a sibling tool of the same server still asks.
        let payload =
            permission_prompt_payload_with("mcp__sharp-search__search", None, Some(grants));
        assert_eq!(payload["behavior"], "deny", "{payload}");
    }

    #[test]
    fn permission_prompt_honours_a_server_grant() {
        let grants = r#"{"grants":[{"toolName":"mcp__gongsi__*","grantedAt":""}]}"#;
        let payload =
            permission_prompt_payload_with("mcp__gongsi__list_accounts", None, Some(grants));
        assert_eq!(payload["behavior"], "allow", "{payload}");
        let payload = permission_prompt_payload_with("mcp__other__list", None, Some(grants));
        assert_eq!(payload["behavior"], "deny", "{payload}");
    }

    #[test]
    fn permission_prompt_ignores_a_bash_grant() {
        let grants = r#"{"grants":[{"toolName":"Bash","grantedAt":""}]}"#;
        let payload =
            permission_prompt_payload_with("Bash", Some(r#"{"guard_confirm": true}"#), Some(grants));
        assert_eq!(payload["behavior"], "deny", "{payload}");
    }

    #[test]
    fn permission_prompt_missing_tool_name_errors() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 12,
            "method": "tools/call",
            "params": {
                "name": "fleet__permission_prompt",
                "arguments": { "input": {} }
            }
        });
        let resp = call(&req.to_string()).expect("response");
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn tools_call_a2ui_without_consumer_returns_structured_error() {
        let _guard = crate::session::fleet_home_lock();
        let tmp =
            std::env::temp_dir().join(format!("fleet-a2ui-no-consumer-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&tmp);
        let prev = std::env::var_os("FLEET_HOME");
        // SAFETY: serialised by `fleet_home_lock` (matches fleet__ask sibling test).
        unsafe { std::env::set_var("FLEET_HOME", &tmp) };

        let req = json!({
            "jsonrpc": "2.0",
            "id": 9,
            "method": "tools/call",
            "params": {
                "name": "fleet__render_a2ui",
                "arguments": {
                    "messageTree": {
                        "surfaceUpdate": {
                            "surfaceId": "s",
                            "root": { "Card": { "id": "c" } }
                        }
                    }
                }
            }
        });
        let resp = call(&req.to_string()).expect("response");

        // SAFETY: restore prior state under the same lock.
        unsafe {
            match prev {
                Some(p) => std::env::set_var("FLEET_HOME", p),
                None => std::env::remove_var("FLEET_HOME"),
            }
        }
        let _ = std::fs::remove_dir_all(&tmp);

        assert!(
            resp.get("error").is_none(),
            "expected ok envelope, got {resp}"
        );
        assert_eq!(resp["result"]["isError"], true);
        let text = resp["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            text.contains("Fleet consumer"),
            "expected hint about Fleet consumer, got: {text}"
        );
    }

    #[test]
    fn tools_call_a2ui_with_missing_message_tree_errors() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 10,
            "method": "tools/call",
            "params": {
                "name": "fleet__render_a2ui",
                "arguments": {}
            }
        });
        let resp = call(&req.to_string()).expect("response");
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn tools_call_a2ui_with_non_object_message_tree_errors() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 11,
            "method": "tools/call",
            "params": {
                "name": "fleet__render_a2ui",
                "arguments": { "messageTree": "not-an-object" }
            }
        });
        let resp = call(&req.to_string()).expect("response");
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn tools_call_unknown_tool_errors() {
        let req = json!({
            "jsonrpc": "2.0",
            "id": 4,
            "method": "tools/call",
            "params": { "name": "bogus", "arguments": {} }
        });
        let resp = call(&req.to_string()).expect("response");
        assert_eq!(resp["error"]["code"], -32602);
    }

    #[test]
    fn unknown_method_returns_method_not_found() {
        let resp =
            call(r#"{"jsonrpc":"2.0","id":5,"method":"unknown/x","params":{}}"#).expect("response");
        assert_eq!(resp["error"]["code"], -32601);
    }

    #[test]
    fn notification_returns_no_response() {
        let resp =
            handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized","params":{}}"#);
        assert!(resp.is_none());
    }

    #[test]
    fn malformed_json_silently_ignored() {
        assert!(handle_line("not json").is_none());
        assert!(handle_line("").is_none());
    }

    /// Regression: `current_session_id` must read the env var Claude Code
    /// actually injects into MCP stdio servers — `CLAUDE_CODE_SESSION_ID` —
    /// not the look-alike `CLAUDE_SESSION_ID`. When it read the wrong name the
    /// id came back empty, so every `fleet__ask` / `fleet__render_a2ui` card
    /// carried `sessionId: ""`, which gated off the decision panel's inline
    /// SessionDetail side column (DecisionPanel.tsx `PastHistoryStrip` only
    /// renders when `active.request.sessionId` is truthy).
    ///
    /// `set_var`/`remove_var` mutate process-global state, and sibling tests DO
    /// read `CLAUDE_CODE_SESSION_ID` now (the title and handoff-guard tests
    /// drive handlers through `current_session_id`), so this takes the same
    /// process-wide `fleet_home_lock` they do — without it, clearing the var
    /// mid-flight makes those tests resolve an empty session id and fall
    /// through their guards. The wrong-name var is also cleared to prove the
    /// value comes from the right source.
    /// Private `FLEET_HOME` plus a fixed `CLAUDE_CODE_SESSION_ID`, restored on drop.
    struct CardOwnerEnv {
        dir: std::path::PathBuf,
        prev_home: Option<std::ffi::OsString>,
        prev_sid: Option<std::ffi::OsString>,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl CardOwnerEnv {
        fn new(tag: &str, session_id: &str) -> Self {
            let lock = crate::session::fleet_home_lock();
            let dir = std::env::temp_dir().join(format!(
                "fleet-ask-owner-{tag}-{}-{}",
                std::process::id(),
                chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let prev_home = std::env::var_os("FLEET_HOME");
            let prev_sid = std::env::var_os("CLAUDE_CODE_SESSION_ID");
            unsafe {
                std::env::set_var("FLEET_HOME", &dir);
                std::env::set_var("CLAUDE_CODE_SESSION_ID", session_id);
            }
            Self { dir, prev_home, prev_sid, _lock: lock }
        }
    }

    impl Drop for CardOwnerEnv {
        fn drop(&mut self) {
            unsafe {
                match &self.prev_home {
                    Some(v) => std::env::set_var("FLEET_HOME", v),
                    None => std::env::remove_var("FLEET_HOME"),
                }
                match &self.prev_sid {
                    Some(v) => std::env::set_var("CLAUDE_CODE_SESSION_ID", v),
                    None => std::env::remove_var("CLAUDE_CODE_SESSION_ID"),
                }
            }
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn queue_card(id: &str, session_id: &str) {
        let req = crate::mcp_ipc::FleetAskRequest {
            id: id.into(),
            session_id: session_id.into(),
            workspace_name: String::new(),
            ai_title: None,
            task: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
            parked: false,
            task_complete: false,
            questions: Vec::new(),
            review_docs: Vec::new(),
        };
        crate::mcp_ipc::write_request(&req).unwrap();
    }

    fn card_action(action: &str, id: &str) -> Value {
        let params = json!({ "arguments": { "action": action, "request_id": id } });
        handle_fleet_ask_call(&params).unwrap()
    }

    fn is_error(v: &Value) -> bool {
        v["isError"].as_bool().unwrap_or(false)
    }

    #[test]
    fn wait_and_withdraw_refuse_unknown_and_foreign_cards() {
        let _env = CardOwnerEnv::new("foreign", "s-me");
        queue_card("r-other", "s-other");
        for action in ["wait", "withdraw"] {
            assert!(is_error(&card_action(action, "r-missing")), "{action} unknown id");
            assert!(is_error(&card_action(action, "r-other")), "{action} foreign id");
            assert!(is_error(&card_action(action, "")), "{action} empty id");
        }
        assert!(
            crate::mcp_ipc::read_request("r-other").is_some(),
            "a refused withdraw must leave another session's card alone"
        );
    }

    #[test]
    fn withdraw_closes_an_open_card_but_never_swallows_an_answer() {
        let _env = CardOwnerEnv::new("withdraw", "s-me");
        queue_card("r-open", "s-me");
        crate::ask_preempt::mark_detached(crate::ask_preempt::CardTool::FleetAsk, "r-open", "s-me");
        let out = card_action("withdraw", "r-open");
        assert!(!is_error(&out), "{out}");
        assert!(crate::mcp_ipc::read_request("r-open").is_none());
        assert!(!crate::ask_preempt::is_detached("r-open"));
        assert!(!crate::mcp_ipc::list_pending_requests().contains(&"r-open".to_string()));

        // A withdraw is the agent retracting its own card, not the boss
        // refusing it: it is recorded as its own outcome.
        let outcomes: Vec<_> = crate::decision_history::list_session_records("s-me")
            .into_iter()
            .filter_map(|r| match r {
                crate::decision_history::DecisionHistoryRecord::FleetAsk(r) => {
                    Some((r.id, r.outcome))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            outcomes,
            vec![(
                "r-open".to_string(),
                crate::decision_history::FleetAskOutcome::Withdrawn
            )]
        );

        // An answer that landed first is handed back instead of being dropped.
        queue_card("r-answered", "s-me");
        crate::mcp_ipc::write_response_file_for_test("r-answered", 0);
        let out = card_action("withdraw", "r-answered");
        assert!(!is_error(&out), "{out}");
        assert_eq!(out["structuredContent"]["answers"]["q"], "a", "{out}");
        assert_eq!(out["content"][0]["text"], r#"{"q":"a"}"#, "answers stay block one");
        assert!(out.to_string().contains("was not withdrawn"), "{out}");
        assert!(crate::mcp_ipc::read_request("r-answered").is_none(), "consumed like a wait");
        let answered = crate::decision_history::list_session_records("s-me")
            .into_iter()
            .any(|r| matches!(r,
                crate::decision_history::DecisionHistoryRecord::FleetAsk(r)
                    if r.id == "r-answered"
                        && r.outcome == crate::decision_history::FleetAskOutcome::Answered));
        assert!(answered, "the answer is recorded as answered, not withdrawn");
    }

    fn queue_a2ui_card(id: &str, session_id: &str) {
        crate::mcp_a2ui_ipc::write_request(&crate::mcp_a2ui_ipc::A2uiRenderRequest {
            id: id.into(),
            session_id: session_id.into(),
            workspace_name: String::new(),
            ai_title: None,
            task: None,
            timestamp: chrono::Utc::now().to_rfc3339(),
            parked: false,
            message_tree: json!({}),
        })
        .unwrap();
    }

    fn a2ui_action(action: &str, id: &str) -> Value {
        let params = json!({ "arguments": { "action": action, "request_id": id } });
        handle_a2ui_render_call(&params).unwrap()
    }

    fn first_text(v: &Value) -> String {
        v["content"][0]["text"].as_str().unwrap_or_default().to_string()
    }

    #[test]
    fn a2ui_card_steps_aside_for_an_injected_message_and_blocks_a_second_card() {
        let _env = CardOwnerEnv::new("a2ui-aside", "s-me");
        crate::consumer_heartbeat::write_heartbeat();
        // The message lands while the card waits. A fallback response keeps a
        // broken preemption from hanging the test for the full wait window.
        let injector = std::thread::spawn(|| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            crate::ask_preempt::touch_inbox("s-me", crate::pending_message::Sender::User);
            std::thread::sleep(std::time::Duration::from_secs(5));
            for id in crate::mcp_a2ui_ipc::list_pending_requests() {
                let _ = crate::mcp_a2ui_ipc::write_response(&crate::mcp_a2ui_ipc::A2uiRenderResponse {
                    id,
                    action_name: Some("fallback".into()),
                    action_context: Default::default(),
                    cancelled: false,
                });
            }
        });
        let params = json!({ "arguments": { "messageTree": { "surfaceUpdate": {} } } });
        let out = handle_a2ui_render_call(&params).unwrap();
        let open = crate::ask_preempt::detached_for_session("s-me").expect("card is detached, not closed");
        injector.join().unwrap();
        assert_eq!(open.kind, crate::ask_preempt::CardTool::A2uiRender);
        assert!(!is_error(&out), "{out}");
        assert_eq!(
            first_text(&out),
            crate::ask_preempt::detached_notice(crate::ask_preempt::CardTool::A2uiRender, &open.request_id)
        );
        assert!(crate::mcp_a2ui_ipc::read_request(&open.request_id).is_some(), "still on the boss's screen");

        // One open card per session: the refusal names the tool to wait on.
        let refused = handle_a2ui_render_call(&params).unwrap();
        assert!(is_error(&refused), "{refused}");
        assert!(first_text(&refused).contains("Call fleet__render_a2ui with"), "{refused}");
        assert!(first_text(&refused).contains(&open.request_id), "{refused}");
    }

    #[test]
    fn a_server_grant_releases_sibling_cards_already_on_screen() {
        let _env = CardOwnerEnv::new("perm-siblings", "s-me");
        crate::consumer_heartbeat::write_heartbeat();
        let ask = |tool: &'static str| {
            std::thread::spawn(move || {
                let params = json!({ "arguments": { "tool_name": tool, "input": {} } });
                let out = handle_permission_prompt_call(&params).unwrap();
                serde_json::from_str::<Value>(&first_text(&out)).unwrap()["behavior"].clone()
            })
        };
        let first = ask("mcp__gongsi__list_accounts");
        let sibling = ask("mcp__gongsi__list_drafts");
        let other = ask("mcp__elsewhere__list");

        let answer = |tool: &str, decision, always_allow_server| {
            let started = Instant::now();
            loop {
                let hit = crate::permission_prompt_ipc::list_pending_requests()
                    .into_iter()
                    .filter_map(|id| crate::permission_prompt_ipc::read_request(&id))
                    .find(|r| r.tool_name == tool);
                if let Some(r) = hit {
                    let resp = crate::permission_prompt_ipc::PermissionPromptResponse {
                        id: r.id,
                        decision,
                        always_allow_server,
                        reason: None,
                    };
                    return crate::permission_prompt_ipc::write_response(&resp).unwrap();
                }
                assert!(started.elapsed().as_secs() < 5, "no card for {tool}");
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
        };
        use crate::permission_prompt_ipc::PermissionPromptDecision as D;
        // Hold the grant until all three cards are up.
        let started = Instant::now();
        while crate::permission_prompt_ipc::list_pending_requests().len() < 3 {
            assert!(started.elapsed().as_secs() < 5, "cards never appeared");
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        answer("mcp__gongsi__list_accounts", D::AlwaysAllow, true);
        assert_eq!(first.join().unwrap(), "allow");
        // Nobody answers the sibling: the grant does.
        assert_eq!(sibling.join().unwrap(), "allow");
        // Another server's card stays up for its own answer.
        answer("mcp__elsewhere__list", D::Deny, false);
        assert_eq!(other.join().unwrap(), "deny");
        assert!(crate::permission_prompt_ipc::list_pending_requests().is_empty());
    }

    #[test]
    fn a2ui_wait_returns_the_action_exactly_as_the_first_call_would_have() {
        let _env = CardOwnerEnv::new("a2ui-wait", "s-me");
        crate::consumer_heartbeat::write_heartbeat();
        queue_a2ui_card("a-wait", "s-me");
        crate::ask_preempt::mark_detached(crate::ask_preempt::CardTool::A2uiRender, "a-wait", "s-me");
        crate::mcp_a2ui_ipc::write_response_file_for_test("a-wait", 0);
        let expected = a2ui_action_result(&crate::mcp_a2ui_ipc::try_read_response("a-wait").unwrap());
        let out = a2ui_action("wait", "a-wait");
        assert_eq!(out, expected);
        assert_eq!(out["structuredContent"], json!({ "actionName": "submit", "actionContext": { "k": "v" } }));
        assert_eq!(serde_json::from_str::<Value>(&first_text(&out)).unwrap(), out["structuredContent"]);
        assert!(crate::mcp_a2ui_ipc::read_request("a-wait").is_none(), "consumed");
        assert!(!crate::ask_preempt::is_detached("a-wait"));
        // Nothing left to wait on.
        assert!(is_error(&a2ui_action("wait", "a-wait")));
    }

    #[test]
    fn a2ui_withdraw_closes_an_open_card_but_never_swallows_an_action() {
        let _env = CardOwnerEnv::new("a2ui-withdraw", "s-me");
        crate::consumer_heartbeat::write_heartbeat();
        queue_a2ui_card("a-open", "s-me");
        crate::ask_preempt::mark_detached(crate::ask_preempt::CardTool::A2uiRender, "a-open", "s-me");
        let out = a2ui_action("withdraw", "a-open");
        assert!(!is_error(&out), "{out}");
        assert!(first_text(&out).contains("withdrawn"), "{out}");
        assert!(crate::mcp_a2ui_ipc::read_request("a-open").is_none());
        assert!(!crate::ask_preempt::is_detached("a-open"));

        // An action that landed first is handed back instead of being dropped.
        queue_a2ui_card("a-answered", "s-me");
        crate::ask_preempt::mark_detached(crate::ask_preempt::CardTool::A2uiRender, "a-answered", "s-me");
        crate::mcp_a2ui_ipc::write_response_file_for_test("a-answered", 0);
        let out = a2ui_action("withdraw", "a-answered");
        assert!(!is_error(&out), "{out}");
        assert_eq!(out["structuredContent"]["actionName"], "submit", "{out}");
        assert_eq!(
            serde_json::from_str::<Value>(&first_text(&out)).unwrap()["actionName"],
            "submit",
            "action stays block one"
        );
        assert!(out.to_string().contains("was not withdrawn"), "{out}");
        assert!(crate::mcp_a2ui_ipc::read_request("a-answered").is_none(), "consumed like a wait");
    }

    #[test]
    fn a2ui_wait_and_withdraw_refuse_unknown_and_foreign_cards() {
        let _env = CardOwnerEnv::new("a2ui-foreign", "s-me");
        queue_a2ui_card("a-other", "s-other");
        // A fleet__ask card is not reachable through fleet__render_a2ui.
        queue_card("q-mine", "s-me");
        for action in ["wait", "withdraw"] {
            assert!(is_error(&a2ui_action(action, "a-missing")), "{action} unknown id");
            assert!(is_error(&a2ui_action(action, "a-other")), "{action} foreign id");
            assert!(is_error(&a2ui_action(action, "q-mine")), "{action} other tool's card");
            assert!(is_error(&a2ui_action(action, "")), "{action} empty id");
        }
        assert!(crate::mcp_a2ui_ipc::read_request("a-other").is_some());
        assert!(crate::mcp_ipc::read_request("q-mine").is_some());
        let bad = json!({ "arguments": { "action": "pause" } });
        assert!(handle_a2ui_render_call(&bad).is_err());
    }

    #[test]
    fn unknown_action_is_rejected() {
        let params = json!({ "arguments": { "action": "pause" } });
        assert!(handle_fleet_ask_call(&params).is_err());
    }

    #[test]
    fn ask_schema_offers_wait_and_withdraw_without_requiring_questions() {
        let schema = crate::mcp_ipc::fleet_ask_input_schema();
        assert_eq!(schema["properties"]["action"]["enum"], json!(["ask", "wait", "withdraw"]));
        assert!(schema["properties"]["request_id"].is_object());
        assert!(
            schema.get("required").is_none(),
            "`questions` is checked in code so wait/withdraw can omit it"
        );
    }

    #[test]
    fn current_session_id_reads_claude_code_session_id() {
        let _guard = crate::session::fleet_home_lock();
        unsafe {
            std::env::remove_var("CLAUDE_SESSION_ID");
            std::env::set_var("CLAUDE_CODE_SESSION_ID", "sess-abc-123");
        }
        let got = current_session_id();
        unsafe {
            std::env::remove_var("CLAUDE_CODE_SESSION_ID");
        }
        assert_eq!(
            got, "sess-abc-123",
            "current_session_id must read CLAUDE_CODE_SESSION_ID, not CLAUDE_SESSION_ID"
        );
    }
}
